//! Gateway-terminated package download route (`http://<origin>.packages.aidash.internal/<path>`),
//! plain-HTTP Debian repository handling, and inspection-mode plain-HTTP enforcement
//! (ADR 0295 Slice S5).
use super::{Body, Clients, GatewaySettings, Refusal, failure, io_error, millis, proxy, refuse};
use crate::script_packages::{ArtifactDigests, registry_integrity};
use aidash_application::{
	egress::{Direction, EgressScopes, ScopeSettings},
	packages::{OpenDownload, Opened, PackageAuthority, PackageObjects, SettledDownload, Verdict},
	ports::blob_store::BlobReader,
};
use aidash_domain::{
	egress::{INSPECTION_PENDING, INSPECTION_UNAVAILABLE, PACKAGE_REFUSED, PACKAGE_TOO_LARGE},
	package_download::{
		Artifact, Ecosystem, Fetch, PACKAGES_SUFFIX, Verification, classify, origin_host,
		recorded_source,
	},
};
use base64::Engine as _;
use bytes::Bytes;
use flate2::read::GzDecoder;
use futures_util::StreamExt;
use http_body_util::{BodyExt, Full, StreamBody};
use hyper::body::Frame;
use hyper::{
	HeaderMap, Method, Request, Response, StatusCode,
	header::{CONTENT_LENGTH, ETAG, HeaderValue, LOCATION, RETRY_AFTER},
};
use sha2::{Digest as _, Sha256, Sha384, Sha512};
use std::{
	collections::{HashMap, VecDeque},
	io::Read,
	sync::{
		Arc, Mutex,
		atomic::{AtomicU64, Ordering},
	},
	time::{Duration, Instant},
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use url::Url;
use uuid::Uuid;

/// Maximum redirects followed for one package fetch.
const MAX_REDIRECTS: usize = 5;
/// Maximum artifact size eligible for Tenant caching (2 GiB).
const MAX_CACHEABLE_BYTES: u64 = 2 * (1 << 30);
/// Maximum artifact size accepted for download inspection (2 GiB).
const MAX_INSPECT_BYTES: u64 = 2 * (1 << 30);
/// Maximum PyPI `/simple/` body buffered for link rewriting (32 MiB).
const MAX_PYPI_SIMPLE_BYTES: usize = 32 * 1024 * 1024;
/// Maximum inflated Debian `Packages` index body parsed into gateway memory (64 MiB).
const MAX_DEB_PACKAGES_BYTES: usize = 64 * 1024 * 1024;
/// Maximum Debian `Packages` indexes retained in gateway memory (LRU).
const MAX_DEB_INDEXES: usize = 64;
/// Maximum time the gateway holds a client waiting for download inspection.
const INSPECTION_WAIT: Duration = Duration::from_secs(600);
/// Read timeout for package fetches and inspections.
pub(super) const PACKAGE_SILENCE: Duration = Duration::from_secs(600);

const AUTHENTICATED_DEB_HOSTS: [&str; 2] = ["deb.debian.org", "security.debian.org"];
const PYPI_FILES_HTTPS: &str = "https://files.pythonhosted.org/";
const PYPI_FILES_INTERNAL: &str = "http://files.pythonhosted.org.packages.aidash.internal/";

fn is_authenticated_deb_host(host: &str) -> bool {
	AUTHENTICATED_DEB_HOSTS
		.iter()
		.any(|allowed| host.eq_ignore_ascii_case(allowed))
}

/// Bounded in-memory LRU cache of verified Debian `Packages` indexes:
/// key = `(origin_host_lower, normalized_index_url_path)`,
/// value = map of `pool_path -> sha256_hex`.
#[derive(Clone, Default)]
pub(super) struct DebIndexCache {
	inner: Arc<Mutex<DebIndexLru>>,
}

#[derive(Default)]
struct DebIndexLru {
	order: VecDeque<String>,
	indexes: HashMap<String, HashMap<String, String>>,
}

impl DebIndexCache {
	pub(super) fn insert(&self, key: String, entries: HashMap<String, String>) {
		if entries.is_empty() {
			return;
		}
		let mut guard = self.inner.lock().unwrap();
		if guard.indexes.contains_key(&key) {
			guard.order.retain(|k| k != &key);
		} else if guard.indexes.len() >= MAX_DEB_INDEXES
			&& let Some(oldest) = guard.order.pop_front()
		{
			guard.indexes.remove(&oldest);
		}
		guard.order.push_back(key.clone());
		guard.indexes.insert(key, entries);
	}

	pub(super) fn lookup(&self, host: &str, path: &str) -> Option<String> {
		let host = host.to_ascii_lowercase();
		let full_key = format!("{host}{path}");
		let mut guard = self.inner.lock().unwrap();
		let mut hit_index = None;
		let mut found = None;
		for (index_key, entries) in &guard.indexes {
			if let Some(sha256) = entries.get(&full_key) {
				hit_index = Some(index_key.clone());
				found = Some(sha256.clone());
				break;
			}
		}
		if let Some(index_key) = hit_index {
			guard.order.retain(|k| k != &index_key);
			guard.order.push_back(index_key);
		}
		found
	}
}

/// Parse a Debian `Packages` file (plain or gzip-compressed) into
/// `"{host}{repo_root}/{Filename}" -> sha256_lower`.
pub(crate) fn parse_deb_packages_index(
	host: &str,
	index_path: &str,
	raw: &[u8],
) -> HashMap<String, String> {
	let inflated;
	let text = if raw.len() >= 2 && raw[0] == 0x1f && raw[1] == 0x8b {
		let mut decoder = GzDecoder::new(raw);
		let mut out = Vec::new();
		if decoder
			.by_ref()
			.take((MAX_DEB_PACKAGES_BYTES + 1) as u64)
			.read_to_end(&mut out)
			.is_err() || out.len() > MAX_DEB_PACKAGES_BYTES
		{
			return HashMap::new();
		}
		inflated = String::from_utf8_lossy(&out).into_owned();
		inflated.as_str()
	} else {
		if raw.len() > MAX_DEB_PACKAGES_BYTES {
			return HashMap::new();
		}
		inflated = String::from_utf8_lossy(raw).into_owned();
		inflated.as_str()
	};

	let repo_root = match index_path.find("/dists/") {
		Some(pos) => index_path[..pos].trim_end_matches('/'),
		None => "",
	};
	let host = host.to_ascii_lowercase();
	let mut map = HashMap::new();
	let mut filename: Option<String> = None;
	let mut sha256: Option<String> = None;
	for line in text.lines().chain(std::iter::once("")) {
		if line.trim().is_empty() {
			if let (Some(file), Some(hash)) = (filename.take(), sha256.take()) {
				let rel = file.trim_start_matches('/');
				let key = if repo_root.is_empty() {
					format!("{host}/{rel}")
				} else {
					format!("{host}{repo_root}/{rel}")
				};
				map.insert(key, hash);
			}
			filename = None;
			sha256 = None;
			continue;
		}
		if let Some(rest) = line.strip_prefix("Filename:") {
			let trimmed = rest.trim();
			if !trimmed.is_empty() {
				filename = Some(trimmed.to_owned());
			}
		} else if let Some(rest) = line.strip_prefix("SHA256:") {
			let trimmed = rest.trim().to_ascii_lowercase();
			if trimmed.len() == 64 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
				sha256 = Some(trimmed);
			}
		}
	}
	map
}

/// Rewrite PyPI `/simple/` HTML or JSON index links from `https://files.pythonhosted.org/`
/// to `http://files.pythonhosted.org.packages.aidash.internal/`.
pub(crate) fn rewrite_pypi_simple_body(body: &[u8]) -> Option<Vec<u8>> {
	if body.len() > MAX_PYPI_SIMPLE_BYTES {
		return None;
	}
	let text = std::str::from_utf8(body).ok()?;
	Some(
		text.replace(PYPI_FILES_HTTPS, PYPI_FILES_INTERNAL)
			.into_bytes(),
	)
}

/// Whether `serve_with_manager` should dispatch this non-CONNECT request directly to the
/// package handler (before knowing `inspect_downloads`).
pub(super) fn is_package_route(request: &Request<hyper::body::Incoming>) -> bool {
	if request.method() == Method::CONNECT || request.uri().scheme_str() != Some("http") {
		return false;
	}
	let Some(host) = request.uri().host() else {
		return false;
	};
	let lower = host.to_ascii_lowercase();
	if lower.ends_with(PACKAGES_SUFFIX) {
		return true;
	}
	if request.method() == Method::GET {
		return matches!(
			classify(&lower, request.uri().path()),
			Fetch::Index(Ecosystem::Deb)
				| Fetch::Artifact(Artifact {
					ecosystem: Ecosystem::Deb,
					..
				})
		);
	}
	false
}

/// Entry point from `serve_with_manager` for `.packages.aidash.internal` and Debian apt HTTP.
pub(super) async fn forward(
	request: Request<hyper::body::Incoming>,
	clients: Clients,
	scopes: Arc<dyn EgressScopes>,
	manager: Arc<proxy::TunnelManager>,
	settings: Arc<GatewaySettings>,
	deb_indexes: DebIndexCache,
	connection_lease: Arc<Mutex<Option<Arc<proxy::TunnelPermit>>>>,
) -> Response<Body> {
	let Some(token) = proxy::credential(request.headers()) else {
		return proxy::auth_required();
	};
	let admitting = Instant::now();
	let scope = match scopes.resolve(&token).await {
		Ok(scope) => scope,
		Err(error) => {
			let (status, code) = proxy::admission_refusal(&error, &token, &manager.failures);
			if status == StatusCode::PROXY_AUTHENTICATION_REQUIRED {
				return proxy::auth_required();
			}
			return refuse(status, code);
		}
	};
	if !settings.accepts_tenant(&scope.tenant_id, &scope.id.workspace_id) {
		return refuse(StatusCode::FORBIDDEN, "egress_wrong_ip_group");
	}
	if let Err(error) = scopes.admit_connection(&scope).await {
		let (status, code) = proxy::admission_refusal(&error, &token, &manager.failures);
		return refuse(status, code);
	}
	forward_admitted(
		request,
		token,
		scope,
		admitting,
		clients,
		scopes,
		manager,
		settings,
		deb_indexes,
		connection_lease,
	)
	.await
}

/// Entry point from `proxy::forward` for plain HTTP requests when `scope.inspect_downloads`
/// is enabled (EG7).
#[allow(clippy::too_many_arguments)]
pub(super) async fn forward_plain_http(
	request: Request<hyper::body::Incoming>,
	token: String,
	scope: ScopeSettings,
	admitting: Instant,
	clients: Clients,
	scopes: Arc<dyn EgressScopes>,
	manager: Arc<proxy::TunnelManager>,
	settings: Arc<GatewaySettings>,
	deb_indexes: DebIndexCache,
	connection_lease: Arc<Mutex<Option<Arc<proxy::TunnelPermit>>>>,
) -> Response<Body> {
	forward_admitted(
		request,
		token,
		scope,
		admitting,
		clients,
		scopes,
		manager,
		settings,
		deb_indexes,
		connection_lease,
	)
	.await
}

#[allow(clippy::too_many_arguments)]
async fn forward_admitted(
	request: Request<hyper::body::Incoming>,
	token: String,
	scope: ScopeSettings,
	admitting: Instant,
	clients: Clients,
	scopes: Arc<dyn EgressScopes>,
	manager: Arc<proxy::TunnelManager>,
	settings: Arc<GatewaySettings>,
	deb_indexes: DebIndexCache,
	connection_lease: Arc<Mutex<Option<Arc<proxy::TunnelPermit>>>>,
) -> Response<Body> {
	let refuse_tally = |host: &str, status: StatusCode, code: &'static str| {
		manager.tally(&scope, host, code);
		failure(status, code)
	};
	let Ok(req_url) = Url::parse(&request.uri().to_string()) else {
		return refuse_tally("", StatusCode::BAD_REQUEST, "invalid_proxy_target");
	};
	if req_url.scheme() != "http"
		|| req_url.port_or_known_default() != Some(80)
		|| !req_url.username().is_empty()
		|| req_url.password().is_some()
		|| req_url.fragment().is_some()
	{
		return refuse_tally("", StatusCode::BAD_REQUEST, "invalid_proxy_target");
	}
	let Some(raw_host) = req_url.host_str() else {
		return refuse_tally("", StatusCode::BAD_REQUEST, "invalid_proxy_target");
	};
	let (origin, upstream_scheme, allow_http_redirect) =
		if raw_host.to_ascii_lowercase().ends_with(PACKAGES_SUFFIX) {
			let Some(origin) = origin_host(raw_host) else {
				return refuse_tally(raw_host, StatusCode::BAD_REQUEST, "invalid_proxy_target");
			};
			(origin.to_ascii_lowercase(), "https", false)
		} else {
			let lower = raw_host.to_ascii_lowercase();
			if lower == "aidash.internal" || lower.ends_with(".aidash.internal") {
				return refuse_tally(&lower, StatusCode::BAD_REQUEST, "invalid_proxy_target");
			}
			// Authenticated Debian origins are upgraded to HTTPS so their index hashes come
			// from a TLS-authenticated server (EG12).
			if is_authenticated_deb_host(&lower) {
				(lower, "https", false)
			} else {
				(lower, "http", true)
			}
		};

	if let Err(code) = scope.permits_host(&origin) {
		return refuse_tally(&origin, StatusCode::FORBIDDEN, code);
	}

	let path_and_query = match req_url.query() {
		Some(query) => format!("{}?{query}", req_url.path()),
		None => req_url.path().to_owned(),
	};
	let Ok(upstream_url) = Url::parse(&format!("{upstream_scheme}://{origin}{path_and_query}"))
	else {
		return refuse_tally(&origin, StatusCode::BAD_REQUEST, "invalid_proxy_target");
	};
	let port = upstream_url.port_or_known_default().unwrap_or(443);

	let acquired = manager
		.acquire_watched(&scope, || {
			Some(manager.watch_space(scopes.clone(), &scope, &token))
		})
		.await;
	let (permit, waited) = match acquired {
		Ok((permit, waited)) => (Arc::new(permit), waited),
		Err((status, code)) => return refuse_tally(&origin, status, code),
	};
	*connection_lease.lock().unwrap() = Some(permit.clone());

	let mut audit = proxy::Audit::new(
		&scope,
		&origin,
		port,
		millis(admitting.elapsed().saturating_sub(waited)),
		millis(waited),
		manager.clone(),
		scopes.clone(),
	);
	if !audit.start().await {
		return refuse(StatusCode::SERVICE_UNAVAILABLE, "egress_audit_unavailable");
	}
	if let Err((status, code)) = proxy::still_active(&*scopes, &scope, &token, &origin, false).await
	{
		return audit.fail(status, code);
	}
	if permit.revocation.revoked() {
		return audit.fail(StatusCode::FORBIDDEN, "egress_credential_revoked");
	}

	let method = request.method().clone();
	let is_get = method == Method::GET;
	let is_head = method == Method::HEAD;
	let fetch = if is_get || is_head {
		classify(&origin, upstream_url.path())
	} else {
		Fetch::Artifact(Artifact {
			ecosystem: Ecosystem::File,
			name: upstream_url.path().to_owned(),
			version: None,
		})
	};
	let recorded = recorded_source(&upstream_url);
	let has_private_req_headers = request.headers().contains_key("authorization")
		|| request.headers().contains_key("cookie")
		|| request.headers().contains_key("range");

	match fetch {
		Fetch::Index(eco) if is_get || is_head => {
			handle_index(
				request,
				upstream_url,
				&origin,
				allow_http_redirect,
				eco,
				&scope,
				clients,
				scopes,
				deb_indexes,
				permit,
				audit,
			)
			.await
		}
		Fetch::Index(_) | Fetch::Artifact(_) => {
			let artifact = match fetch {
				Fetch::Artifact(artifact) => artifact,
				Fetch::Index(_) => Artifact {
					ecosystem: Ecosystem::File,
					name: upstream_url.path().to_owned(),
					version: None,
				},
			};
			let req_cacheable = is_get
				&& !has_private_req_headers
				&& !recorded.query_dropped
				&& artifact.ecosystem.cacheable()
				&& artifact.version.is_some();
			handle_artifact(
				request,
				upstream_url,
				&origin,
				allow_http_redirect,
				artifact,
				recorded.url,
				recorded.query_dropped,
				req_cacheable,
				token,
				scope,
				clients,
				scopes,
				settings,
				deb_indexes,
				permit,
				audit,
			)
			.await
		}
	}
}

fn copy_request_headers(headers: &HeaderMap, cross_origin: bool) -> HeaderMap {
	let connection = headers
		.get_all("connection")
		.iter()
		.filter_map(|v| v.to_str().ok())
		.flat_map(|v| v.split(','))
		.map(|v| v.trim().to_ascii_lowercase())
		.collect::<Vec<_>>();
	let mut out = HeaderMap::new();
	for (name, value) in headers {
		let lower = name.as_str();
		if matches!(
			lower,
			"proxy-authorization"
				| "proxy-authenticate"
				| "proxy-connection"
				| "host" | "connection"
				| "keep-alive"
				| "transfer-encoding"
				| "te" | "trailer"
				| "upgrade" | "expect"
		) || connection.iter().any(|h| h == lower)
		{
			continue;
		}
		if cross_origin && matches!(lower, "authorization" | "cookie") {
			continue;
		}
		out.append(name.clone(), value.clone());
	}
	out
}

fn copy_response_headers(headers: &HeaderMap, strip_length_and_etag: bool) -> HeaderMap {
	let connection = headers
		.get_all("connection")
		.iter()
		.filter_map(|v| v.to_str().ok())
		.flat_map(|v| v.split(','))
		.map(|v| v.trim().to_ascii_lowercase())
		.collect::<Vec<_>>();
	let mut out = HeaderMap::new();
	for (name, value) in headers {
		let lower = name.as_str();
		if matches!(
			lower,
			"proxy-authenticate"
				| "connection"
				| "keep-alive"
				| "transfer-encoding"
				| "upgrade" | "te"
				| "trailer"
		) || connection.iter().any(|h| h == lower)
		{
			continue;
		}
		if strip_length_and_etag && matches!(lower, "content-length" | "etag") {
			continue;
		}
		out.append(name.clone(), value.clone());
	}
	out
}

fn cache_control_forbids_sharing(headers: &HeaderMap) -> bool {
	headers.get_all("cache-control").iter().any(|value| {
		value.to_str().is_ok_and(|text| {
			text.split(',').any(|part| {
				let directive = part.trim().split('=').next().unwrap_or("").trim();
				directive.eq_ignore_ascii_case("private")
					|| directive.eq_ignore_ascii_case("no-store")
			})
		})
	})
}

/// Send an upstream request following at most [`MAX_REDIRECTS`] redirects, checking
/// `scope.permits_host` and scheme safety on every hop.
async fn send_with_redirects(
	client: &reqwest::Client,
	method: Method,
	initial_url: Url,
	headers: &HeaderMap,
	body: Option<Bytes>,
	allow_http_redirect: bool,
	scope: &ScopeSettings,
) -> Result<(reqwest::Response, Url, Vec<String>), (StatusCode, &'static str)> {
	let initial_origin = initial_url
		.host_str()
		.unwrap_or_default()
		.to_ascii_lowercase();
	let mut visited_hosts = vec![initial_origin.clone()];
	let mut current_url = initial_url;
	let mut current_method = method;
	let mut current_body = body;
	for hop in 0..=MAX_REDIRECTS {
		let current_host = current_url
			.host_str()
			.unwrap_or_default()
			.to_ascii_lowercase();
		let cross_origin = current_host != initial_origin;
		let mut req = client
			.request(current_method.clone(), current_url.clone())
			.headers(copy_request_headers(headers, cross_origin));
		if let Some(bytes) = &current_body {
			req = req.body(bytes.clone());
		}
		let response = req.send().await.map_err(|error| {
			if error.is_timeout() {
				(StatusCode::GATEWAY_TIMEOUT, "egress_timeout")
			} else {
				(StatusCode::BAD_GATEWAY, "egress_upstream_failed")
			}
		})?;
		if !response.status().is_redirection() {
			return Ok((response, current_url, visited_hosts));
		}
		if hop == MAX_REDIRECTS {
			return Err((StatusCode::BAD_GATEWAY, "egress_redirect_refused"));
		}
		let Some(location) = response
			.headers()
			.get(LOCATION)
			.and_then(|v| v.to_str().ok())
		else {
			return Ok((response, current_url, visited_hosts));
		};
		let Ok(next_url) = current_url.join(location) else {
			return Err((StatusCode::BAD_GATEWAY, "egress_redirect_refused"));
		};
		let scheme_ok =
			next_url.scheme() == "https" || (allow_http_redirect && next_url.scheme() == "http");
		let Some(next_host) = next_url.host_str() else {
			return Err((StatusCode::BAD_GATEWAY, "egress_redirect_refused"));
		};
		let next_host_lower = next_host.to_ascii_lowercase();
		if !scheme_ok
			|| !next_url.username().is_empty()
			|| next_url.password().is_some()
			|| next_host_lower == "aidash.internal"
			|| next_host_lower.ends_with(".aidash.internal")
			|| next_host_lower.parse::<std::net::IpAddr>().is_ok()
		{
			return Err((StatusCode::BAD_GATEWAY, "egress_redirect_refused"));
		}
		if let Err(code) = scope.permits_host(&next_host_lower) {
			return Err((StatusCode::FORBIDDEN, code));
		}
		if !visited_hosts.contains(&next_host_lower) {
			visited_hosts.push(next_host_lower);
		}
		if matches!(
			response.status(),
			StatusCode::SEE_OTHER | StatusCode::MOVED_PERMANENTLY | StatusCode::FOUND
		) && current_method != Method::GET
			&& current_method != Method::HEAD
		{
			current_method = Method::GET;
			current_body = None;
		}
		current_url = next_url;
	}
	Err((StatusCode::BAD_GATEWAY, "egress_redirect_refused"))
}

fn debit_error_status(error: &std::io::Error) -> (StatusCode, &'static str) {
	let message = error.to_string();
	if message.contains("egress_budget_exhausted") {
		(StatusCode::TOO_MANY_REQUESTS, "egress_budget_exhausted")
	} else if message.contains("egress_credential_revoked") {
		(StatusCode::FORBIDDEN, "egress_credential_revoked")
	} else {
		(
			StatusCode::SERVICE_UNAVAILABLE,
			"egress_authority_unavailable",
		)
	}
}

async fn debit_whole_buffer(
	scopes: Arc<dyn EgressScopes>,
	scope: &ScopeSettings,
	audit: &mut proxy::Audit,
	len: usize,
) -> Result<(), (StatusCode, &'static str)> {
	if len == 0 {
		return Ok(());
	}
	let mut batch = proxy::Batch::new(scopes, scope.clone(), Direction::Received, audit.report());
	if let Err(error) = batch.charge(len).await {
		return Err(debit_error_status(&error));
	}
	batch.consume(len as u64);
	audit.received.fetch_add(len as u64, Ordering::Relaxed);
	let _ = batch.report_forwarded().await;
	let _ = batch.settle().await;
	Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn handle_index(
	request: Request<hyper::body::Incoming>,
	upstream_url: Url,
	origin: &str,
	allow_http_redirect: bool,
	ecosystem: Ecosystem,
	scope: &ScopeSettings,
	clients: Clients,
	scopes: Arc<dyn EgressScopes>,
	deb_indexes: DebIndexCache,
	permit: Arc<proxy::TunnelPermit>,
	mut audit: proxy::Audit,
) -> Response<Body> {
	let method = request.method().clone();
	let req_headers = request.headers().clone();
	let (response, final_url, _) = match send_with_redirects(
		&clients.public,
		method.clone(),
		upstream_url,
		&req_headers,
		None,
		allow_http_redirect,
		scope,
	)
	.await
	{
		Ok(res) => res,
		Err((status, code)) => return audit.fail(status, code),
	};
	let status = response.status();

	// PyPI `/simple/` HTML/JSON rewriting (32 MiB cap, drops ETag and Content-Length).
	if ecosystem == Ecosystem::Pypi
		&& status == StatusCode::OK
		&& method == Method::GET
		&& (final_url.path() == "/simple" || final_url.path().starts_with("/simple/"))
	{
		let mut headers = copy_response_headers(response.headers(), true);
		headers.remove(ETAG);
		headers.remove(CONTENT_LENGTH);
		let mut stream = response.bytes_stream();
		let mut buf = Vec::new();
		while let Some(chunk) = stream.next().await {
			if permit.revocation.revoked() {
				return audit.fail(StatusCode::FORBIDDEN, "egress_credential_revoked");
			}
			let Ok(chunk) = chunk else {
				return audit.fail(StatusCode::BAD_GATEWAY, "upstream_interrupted");
			};
			if buf.len().saturating_add(chunk.len()) > MAX_PYPI_SIMPLE_BYTES {
				return audit.fail(StatusCode::BAD_GATEWAY, PACKAGE_TOO_LARGE);
			}
			buf.extend_from_slice(&chunk);
		}
		let rewritten = rewrite_pypi_simple_body(&buf).unwrap_or(buf);
		if let Err((status, code)) =
			debit_whole_buffer(scopes.clone(), scope, &mut audit, rewritten.len()).await
		{
			return audit.fail(status, code);
		}
		headers.insert(CONTENT_LENGTH, HeaderValue::from(rewritten.len()));
		audit.outcome = "completed";
		audit.finish().await;
		let mut out = Response::new(
			Full::new(Bytes::from(rewritten))
				.map_err(|never| match never {})
				.boxed_unsync(),
		);
		*out.status_mut() = status;
		*out.headers_mut() = headers;
		return out;
	}

	// Stream other indexes (npm packuments, Debian `/dists/`), debiting bytes and capturing
	// Debian `Packages` hashes for authenticated origins.
	let mut headers = copy_response_headers(response.headers(), false);
	let capture_deb = ecosystem == Ecosystem::Deb
		&& status == StatusCode::OK
		&& method == Method::GET
		&& is_authenticated_deb_host(origin);
	let index_origin = origin.to_owned();
	let index_path = final_url.path().to_owned();
	// Strip Content-Length on streamed bodies so Hyper uses chunked framing and always polls
	// the stream through EOF (`None`), ensuring Debian index parsing, debit settlement, and
	// audit completion finish deterministically before the final chunk.
	if method != Method::HEAD {
		headers.remove(CONTENT_LENGTH);
	}
	let mut downstream = response.bytes_stream();
	let mut batch = proxy::Batch::new(
		scopes.clone(),
		scope.clone(),
		Direction::Received,
		audit.report(),
	);
	let received_counter = audit.received.clone();
	let mut revocation = permit.revocation.clone();
	let output = async_stream::try_stream! {
		let _permit = permit;
		let mut deb_buf = if capture_deb { Some(Vec::new()) } else { None };
		let mut error_code: Option<&'static str> = None;
		loop {
			// allow-same-task-mux: pure egress package index stream racing revocation watch; no DB tx, provider, or Runner work
			let next = tokio::select! {
				biased;
				_ = revocation.cancelled() => {
					error_code = Some("egress_credential_revoked");
					break;
				}
				next = downstream.next() => next,
			};
			let Some(chunk) = next else {
				break;
			};
			let chunk = match chunk {
				Ok(bytes) => bytes,
				Err(_) => {
					error_code = Some("upstream_interrupted");
					break;
				}
			};
			if let Err(error) = batch.charge(chunk.len()).await {
				error_code = Some(debit_error_status(&error).1);
				break;
			}
			batch.consume(chunk.len() as u64);
			received_counter.fetch_add(chunk.len() as u64, Ordering::Relaxed);
			if let Some(buf) = &mut deb_buf {
				if buf.len().saturating_add(chunk.len()) <= MAX_DEB_PACKAGES_BYTES {
					buf.extend_from_slice(&chunk);
				} else {
					deb_buf = None;
				}
			}
			yield Frame::data(chunk);
		}
		let _ = batch.report_forwarded().await;
		let _ = batch.settle().await;
		if let Some(code) = error_code {
			audit.outcome = code;
			audit.error = Some(code);
			audit.finish().await;
			Err(io_error(code))?;
		}
		if let Some(raw) = deb_buf {
			let entries = parse_deb_packages_index(&index_origin, &index_path, &raw);
			if !entries.is_empty() {
				deb_indexes.insert(format!("{index_origin}{index_path}"), entries);
			}
		}
		audit.outcome = "completed";
		audit.finish().await;
	};
	let mut out = Response::new(StreamBody::new(output).boxed_unsync());
	*out.status_mut() = status;
	*out.headers_mut() = headers;
	out
}

fn refusal_response(code: &str) -> Response<Body> {
	let status = match code {
		INSPECTION_UNAVAILABLE | INSPECTION_PENDING => StatusCode::SERVICE_UNAVAILABLE,
		PACKAGE_TOO_LARGE => StatusCode::PAYLOAD_TOO_LARGE,
		"egress_budget_exhausted" => StatusCode::TOO_MANY_REQUESTS,
		_ => StatusCode::FORBIDDEN,
	};
	let mut resp = Response::builder()
		.status(status)
		.header("content-type", "application/json")
		.header("cache-control", "no-store")
		.body(
			Full::new(Bytes::from(
				serde_json::json!({ "error": code }).to_string(),
			))
			.map_err(|never| match never {})
			.boxed_unsync(),
		)
		.unwrap();
	if code == INSPECTION_PENDING {
		resp.headers_mut()
			.insert(RETRY_AFTER, HeaderValue::from_static("30"));
	}
	resp
}

#[allow(clippy::too_many_arguments)]
async fn handle_artifact(
	request: Request<hyper::body::Incoming>,
	upstream_url: Url,
	origin: &str,
	allow_http_redirect: bool,
	artifact: Artifact,
	recorded_url: String,
	query_dropped: bool,
	req_cacheable: bool,
	token: String,
	scope: ScopeSettings,
	clients: Clients,
	scopes: Arc<dyn EgressScopes>,
	settings: Arc<GatewaySettings>,
	deb_indexes: DebIndexCache,
	permit: Arc<proxy::TunnelPermit>,
	mut audit: proxy::Audit,
) -> Response<Body> {
	let download_id = Uuid::new_v4();

	// 1. Ask PackageAuthority (prescreen + Tenant cache lookup).
	if let Some(packages) = &settings.packages {
		let open = OpenDownload {
			id: download_id,
			url: recorded_url.clone(),
			query_dropped,
			artifact: artifact.clone(),
			cacheable: req_cacheable,
		};
		match packages.open(&token, open).await {
			Ok(Opened::Refused { code }) => {
				audit.outcome = "refused";
				audit.finish().await;
				return refusal_response(&code);
			}
			Ok(Opened::Hit {
				entry,
				sha256,
				size,
				hosts,
				verified_by,
			}) => {
				// Defense in depth: recheck every host on the cached entry.
				let mut host_err = None;
				for host in &hosts {
					if let Err(code) = scope.permits_host(host) {
						host_err = Some(code);
						break;
					}
				}
				if let Some(code) = host_err {
					return audit.fail(StatusCode::FORBIDDEN, code);
				}
				if let Some(objects) = &settings.package_objects
					&& let Some(response) = try_serve_cache_hit(
						entry,
						&sha256,
						size,
						hosts,
						verified_by,
						download_id,
						&recorded_url,
						query_dropped,
						&artifact,
						&token,
						&scope,
						scopes.clone(),
						packages.clone(),
						objects.clone(),
						permit.clone(),
						&mut audit,
					)
					.await
				{
					return response;
				}
				// Missing, corrupted, or storage outage -> fall through to upstream fetch (EG11, EG17).
			}
			Ok(Opened::Miss) => {}
			Err(error) => {
				let refusal = Refusal::of(&error);
				if !refusal.temporary() {
					return audit.fail(refusal.status, refusal.code);
				}
				if scope.inspect_downloads {
					audit.outcome = INSPECTION_UNAVAILABLE;
					audit.finish().await;
					return refusal_response(INSPECTION_UNAVAILABLE);
				}
			}
		}
	} else if scope.inspect_downloads {
		// Fail closed: inspection mode requires PackageAuthority.
		audit.outcome = INSPECTION_UNAVAILABLE;
		audit.finish().await;
		return refusal_response(INSPECTION_UNAVAILABLE);
	}

	// 2. Collect request body if non-GET (e.g. git-upload-pack / GraphQL in inspection mode).
	let (parts, incoming_body) = request.into_parts();
	let req_body = if matches!(parts.method, Method::GET | Method::HEAD) {
		None
	} else {
		match http_body_util::Limited::new(incoming_body, 64 * 1024 * 1024)
			.collect()
			.await
		{
			Ok(collected) => Some(collected.to_bytes()),
			Err(_) => return audit.fail(StatusCode::PAYLOAD_TOO_LARGE, PACKAGE_TOO_LARGE),
		}
	};

	// 3. Fetch upstream with bounded redirect checks.
	let (response, final_url, visited_hosts) = match send_with_redirects(
		&clients.public,
		parts.method.clone(),
		upstream_url,
		&parts.headers,
		req_body,
		allow_http_redirect,
		&scope,
	)
	.await
	{
		Ok(res) => res,
		Err((status, code)) => return audit.fail(status, code),
	};
	let status = response.status();
	let resp_headers = copy_response_headers(response.headers(), false);
	let resp_cacheable = req_cacheable
		&& status == StatusCode::OK
		&& !response.headers().contains_key("set-cookie")
		&& !cache_control_forbids_sharing(response.headers());
	let declared_len = response
		.headers()
		.get(CONTENT_LENGTH)
		.and_then(|v| v.to_str().ok())
		.and_then(|v| v.parse::<u64>().ok());

	// 4. Inspection mode: stage completely in object storage, inspect & settle before byte 0!
	if scope.inspect_downloads {
		return deliver_inspected(
			response,
			status,
			resp_headers,
			declared_len,
			resp_cacheable,
			final_url,
			origin,
			visited_hosts,
			download_id,
			recorded_url,
			query_dropped,
			artifact,
			token,
			scope,
			clients,
			scopes,
			settings,
			deb_indexes,
			permit,
			audit,
		)
		.await;
	}

	// 5. Default mode: stream to client while teeing cacheable bytes to staged object storage.
	deliver_streaming(
		response,
		status,
		resp_headers,
		declared_len,
		resp_cacheable,
		final_url,
		origin.to_owned(),
		visited_hosts,
		download_id,
		recorded_url,
		query_dropped,
		artifact,
		token,
		scope,
		clients,
		scopes,
		settings,
		deb_indexes,
		permit,
		audit,
	)
}

/// Verify a cached object's SHA-256 and exact length BEFORE sending a single byte (EG11).
/// Returns `None` on corruption/missing/outage so the caller transparently refetches upstream.
#[allow(clippy::too_many_arguments)]
async fn try_serve_cache_hit(
	entry: Uuid,
	expected_sha256: &str,
	expected_size: u64,
	hosts: Vec<String>,
	verified_by: String,
	download_id: Uuid,
	recorded_url: &str,
	query_dropped: bool,
	artifact: &Artifact,
	token: &str,
	scope: &ScopeSettings,
	scopes: Arc<dyn EgressScopes>,
	packages: Arc<dyn PackageAuthority>,
	objects: Arc<dyn PackageObjects>,
	permit: Arc<proxy::TunnelPermit>,
	audit: &mut proxy::Audit,
) -> Option<Response<Body>> {
	let reader = match objects.get(scope.tenant_id, entry).await {
		Ok(Some(reader)) => reader,
		Ok(None) => {
			let _ = packages.broken(token, entry).await;
			return None;
		}
		Err(_) => return None,
	};
	// Hash the entire object before byte 0 is written to the client (EG11).
	let verified = verify_reader_sha256(reader, expected_sha256, expected_size, &permit).await;
	match verified {
		VerifyReader::Ok => {}
		VerifyReader::Revoked => {
			return Some(audit.fail(StatusCode::FORBIDDEN, "egress_credential_revoked"));
		}
		VerifyReader::Mismatch => {
			let _ = packages.broken(token, entry).await;
			return None;
		}
		VerifyReader::IoError => return None,
	}
	// Open fresh stream to deliver verified bytes.
	let mut delivery = match objects.get(scope.tenant_id, entry).await {
		Ok(Some(reader)) => reader,
		_ => return None,
	};

	// Record cache hit event in run_package_events.
	let _ = packages
		.settle(
			token,
			SettledDownload {
				id: download_id,
				url: recorded_url.to_owned(),
				query_dropped,
				hosts,
				artifact: artifact.clone(),
				sha256: expected_sha256.to_owned(),
				size: expected_size,
				staged: None,
				verification: Verification::verified(verified_by, expected_sha256.to_owned()),
				outcome: "cache_hit".into(),
			},
		)
		.await;

	let mut batch = proxy::Batch::new(
		scopes.clone(),
		scope.clone(),
		Direction::Received,
		audit.report(),
	);
	let received_counter = audit.received.clone();
	let mut revocation = permit.revocation.clone();
	// Take ownership of audit for completion at end of stream.
	let mut stream_audit = audit.take_for_stream();
	let output = async_stream::try_stream! {
		let _permit = permit;
		let mut buf = vec![0u8; 64 * 1024];
		let mut error_code: Option<&'static str> = None;
		loop {
			// allow-same-task-mux: pure egress cache-hit stream racing revocation watch; no DB tx, provider, or Runner work
			let read = tokio::select! {
				biased;
				_ = revocation.cancelled() => {
					error_code = Some("egress_credential_revoked");
					break;
				}
				read = delivery.read(&mut buf) => read,
			};
			match read {
				Ok(0) => break,
				Ok(n) => {
					if let Err(error) = batch.charge(n).await {
						error_code = Some(debit_error_status(&error).1);
						break;
					}
					batch.consume(n as u64);
					received_counter.fetch_add(n as u64, Ordering::Relaxed);
					yield Frame::data(Bytes::copy_from_slice(&buf[..n]));
				}
				Err(_) => {
					error_code = Some("cache_read_failed");
					break;
				}
			}
		}
		let _ = batch.report_forwarded().await;
		let _ = batch.settle().await;
		if let Some(code) = error_code {
			stream_audit.outcome = code;
			stream_audit.error = Some(code);
			stream_audit.finish().await;
			Err(io_error(code))?;
		}
		stream_audit.outcome = "completed";
		stream_audit.finish().await;
	};
	let mut response = Response::new(StreamBody::new(output).boxed_unsync());
	*response.status_mut() = StatusCode::OK;
	Some(response)
}

enum VerifyReader {
	Ok,
	Mismatch,
	Revoked,
	IoError,
}

async fn verify_reader_sha256(
	mut reader: BlobReader,
	expected_sha256: &str,
	expected_size: u64,
	permit: &proxy::TunnelPermit,
) -> VerifyReader {
	let mut revocation = permit.revocation.clone();
	let mut hash = Sha256::new();
	let mut total = 0u64;
	let mut buf = vec![0u8; 64 * 1024];
	loop {
		// allow-same-task-mux: pure egress cache-hit hash verification racing revocation watch; no DB tx, provider, or Runner work
		let read = tokio::select! {
			biased;
			_ = revocation.cancelled() => return VerifyReader::Revoked,
			read = reader.read(&mut buf) => read,
		};
		match read {
			Ok(0) => break,
			Ok(n) => {
				total = match total.checked_add(n as u64) {
					Some(next) if next <= expected_size => next,
					_ => return VerifyReader::Mismatch,
				};
				hash.update(&buf[..n]);
			}
			Err(_) => return VerifyReader::IoError,
		}
	}
	if total != expected_size {
		return VerifyReader::Mismatch;
	}
	let actual = format!("{:x}", hash.finalize());
	if actual.eq_ignore_ascii_case(expected_sha256) {
		VerifyReader::Ok
	} else {
		VerifyReader::Mismatch
	}
}

async fn verify_upstream_artifact(
	clients: &Clients,
	deb_indexes: &DebIndexCache,
	origin: &str,
	final_url: &Url,
	artifact: &Artifact,
	digests: &ArtifactDigests,
) -> Verification {
	match artifact.ecosystem {
		Ecosystem::Npm | Ecosystem::Pypi => {
			registry_integrity(&clients.public, artifact, final_url, digests).await
		}
		Ecosystem::Deb => {
			if is_authenticated_deb_host(origin)
				&& let Some(expected_sha256) = deb_indexes.lookup(origin, final_url.path())
				&& expected_sha256.eq_ignore_ascii_case(&digests.sha256_hex)
			{
				Verification::verified("deb_packages_index", format!("sha256:{expected_sha256}"))
			} else {
				Verification::Unverifiable
			}
		}
		Ecosystem::File => Verification::Unverifiable,
	}
}

#[allow(clippy::too_many_arguments)]
async fn deliver_inspected(
	response: reqwest::Response,
	status: StatusCode,
	mut resp_headers: HeaderMap,
	declared_len: Option<u64>,
	resp_cacheable: bool,
	final_url: Url,
	origin: &str,
	visited_hosts: Vec<String>,
	download_id: Uuid,
	recorded_url: String,
	query_dropped: bool,
	artifact: Artifact,
	token: String,
	scope: ScopeSettings,
	clients: Clients,
	scopes: Arc<dyn EgressScopes>,
	settings: Arc<GatewaySettings>,
	deb_indexes: DebIndexCache,
	permit: Arc<proxy::TunnelPermit>,
	mut audit: proxy::Audit,
) -> Response<Body> {
	if declared_len.is_some_and(|len| len > MAX_INSPECT_BYTES) {
		audit.outcome = PACKAGE_TOO_LARGE;
		audit.finish().await;
		return refusal_response(PACKAGE_TOO_LARGE);
	}
	let (Some(packages), Some(objects)) =
		(settings.packages.clone(), settings.package_objects.clone())
	else {
		audit.outcome = INSPECTION_UNAVAILABLE;
		audit.finish().await;
		return refusal_response(INSPECTION_UNAVAILABLE);
	};

	let staged_id = Uuid::new_v4();
	let (mut writer, reader) = tokio::io::duplex(64 * 1024);
	let upload_objects = objects.clone();
	let tenant_id = scope.tenant_id;
	let uploader = tokio::spawn(async move {
		upload_objects
			.put(tenant_id, staged_id, Box::pin(reader))
			.await
	});

	let mut downstream = response.bytes_stream();
	let mut revocation = permit.revocation.clone();
	let mut sha256 = Sha256::new();
	let mut sha384 = Sha384::new();
	let mut sha512 = Sha512::new();
	let mut size = 0u64;
	let mut stage_error: Option<(StatusCode, &'static str)> = None;

	loop {
		// allow-same-task-mux: pure egress inspected staging stream racing revocation watch; no DB tx, provider, or Runner work
		let next = tokio::select! {
			biased;
			_ = revocation.cancelled() => {
				stage_error = Some((StatusCode::FORBIDDEN, "egress_credential_revoked"));
				break;
			}
			next = downstream.next() => next,
		};
		let Some(chunk) = next else {
			break;
		};
		let Ok(chunk) = chunk else {
			stage_error = Some((StatusCode::BAD_GATEWAY, "upstream_interrupted"));
			break;
		};
		size = match size.checked_add(chunk.len() as u64) {
			Some(next) if next <= MAX_INSPECT_BYTES => next,
			_ => {
				stage_error = Some((StatusCode::PAYLOAD_TOO_LARGE, PACKAGE_TOO_LARGE));
				break;
			}
		};
		sha256.update(&chunk);
		sha384.update(&chunk);
		sha512.update(&chunk);
		if writer.write_all(&chunk).await.is_err() {
			stage_error = Some((StatusCode::SERVICE_UNAVAILABLE, INSPECTION_UNAVAILABLE));
			break;
		}
	}
	drop(writer);
	if let Some((err_status, err_code)) = stage_error {
		let _ = uploader.await;
		let _ = objects.delete(tenant_id, staged_id).await;
		audit.outcome = err_code;
		audit.error = Some(err_code);
		audit.finish().await;
		if err_code == PACKAGE_TOO_LARGE || err_code == INSPECTION_UNAVAILABLE {
			return refusal_response(err_code);
		}
		return failure(err_status, err_code);
	}
	match uploader.await {
		Ok(Ok(_)) => {}
		_ => {
			let _ = objects.delete(tenant_id, staged_id).await;
			audit.outcome = INSPECTION_UNAVAILABLE;
			audit.finish().await;
			return refusal_response(INSPECTION_UNAVAILABLE);
		}
	}

	let b64 = base64::engine::general_purpose::STANDARD;
	let sha256_bytes = sha256.finalize();
	let digests = ArtifactDigests {
		sha256_hex: format!("{:x}", sha256_bytes),
		sha256_b64: b64.encode(sha256_bytes),
		sha384_b64: b64.encode(sha384.finalize()),
		sha512_b64: b64.encode(sha512.finalize()),
	};

	let verification = if resp_cacheable && size <= MAX_CACHEABLE_BYTES {
		verify_upstream_artifact(
			&clients,
			&deb_indexes,
			origin,
			&final_url,
			&artifact,
			&digests,
		)
		.await
	} else {
		Verification::Unverifiable
	};

	let settle_req = SettledDownload {
		id: download_id,
		url: recorded_url,
		query_dropped,
		hosts: visited_hosts,
		artifact,
		sha256: digests.sha256_hex,
		size,
		staged: Some(staged_id),
		verification,
		outcome: "downloaded".into(),
	};

	let verdict =
		match tokio::time::timeout(INSPECTION_WAIT, packages.settle(&token, settle_req)).await {
			Ok(Ok(verdict)) => verdict,
			Ok(Err(_)) => {
				let _ = objects.delete(tenant_id, staged_id).await;
				audit.outcome = INSPECTION_UNAVAILABLE;
				audit.finish().await;
				return refusal_response(INSPECTION_UNAVAILABLE);
			}
			Err(_) => {
				let _ = objects.delete(tenant_id, staged_id).await;
				audit.outcome = INSPECTION_PENDING;
				audit.finish().await;
				return refusal_response(INSPECTION_PENDING);
			}
		};

	let publish = match verdict {
		Verdict::Deliver { publish } => publish,
		Verdict::Pending => {
			let _ = objects.delete(tenant_id, staged_id).await;
			audit.outcome = INSPECTION_PENDING;
			audit.finish().await;
			return refusal_response(INSPECTION_PENDING);
		}
		Verdict::Refused { code, .. } => {
			let _ = objects.delete(tenant_id, staged_id).await;
			audit.outcome = PACKAGE_REFUSED;
			audit.finish().await;
			return refusal_response(&code);
		}
	};

	let mut delivery = match objects.get(tenant_id, staged_id).await {
		Ok(Some(reader)) => reader,
		_ => {
			if !publish {
				let _ = objects.delete(tenant_id, staged_id).await;
			}
			return audit.fail(StatusCode::SERVICE_UNAVAILABLE, INSPECTION_UNAVAILABLE);
		}
	};

	let cleanup = (!publish).then(|| StagedCleanup {
		objects: objects.clone(),
		tenant: tenant_id,
		id: staged_id,
	});
	let mut batch = proxy::Batch::new(
		scopes.clone(),
		scope.clone(),
		Direction::Received,
		audit.report(),
	);
	let received_counter = audit.received.clone();
	let mut revocation = permit.revocation.clone();
	let output = async_stream::try_stream! {
		let _permit = permit;
		let _cleanup = cleanup;
		let mut buf = vec![0u8; 64 * 1024];
		let mut error_code: Option<&'static str> = None;
		loop {
			// allow-same-task-mux: pure egress inspected delivery stream racing revocation watch; no DB tx, provider, or Runner work
			let read = tokio::select! {
				biased;
				_ = revocation.cancelled() => {
					error_code = Some("egress_credential_revoked");
					break;
				}
				read = delivery.read(&mut buf) => read,
			};
			match read {
				Ok(0) => break,
				Ok(n) => {
					if let Err(error) = batch.charge(n).await {
						error_code = Some(debit_error_status(&error).1);
						break;
					}
					batch.consume(n as u64);
					received_counter.fetch_add(n as u64, Ordering::Relaxed);
					yield Frame::data(Bytes::copy_from_slice(&buf[..n]));
				}
				Err(_) => {
					error_code = Some("upstream_interrupted");
					break;
				}
			}
		}
		let _ = batch.report_forwarded().await;
		let _ = batch.settle().await;
		if let Some(code) = error_code {
			audit.outcome = code;
			audit.error = Some(code);
			audit.finish().await;
			Err(io_error(code))?;
		}
		audit.outcome = "completed";
		audit.finish().await;
	};
	let mut out = Response::new(StreamBody::new(output).boxed_unsync());
	*out.status_mut() = status;
	resp_headers.remove(CONTENT_LENGTH);
	*out.headers_mut() = resp_headers;
	out
}

/// Drops an unpublished staged object asynchronously when a response stream finishes or aborts.
struct StagedCleanup {
	objects: Arc<dyn PackageObjects>,
	tenant: aidash_domain::TenantId,
	id: Uuid,
}

impl Drop for StagedCleanup {
	fn drop(&mut self) {
		if let Ok(handle) = tokio::runtime::Handle::try_current() {
			let objects = self.objects.clone();
			let tenant = self.tenant;
			let id = self.id;
			handle.spawn(async move {
				let _ = objects.delete(tenant, id).await;
			});
		}
	}
}

#[allow(clippy::too_many_arguments)]
fn deliver_streaming(
	response: reqwest::Response,
	status: StatusCode,
	mut resp_headers: HeaderMap,
	declared_len: Option<u64>,
	resp_cacheable: bool,
	final_url: Url,
	origin: String,
	visited_hosts: Vec<String>,
	download_id: Uuid,
	recorded_url: String,
	query_dropped: bool,
	artifact: Artifact,
	token: String,
	scope: ScopeSettings,
	clients: Clients,
	scopes: Arc<dyn EgressScopes>,
	settings: Arc<GatewaySettings>,
	deb_indexes: DebIndexCache,
	permit: Arc<proxy::TunnelPermit>,
	mut audit: proxy::Audit,
) -> Response<Body> {
	let should_stage = resp_cacheable
		&& settings.packages.is_some()
		&& settings.package_objects.is_some()
		&& declared_len.is_none_or(|len| len <= MAX_CACHEABLE_BYTES);

	let mut staged_writer = None;
	let mut staged_task = None;
	let staged_id = should_stage.then(Uuid::new_v4);
	if let (Some(id), Some(objects)) = (staged_id, settings.package_objects.clone()) {
		let (writer, reader) = tokio::io::duplex(64 * 1024);
		let tenant = scope.tenant_id;
		staged_writer = Some(writer);
		staged_task = Some(tokio::spawn(async move {
			objects.put(tenant, id, Box::pin(reader)).await
		}));
	}

	let mut downstream = response.bytes_stream();
	let mut batch = proxy::Batch::new(
		scopes.clone(),
		scope.clone(),
		Direction::Received,
		audit.report(),
	);
	let received_counter: Arc<AtomicU64> = audit.received.clone();
	let mut revocation = permit.revocation.clone();
	let tenant_id = scope.tenant_id;

	let output = async_stream::try_stream! {
		let _permit = permit;
		let mut sha256 = Sha256::new();
		let mut sha384 = Sha384::new();
		let mut sha512 = Sha512::new();
		let mut size = 0u64;
		let mut error_code: Option<&'static str> = None;
		// Arm cleanup guard so dropping the stream mid-body deletes any staged object (EG25).
		let mut cleanup = staged_id.zip(settings.package_objects.clone()).map(|(id, objects)| {
			StagedCleanup { objects, tenant: tenant_id, id }
		});

		loop {
			// allow-same-task-mux: pure egress package tee stream racing revocation watch; no DB tx, provider, or Runner work
			let next = tokio::select! {
				biased;
				_ = revocation.cancelled() => {
					error_code = Some("egress_credential_revoked");
					break;
				}
				next = downstream.next() => next,
			};
			let Some(chunk) = next else {
				break;
			};
			let chunk = match chunk {
				Ok(bytes) => bytes,
				Err(_) => {
					error_code = Some("upstream_interrupted");
					break;
				}
			};
			if let Err(error) = batch.charge(chunk.len()).await {
				error_code = Some(debit_error_status(&error).1);
				break;
			}
			batch.consume(chunk.len() as u64);
			received_counter.fetch_add(chunk.len() as u64, Ordering::Relaxed);
			size = size.saturating_add(chunk.len() as u64);
			sha256.update(&chunk);
			sha384.update(&chunk);
			sha512.update(&chunk);
			if let Some(writer) = &mut staged_writer
				&& (size > MAX_CACHEABLE_BYTES || writer.write_all(&chunk).await.is_err())
			{
				// Staging failed or exceeded cache limit: drop staging, never fail download (EG17).
				staged_writer = None;
			}
			yield Frame::data(chunk);
		}

		drop(staged_writer);
		let _ = batch.report_forwarded().await;
		let _ = batch.settle().await;

		if let Some(code) = error_code {
			if let Some(task) = staged_task.take() {
				task.abort();
			}
			// `cleanup` drops here and deletes any staged object.
			audit.outcome = code;
			audit.error = Some(code);
			audit.finish().await;
			Err(io_error(code))?;
		}

		let mut staged_ok = false;
		if let Some(task) = staged_task.take()
			&& let Ok(Ok(_)) = task.await
			&& size <= MAX_CACHEABLE_BYTES
		{
			staged_ok = true;
		}

		let b64 = base64::engine::general_purpose::STANDARD;
		let sha256_bytes = sha256.finalize();
		let digests = ArtifactDigests {
			sha256_hex: format!("{:x}", sha256_bytes),
			sha256_b64: b64.encode(sha256_bytes),
			sha384_b64: b64.encode(sha384.finalize()),
			sha512_b64: b64.encode(sha512.finalize()),
		};

		let verification = if staged_ok && resp_cacheable {
			verify_upstream_artifact(&clients, &deb_indexes, &origin, &final_url, &artifact, &digests).await
		} else {
			Verification::Unverifiable
		};
		let verified_staged = if staged_ok && verification.is_verified() {
			staged_id
		} else {
			None
		};

		let mut keep_staged = false;
		if let Some(packages) = &settings.packages {
			let settled = packages
				.settle(
					&token,
					SettledDownload {
						id: download_id,
						url: recorded_url,
						query_dropped,
						hosts: visited_hosts,
						artifact,
						sha256: digests.sha256_hex,
						size,
						staged: verified_staged,
						verification,
						outcome: "downloaded".into(),
					},
				)
				.await;
			if matches!(settled, Ok(Verdict::Deliver { publish: true })) && verified_staged.is_some() {
				keep_staged = true;
			}
		}
		if keep_staged {
			// Disarm cleanup: the cache entry now owns this object.
			if let Some(guard) = cleanup.take() {
				std::mem::forget(guard);
			}
		}
		audit.outcome = "completed";
		audit.finish().await;
	};
	let mut out = Response::new(StreamBody::new(output).boxed_unsync());
	*out.status_mut() = status;
	resp_headers.remove(CONTENT_LENGTH);
	*out.headers_mut() = resp_headers;
	out
}

#[cfg(test)]
mod tests;
