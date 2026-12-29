//! HTTP response rendering shared by application views.
pub mod json;
mod observability;
pub mod validated_json;
pub(crate) mod waiting;
use reinhardt::StatusCode;
use reinhardt::core::validators::Validate as ValidateRules;
use reinhardt::{Response, http::ViewResult};
use serde::Serialize;

pub fn json<T: Serialize>(result: crate::Result<T>) -> ViewResult<Response> {
	match result {
		Ok(value) => Response::ok().with_json(&value),
		Err(error) => Ok(error.http_response()),
	}
}

pub fn response(result: crate::Result<Response>) -> ViewResult<Response> {
	Ok(result.unwrap_or_else(crate::Error::http_response))
}

pub fn validate<T: ValidateRules>(value: &T) -> crate::Result<()> {
	value.validate().map_err(|error| {
		crate::Error::Invalid(format!(
			"invalid request fields: {}",
			error
				.field_errors()
				.keys()
				.map(|field| field.as_ref())
				.collect::<Vec<_>>()
				.join(", ")
		))
	})
}

pub fn json_status<T: Serialize>(
	result: crate::Result<T>,
	status: StatusCode,
) -> ViewResult<Response> {
	match result {
		Ok(value) => Response::new(status).with_json(&value),
		Err(error) => Ok(error.http_response()),
	}
}

pub fn status(result: crate::Result<StatusCode>) -> ViewResult<Response> {
	response(result.map(Response::new))
}

#[derive(Clone, Debug)]
pub struct Settings {
	pub timeout: Duration,
	pub concurrency: usize,
	pub sse_connections: usize,
	pub auth_burst: u32,
	pub auth_period: Duration,
	/// `/auth/login` discovery budget, separate from the general `/auth/*` one.
	pub auth_discovery_burst: u32,
	pub auth_discovery_period: Duration,
	/// Socket peers (exact IPs or CIDR networks) allowed to supply a sanitized, single X-Real-IP.
	pub auth_trusted_proxy_ips: Vec<ProxyNetwork>,
	pub actor_burst: u32,
	pub actor_period: Duration,
	pub peer_burst: u32,
	pub peer_period: Duration,
}
impl Default for Settings {
	fn default() -> Self {
		Self {
			timeout: Duration::from_secs(30),
			concurrency: 128,
			sse_connections: 128,
			auth_burst: 30,
			auth_period: Duration::from_secs(2),
			auth_discovery_burst: 10,
			auth_discovery_period: Duration::from_secs(6),
			auth_trusted_proxy_ips: Vec::new(),
			actor_burst: 120,
			actor_period: Duration::from_millis(100),
			peer_burst: 240,
			peer_period: Duration::from_millis(50),
		}
	}
}
/// A trusted proxy network. A plain IP is a full-length prefix and matches only itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProxyNetwork {
	address: IpAddr,
	prefix: u32,
}
impl ProxyNetwork {
	fn width(address: IpAddr) -> u32 {
		if address.is_ipv4() { 32 } else { 128 }
	}
	fn bits(address: IpAddr) -> u128 {
		match address {
			IpAddr::V4(address) => u32::from(address).into(),
			IpAddr::V6(address) => address.into(),
		}
	}
	fn masked(&self, address: IpAddr) -> u128 {
		let host = Self::width(address) - self.prefix;
		Self::bits(address) & u128::MAX.checked_shl(host).unwrap_or(0)
	}
	pub fn contains(&self, address: IpAddr) -> bool {
		address.is_ipv4() == self.address.is_ipv4()
			&& self.masked(address) == Self::bits(self.address)
	}
}
impl std::str::FromStr for ProxyNetwork {
	type Err = crate::Error;
	fn from_str(raw: &str) -> crate::Result<Self> {
		let invalid = || crate::Error::Invalid("invalid AIDASH_AUTH_TRUSTED_PROXY_IPS".into());
		let (address, prefix) = raw
			.split_once('/')
			.map_or((raw, None), |(a, p)| (a, Some(p)));
		let address: IpAddr = address.parse().map_err(|_| invalid())?;
		let width = Self::width(address);
		let prefix = match prefix {
			None => width,
			Some(prefix) if !prefix.is_empty() && prefix.bytes().all(|b| b.is_ascii_digit()) => {
				prefix
					.parse()
					.ok()
					.filter(|p| *p <= width)
					.ok_or_else(invalid)?
			}
			Some(_) => return Err(invalid()),
		};
		let network = Self { address, prefix };
		// Host bits set usually mean a mistyped network; refuse rather than widen it.
		if network.masked(address) != Self::bits(address) {
			return Err(invalid());
		}
		Ok(network)
	}
}
impl Settings {
	pub fn from_env() -> crate::Result<Self> {
		fn value(name: &str, default: u64, maximum: u64) -> crate::Result<u64> {
			let value = match std::env::var(name) {
				Ok(raw) => raw
					.parse()
					.map_err(|_| crate::Error::Invalid(format!("invalid {name}")))?,
				Err(std::env::VarError::NotPresent) => default,
				Err(_) => return Err(crate::Error::Invalid(format!("invalid {name}"))),
			};
			if value == 0 || value > maximum {
				return Err(crate::Error::Invalid(format!(
					"{name} must be 1..={maximum}"
				)));
			}
			Ok(value)
		}
		let defaults = Self::default();
		Ok(Self {
			auth_trusted_proxy_ips: match std::env::var("AIDASH_AUTH_TRUSTED_PROXY_IPS") {
				Ok(raw) if raw.trim().is_empty() => Vec::new(),
				Ok(raw) => raw
					.split(',')
					.map(|ip| {
						ip.trim().parse().map_err(|_| {
							crate::Error::Invalid("invalid AIDASH_AUTH_TRUSTED_PROXY_IPS".into())
						})
					})
					.collect::<crate::Result<Vec<_>>>()?,
				Err(std::env::VarError::NotPresent) => Vec::new(),
				Err(_) => {
					return Err(crate::Error::Invalid(
						"invalid AIDASH_AUTH_TRUSTED_PROXY_IPS".into(),
					));
				}
			},
			auth_period: Duration::from_millis(value(
				"AIDASH_AUTH_RATE_PERIOD_MS",
				defaults.auth_period.as_millis() as u64,
				3600000,
			)?),
			auth_discovery_period: Duration::from_millis(value(
				"AIDASH_AUTH_DISCOVERY_RATE_PERIOD_MS",
				defaults.auth_discovery_period.as_millis() as u64,
				3600000,
			)?),
			actor_period: Duration::from_millis(value(
				"AIDASH_API_RATE_PERIOD_MS",
				defaults.actor_period.as_millis() as u64,
				3600000,
			)?),
			peer_period: Duration::from_millis(value(
				"AIDASH_PEER_RATE_PERIOD_MS",
				defaults.peer_period.as_millis() as u64,
				3600000,
			)?),
			timeout: Duration::from_secs(value(
				"AIDASH_HTTP_TIMEOUT_SECONDS",
				defaults.timeout.as_secs(),
				3600,
			)?),
			concurrency: value(
				"AIDASH_HTTP_CONCURRENCY",
				defaults.concurrency as u64,
				65536,
			)? as usize,
			sse_connections: value(
				"AIDASH_SSE_CONNECTIONS",
				defaults.sse_connections as u64,
				65536,
			)? as usize,
			auth_burst: value("AIDASH_AUTH_RATE_BURST", defaults.auth_burst as u64, 100000)? as u32,
			auth_discovery_burst: value(
				"AIDASH_AUTH_DISCOVERY_RATE_BURST",
				defaults.auth_discovery_burst as u64,
				100000,
			)? as u32,
			actor_burst: value("AIDASH_API_RATE_BURST", defaults.actor_burst as u64, 100000)?
				as u32,
			peer_burst: value("AIDASH_PEER_RATE_BURST", defaults.peer_burst as u64, 100000)? as u32,
		})
	}
}

#[derive(Clone)]
pub(crate) struct SseSlots(pub Arc<tokio::sync::Semaphore>);
struct SseLeaseState {
	permit: Option<tokio::sync::OwnedSemaphorePermit>,
	counted: bool,
}
#[derive(Clone)]
pub(crate) struct SseLeaseHandle(Arc<std::sync::Mutex<SseLeaseState>>);
impl SseLeaseHandle {
	fn activate(&self) {
		let mut state = self.0.lock().expect("SSE admission");
		if state.permit.is_some() && !state.counted {
			state.counted = true;
			metrics::gauge!("aidash_sse_connections").increment(1);
		}
	}
	pub(crate) fn release(&self) {
		let mut state = self.0.lock().expect("SSE admission");
		state.permit.take();
		if state.counted {
			state.counted = false;
			metrics::gauge!("aidash_sse_connections").decrement(1);
			metrics::counter!("aidash_sse_disconnects_total").increment(1);
		}
	}
}
struct SseLease(SseLeaseHandle);
impl Drop for SseLease {
	fn drop(&mut self) {
		self.0.release();
	}
}

/// Drop-safe gauge for worker cancellation and early returns.
pub(crate) struct ActiveExecution;
impl ActiveExecution {
	pub(crate) fn begin() -> Self {
		metrics::gauge!("aidash_worker_active_steps").increment(1);
		Self
	}
}
impl Drop for ActiveExecution {
	fn drop(&mut self) {
		metrics::gauge!("aidash_worker_active_steps").decrement(1);
	}
}

use async_trait::async_trait;
use http::{HeaderMap, HeaderName, HeaderValue, header};
use reinhardt::core::exception::Error as FrameworkError;
use reinhardt::http::{ExceptionHandler, Handler, Middleware};
use reinhardt::server::{AdmittedRequest, PreBodyAdmitted, RequestAdmission, RequestHead};
use reinhardt::{InjectionContext, Request, injectable};
use std::{
	collections::HashMap,
	net::IpAddr,
	sync::{Arc, Mutex},
	time::{Duration, Instant},
};
use tokio::sync::Semaphore;

// Protect API memory: 128 concurrent requests × 16 MiB largest override = the 2 GiB API memory limit.
pub const BODY_LIMIT: usize = 1024 * 1024;
const LARGE_BODY_BASIS: usize = 16 * 1024 * 1024;
/// AES-256-GCM tag overhead added by in-place encryption on large ACP PUT bodies.
const LARGE_BODY_AEAD_OVERHEAD: u64 = 16;
const LARGE_BODY_WAIT: Duration = Duration::from_secs(5);

fn request_body_limit(method: &http::Method, path: &str) -> usize {
	let draft = path
		.strip_prefix("/api/workbench/drafts/")
		.is_some_and(|id| !id.is_empty() && !id.contains('/'));
	if (method == http::Method::POST
		&& (path == "/api/agents/personal" || path == "/api/workbench/drafts"))
		|| (method == http::Method::PUT && draft)
	{
		12 * 1024 * 1024
	} else if method == http::Method::POST && path == "/api/app" {
		aidash_domain::collections::MAX_VALUE_BYTES
	} else if method == http::Method::PUT
		&& path.strip_prefix("/api/executions/").is_some_and(|path| {
			path.split_once("/external-agent-history/")
				.is_some_and(|(run, exchange)| {
					uuid::Uuid::parse_str(run).is_ok() && uuid::Uuid::parse_str(exchange).is_ok()
				})
		}) {
		crate::apps::execution::serializers::external_agent_history::MAX_REPORT_BYTES
	} else if method == http::Method::PATCH
		&& path
			.strip_prefix("/api/uploads/")
			.is_some_and(|id| uuid::Uuid::parse_str(id).is_ok())
	{
		// One tus part (ADR 0168); its basis is the same 2 GiB above.
		aidash_application::capabilities::multipart::PATCH_BYTES
	} else if path == "/federation/v0.1/scoped/execution/deliveries/chunks"
		|| path.contains("/scoped/files/")
	{
		6 * 1024 * 1024
	} else if let Some(rest) = path.strip_prefix("/internal/acp/v1/jobs/")
		&& let Some((id, suffix)) = rest.split_once('/')
		&& uuid::Uuid::parse_str(id).is_ok()
	{
		if method == http::Method::PUT && suffix == "profile" {
			128 * 1024 * 1024
		} else if method == http::Method::PUT && suffix == "session" {
			256 * 1024 * 1024
		} else if method == http::Method::PUT
			&& suffix
				.strip_prefix("outputs/")
				.is_some_and(|file_id| uuid::Uuid::parse_str(file_id).is_ok())
		{
			64 * 1024 * 1024
		} else if method == http::Method::PUT
			&& suffix.strip_prefix("outputs/").is_some_and(|rest| {
				rest.split_once("/chunks/")
					.is_some_and(|(file_id, offset)| {
						uuid::Uuid::parse_str(file_id).is_ok() && offset.parse::<u64>().is_ok()
					})
			}) {
			16 * 1024 * 1024
		} else if method == http::Method::POST && suffix == "history" {
			crate::apps::execution::serializers::external_agent_history::MAX_REPORT_BYTES
		} else if method == http::Method::POST && suffix == "complete" {
			crate::apps::execution::services::acp_control::MAX_COMPLETE_BYTES
		} else {
			BODY_LIMIT
		}
	} else {
		BODY_LIMIT
	}
}

/// The response deadline for `path`. A Federation Home command runs a use case
/// that may itself make bounded authority calls, so the receiver must allow the
/// sender's command budget rather than the deployment's general deadline. Other
/// routes keep their configured deadline; see [`waiting`] for the operations
/// that may outlast it.
fn response_timeout(path: &str, default: Duration) -> Duration {
	path.strip_prefix("/federation/v0.1")
		.and_then(aidash_application::federation::authority::inbound_request_timeout)
		.map_or(default, |budget| budget.max(default))
}
const MAX_RATE_BUCKETS: usize = 16_384;
const PRUNE_INTERVAL: usize = 1024;
const FULL_PRUNE_INTERVAL: Duration = Duration::from_secs(1);
#[derive(Clone, Debug)]
pub(crate) struct AuthenticatedPeer(pub String);
#[derive(Clone)]
pub struct Protection {
	settings: Settings,
	permits: Arc<Semaphore>,
	waiting: waiting::Places,
	sse: SseSlots,
	buckets: Arc<Mutex<RateBuckets>>,
	memory: Arc<aidash_application::worker_budget::WorkingMemoryBudget>,
	http_memory: Arc<aidash_application::worker_budget::WorkingMemoryBudget>,
	acp_token_key: Option<Arc<zeroize::Zeroizing<[u8; 32]>>>,
	memory_wait: Duration,
}
struct RateBucket {
	tokens: f64,
	updated: Instant,
	expires_after: Duration,
}
#[derive(Default)]
struct RateBuckets {
	entries: HashMap<String, RateBucket>,
	admissions: usize,
	pruned_at: Option<Instant>,
}
impl Protection {
	pub fn new(settings: Settings) -> Self {
		let memory = aidash_application::worker_budget::WorkingMemoryBudget::new(
			aidash_application::worker_budget::DEFAULT_WORKING_MEMORY_BYTES,
		);
		Self::with_memory_budget(settings, memory)
	}
	pub fn with_memory_budget(
		settings: Settings,
		memory: Arc<aidash_application::worker_budget::WorkingMemoryBudget>,
	) -> Self {
		let http_memory = aidash_application::worker_budget::WorkingMemoryBudget::new_sub_budget(
			(memory.ceiling_bytes() / 2).max(1),
		);
		Self::with_memory_budgets(settings, memory, http_memory, None)
	}
	pub fn with_memory_budgets(
		settings: Settings,
		memory: Arc<aidash_application::worker_budget::WorkingMemoryBudget>,
		http_memory: Arc<aidash_application::worker_budget::WorkingMemoryBudget>,
		acp_token_key: Option<[u8; 32]>,
	) -> Self {
		Self {
			permits: Arc::new(Semaphore::new(settings.concurrency)),
			waiting: waiting::Places::new(settings.concurrency),
			sse: SseSlots(Arc::new(Semaphore::new(settings.sse_connections))),
			settings,
			buckets: Arc::new(Mutex::new(RateBuckets::default())),
			memory,
			http_memory,
			acp_token_key: acp_token_key.map(|key| Arc::new(zeroize::Zeroizing::new(key))),
			memory_wait: LARGE_BODY_WAIT,
		}
	}
	#[cfg(test)]
	pub(crate) fn with_acp_token_key(mut self, seed_key: [u8; 32]) -> Self {
		self.acp_token_key = Some(Arc::new(zeroize::Zeroizing::new(seed_key)));
		self
	}
	#[cfg(test)]
	pub(crate) fn http_memory(
		&self,
	) -> &Arc<aidash_application::worker_budget::WorkingMemoryBudget> {
		&self.http_memory
	}
	#[cfg(test)]
	pub(crate) fn with_memory_wait(mut self, wait: Duration) -> Self {
		self.memory_wait = wait;
		self
	}
	fn admit(&self, key: String, burst: u32, period: Duration) -> bool {
		let now = Instant::now();
		let mut buckets = self.buckets.lock().expect("HTTP admission");
		buckets.admissions = buckets.admissions.wrapping_add(1);
		let full = !buckets.entries.contains_key(&key) && buckets.entries.len() >= MAX_RATE_BUCKETS;
		// Prune periodically, and before refusing a new key for lack of room,
		// so expired buckets never lock new callers out. A flood of new keys
		// against a full map scans it at most once per `FULL_PRUNE_INTERVAL`.
		let due_while_full = full
			&& buckets
				.pruned_at
				.is_none_or(|at| now.duration_since(at) >= FULL_PRUNE_INTERVAL);
		if due_while_full || buckets.admissions.is_multiple_of(PRUNE_INTERVAL) {
			buckets
				.entries
				.retain(|_, bucket| now.duration_since(bucket.updated) < bucket.expires_after);
			buckets.pruned_at = Some(now);
		}
		if !buckets.entries.contains_key(&key) && buckets.entries.len() >= MAX_RATE_BUCKETS {
			return false;
		}
		let entry = buckets.entries.entry(key).or_insert(RateBucket {
			tokens: f64::from(burst),
			updated: now,
			expires_after: period.saturating_mul(burst),
		});
		entry.tokens = (entry.tokens
			+ now.duration_since(entry.updated).as_secs_f64() / period.as_secs_f64())
		.min(f64::from(burst));
		entry.updated = now;
		entry.expires_after = period.saturating_mul(burst);
		if entry.tokens < 1.0 {
			return false;
		}
		entry.tokens -= 1.0;
		true
	}
	pub(crate) fn authenticated(
		&self,
		request: &Request,
		actor: Option<&crate::authorization::identity::Actor>,
	) -> bool {
		if let Some(peer) = request.extensions.get::<AuthenticatedPeer>() {
			return self.admit(
				format!("peer:{}", peer.0),
				self.settings.peer_burst,
				self.settings.peer_period,
			);
		}
		let key = match actor {
			Some(crate::authorization::identity::Actor::DeploymentAdministrator) => {
				"deployment_administrator".into()
			}
			Some(crate::authorization::identity::Actor::Subject(subject)) => {
				format!("subject:{}:{}", subject.tenant, subject.subject)
			}
			None => return true,
		};
		self.admit(key, self.settings.actor_burst, self.settings.actor_period)
	}
	fn auth_ip(&self, request: &Request) -> Option<IpAddr> {
		let peer = request.remote_addr?.ip();
		if self
			.settings
			.auth_trusted_proxy_ips
			.iter()
			.any(|network| network.contains(peer))
		{
			let mut values = request.headers.get_all("x-real-ip").iter();
			let ip = values
				.next()
				.and_then(|v| v.to_str().ok())
				.and_then(|v| v.parse().ok());
			if values.next().is_none() && ip.is_some() {
				return ip;
			}
		}
		Some(peer)
	}
}
#[async_trait]
impl RequestAdmission for Protection {
	async fn admit(&self, head: RequestHead<'_>) -> std::result::Result<AdmittedRequest, Response> {
		let path = head.uri.path();
		let limit = request_body_limit(head.method, path);
		let Ok(permit) = self.permits.clone().try_acquire_owned() else {
			// Overload is answered before `Gateway` runs, so finalize it here
			// with the same request ID, private headers and HTTP metrics.
			return Err(reject_request(
				&head,
				rejection(StatusCode::SERVICE_UNAVAILABLE, "server overloaded"),
			));
		};
		// Reserve from the HTTP half-ceiling budget and the shared
		// `WorkingMemoryBudget` (in that fixed order) before buffering any
		// route whose limit exceeds the 16 MiB basis. Reinhardt's
		// `collect_request_body` calls `http_body_util::Limited::collect().to_bytes()`,
		// which holds received chunks while allocating one contiguous output
		// buffer, so peak RAM during collection is up to 2x the body (plus the
		// 16-byte GCM tag for in-place encryption). Cap at the HTTP half ceiling
		// so a single max-size request runs alone while Steps keep the other half.
		let memory_permit = if limit > LARGE_BODY_BASIS {
			let acp_operation =
				crate::apps::execution::services::acp_control::path_operation_id(path);
			let tenant = if let Some(expected_operation) = acp_operation {
				// Authenticate before reserving any memory on ACP routes because
				// untrusted agent code runs inside ACP Pods with port 8080 access.
				let Some(seed_key) = self.acp_token_key.as_deref() else {
					drop(permit);
					return Err(reject_request(
						&head,
						crate::Error::Unavailable(
							"ACP control token verification is unavailable".into(),
						)
						.http_response(),
					));
				};
				let verified = (|| -> crate::Result<String> {
					let token = crate::apps::identity::services::http_auth::bearer(head.headers)
						.ok_or(crate::Error::Unauthorized)?;
					if !crate::apps::execution::services::acp_control::recognizes(token) {
						return Err(crate::Error::Unauthorized);
					}
					let claims = crate::apps::execution::services::acp_control::verify_token(
						seed_key,
						token,
						expected_operation,
						chrono::Utc::now().timestamp(),
					)?;
					Ok(claims.tenant)
				})();
				match verified {
					Ok(tenant) => tenant,
					Err(error) => {
						drop(permit);
						return Err(reject_request(&head, error.http_response()));
					}
				}
			} else {
				"http_large_body".to_owned()
			};
			let content_length = head
				.headers
				.get(header::CONTENT_LENGTH)
				.and_then(|v| v.to_str().ok())
				.and_then(|v| v.trim().parse::<u64>().ok());
			if content_length.is_some_and(|len| len > limit as u64) {
				// Let the server return 413 without consuming memory budget.
				None
			} else {
				let expected = content_length.unwrap_or(limit as u64);
				let cost = expected
					.saturating_mul(2)
					.saturating_add(LARGE_BODY_AEAD_OVERHEAD)
					.min(self.http_memory.ceiling_bytes());
				match crate::database::admission::acquire_http_memory(
					&self.http_memory,
					&self.memory,
					&tenant,
					cost,
					self.memory_wait,
					"acp_large_body",
				)
				.await
				{
					Ok(mem) => Some(mem),
					Err(_) => {
						drop(permit);
						return Err(reject_request(
							&head,
							rejection(StatusCode::SERVICE_UNAVAILABLE, "server memory budget busy"),
						));
					}
				}
			}
		} else {
			None
		};
		Ok(AdmittedRequest::new(
			limit as u64,
			self.settings.timeout,
			(permit, memory_permit),
		))
	}
}
fn reject_request(head: &RequestHead<'_>, response: Response) -> Response {
	let id = request_id(head.headers);
	let observation = observability::Observation::start(head.method, head.uri);
	observation.finish(
		private_response(response, &id, private_route(head.uri.path())),
		&id,
	)
}
#[injectable(scope = "singleton")]
pub async fn provide_protection() -> DiResult<Protection> {
	let settings =
		Settings::from_env().map_err(|e| reinhardt::di::DiError::ProviderError(e.to_string()))?;
	let memory = aidash_application::worker_budget::WorkingMemoryBudget::from_env()
		.map_err(|e| reinhardt::di::DiError::ProviderError(e.to_string()))?;
	Ok(Protection::with_memory_budget(settings, memory))
}
fn rejection(status: StatusCode, text: &str) -> Response {
	Response::new(status)
		.with_body(text.as_bytes().to_vec())
		.with_header("Retry-After", "1")
}
#[derive(Clone, Copy)]
pub struct Gateway;

/// Apply the application's safe error contract to native extractor failures.
pub struct ApiErrors;

#[async_trait]
impl ExceptionHandler for ApiErrors {
	async fn handle_exception(&self, request: &Request, error: FrameworkError) -> Response {
		let rejection = if matches!(&error, FrameworkError::ParamValidation(context)
			if context.param_type == reinhardt::core::exception::ParamType::Json)
		{
			request.extensions.get::<json::Rejection>()
		} else {
			None
		};
		if let Some(rejection) = rejection {
			return rejection.response();
		}
		crate::Error::from(error).http_response()
	}
}

#[async_trait]
impl Middleware for Gateway {
	/// Every request runs in an `http.request` span that continues the caller's
	/// `traceparent` and carries the `x-request-id` sent back to it (#1428).
	async fn process(&self, request: Request, next: Arc<dyn Handler>) -> ViewResult<Response> {
		use tracing::Instrument as _;
		use tracing_opentelemetry::OpenTelemetrySpanExt as _;
		let span = tracing::info_span!(
			"http.request",
			// The raw path can name Tenant objects; the route template is logged
			// with the response instead.
			http.method = %request.method,
			request_id = tracing::field::Empty,
			http.status = tracing::field::Empty,
		);
		if let Some(parent) = crate::telemetry::remote_parent(&request.headers) {
			let _ = span.set_parent(parent);
		}
		let response =
			crate::database::contention::operation("http", self.process_in_span(request, next))
				.instrument(span.clone())
				.await;
		if let Ok(response) = &response {
			span.record("http.status", response.status.as_u16());
		}
		response
	}
}

impl Gateway {
	async fn process_in_span(
		&self,
		mut request: Request,
		next: Arc<dyn Handler>,
	) -> ViewResult<Response> {
		let observation = observability::Observation::start(&request.method, &request.uri);
		let context = request
			.get_di_context::<Arc<InjectionContext>>()
			.ok_or_else(|| {
				reinhardt::core::exception::Error::Internal(
					"HTTP dependency context is unavailable".into(),
				)
			})?;
		let protection = reinhardt::Depends::<Protection>::resolve_from_registry(&context, true)
			.await
			.map_err(|e| reinhardt::core::exception::Error::Internal(e.to_string()))?;
		let id = request_id(&request.headers);
		tracing::Span::current().record("request_id", id.as_str());
		request.headers.insert(
			HeaderName::from_static("x-request-id"),
			HeaderValue::from_str(&id).expect("UUID header"),
		);
		mark_sensitive_headers(
			&mut request.headers,
			&["authorization", "cookie", "x-aidash-csrf"],
		);
		let path = request.uri.path().to_owned();
		let private = private_route(&path);
		let sse = path == "/api/events/stream"
			|| (path.starts_with("/api/executions/") && path.ends_with("/inference/stream"));
		let limit = request_body_limit(&request.method, &path);
		let response = if request.body().len() > limit {
			Response::new(StatusCode::PAYLOAD_TOO_LARGE)
				.with_body(b"request body too large".to_vec())
		} else if (path.starts_with("/auth/") || path.starts_with("/oauth/"))
			&& protection.auth_ip(&request).is_some_and(|ip| {
				// Sign-in discovery, which resolves an email address to a sign-in,
				// has its own budget, so probing cannot exhaust ordinary sign-in.
				// OIDC deployments have no discovery, so every `/auth/*` request
				// there shares one budget.
				let discovers = context
					.get_singleton::<crate::federation::Federation>()
					.is_some_and(|f| f.config.sign_in.is_some());
				// MCP client sign-in (`/oauth/*`) gets the `/auth/*` budget under its
				// own key, checked here before `/oauth/authorize` fetches client
				// metadata or holds a pending request.
				let (key, burst, period) = if path.starts_with("/oauth/") {
					(
						format!("oauth:{ip}"),
						protection.settings.auth_burst,
						protection.settings.auth_period,
					)
				} else if discovers
					&& request.method == http::Method::POST
					&& request.uri.path() == "/auth/login"
				{
					(
						format!("auth-discovery:{ip}"),
						protection.settings.auth_discovery_burst,
						protection.settings.auth_discovery_period,
					)
				} else {
					(
						format!("auth:{ip}"),
						protection.settings.auth_burst,
						protection.settings.auth_period,
					)
				};
				!protection.admit(key, burst, period)
			}) {
			rejection(StatusCode::TOO_MANY_REQUESTS, "rate limit exceeded")
		} else {
			let permit = if request.extensions.get::<PreBodyAdmitted>().is_some() {
				Ok(None)
			} else {
				protection.permits.clone().try_acquire_owned().map(Some)
			};
			match permit {
				Err(_) => rejection(StatusCode::SERVICE_UNAVAILABLE, "server overloaded"),
				Ok(permit) => {
					let lease = if sse {
						match protection.sse.0.clone().try_acquire_owned() {
							Ok(permit) => {
								Some(SseLeaseHandle(Arc::new(Mutex::new(SseLeaseState {
									permit: Some(permit),
									counted: false,
								}))))
							}
							Err(_) => {
								return Ok(observation.finish(
									private_response(
										rejection(
											StatusCode::SERVICE_UNAVAILABLE,
											"SSE connection limit reached",
										),
										&id,
										private,
									),
									&id,
								));
							}
						}
					} else {
						None
					};
					if let Some(lease) = &lease {
						request.extensions.insert(lease.clone());
					}
					let mut response = match protection
						.waiting
						.answer(
							response_timeout(&path, protection.settings.timeout),
							next.handle(request),
						)
						.await
					{
						Some(Ok(response)) => response,
						Some(Err(error)) => crate::Error::from(error).http_response(),
						None => Response::new(StatusCode::GATEWAY_TIMEOUT)
							.with_body(b"request timed out".to_vec()),
					};
					drop(permit);
					if let Some(handle) = lease {
						if response.status.is_success() {
							handle.activate();
						}
						let lease = SseLease(handle);
						if let Some(mut body) = response.take_stream_body() {
							use futures_util::StreamExt;
							let stream = async_stream::stream! {let _lease=lease;while let Some(chunk)=body.next().await {yield chunk;}};
							response.with_stream(stream)
						} else {
							response
						}
					} else {
						response
					}
				}
			}
		};
		Ok(observation.finish(private_response(response, &id, private), &id))
	}
}
/// The caller's UUID `x-request-id`, or a fresh one when missing or invalid.
/// Reinhardt's `RequestIdMiddleware` echoes any client value, so this stays
/// until it validates ids (kent8192/reinhardt-web#6941).
fn request_id(headers: &HeaderMap) -> String {
	headers
		.get("x-request-id")
		.and_then(|v| v.to_str().ok())
		.filter(|v| v.len() == 36)
		.and_then(|v| uuid::Uuid::parse_str(v).ok())
		.unwrap_or_else(uuid::Uuid::new_v4)
		.to_string()
}
/// API, federation and auth responses must not be cached or leak a referrer.
fn private_route(path: &str) -> bool {
	(path.starts_with("/api") && path != "/api/openapi.json")
		|| path.starts_with("/federation")
		|| path.starts_with("/auth/")
}
fn private_response(mut response: Response, id: &str, private: bool) -> Response {
	response.headers.insert(
		HeaderName::from_static("x-request-id"),
		HeaderValue::from_str(id).expect("UUID header"),
	);
	response.headers.insert(
		header::X_CONTENT_TYPE_OPTIONS,
		HeaderValue::from_static("nosniff"),
	);
	response.headers.append(
		HeaderName::from_static("content-security-policy"),
		HeaderValue::from_static("frame-ancestors 'none'"),
	);
	response.headers.insert(
		HeaderName::from_static("x-frame-options"),
		HeaderValue::from_static("DENY"),
	);
	if private {
		response
			.headers
			.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
		response.headers.insert(
			header::REFERRER_POLICY,
			HeaderValue::from_static("no-referrer"),
		);
	}
	mark_sensitive_headers(&mut response.headers, &["set-cookie"]);
	response
}

fn mark_sensitive_headers(headers: &mut HeaderMap, names: &[&str]) {
	for (name, value) in headers.iter_mut() {
		if names.contains(&name.as_str()) {
			value.set_sensitive(true);
		}
	}
}

#[cfg(test)]
#[path = "http/tests.rs"]
mod tests;

use reinhardt::di::DiResult;
