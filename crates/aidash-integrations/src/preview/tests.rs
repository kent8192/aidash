use super::*;

#[test]
fn the_session_cookie_is_host_only_and_framed_cross_site() {
	let cookie = session_cookie("secret", 3600);
	assert_eq!(
		cookie,
		"__Host-aidash-preview=secret; Path=/; Max-Age=3600; Secure; HttpOnly; SameSite=None; Partitioned"
	);
	assert!(cookie.contains("__Host-"));
	assert!(!cookie.contains("Domain"));
	assert!(cookie.contains("Path=/"));
	assert!(cookie.contains("Secure"));
	assert!(cookie.contains("HttpOnly"));
	assert!(cookie.contains("SameSite=None"));
	assert!(cookie.contains("Partitioned"));
}

#[test]
fn only_this_gateways_cookie_is_read() {
	assert_eq!(
		session_value("other=1; __Host-aidash-preview=abc; more=2"),
		Some("abc")
	);
	assert_eq!(session_value("__Host-aidash-preview="), None);
	assert_eq!(session_value("__Host-aidash-preview"), None);
	assert_eq!(session_value("other=1"), None);
}

use aidash_application::preview::{Authority, Exchange, Page};
use async_trait::async_trait;
use std::sync::Mutex;

struct Fake {
	page: Option<Page>,
	revoked: bool,
	served: Mutex<Vec<(String, u64)>>,
}

#[async_trait]
impl Authority for Fake {
	async fn exchange(&self, _: &str, _: &str) -> aidash_application::Result<Exchange> {
		Ok(Exchange {
			cookie: aidash_domain::preview::PreviewSecret::parse("s".repeat(43)).unwrap(),
			max_age: 3600,
		})
	}
	async fn view(&self, _: &str, _: &str, _: &str) -> aidash_application::Result<Page> {
		if self.revoked {
			return Err(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::AuthorityChanged,
			));
		}
		self.page
			.clone()
			.ok_or_else(|| aidash_application::Error::NotFound("file".into()))
	}
	async fn live(
		&self,
		_: &str,
		_: &str,
		_: bool,
	) -> aidash_application::Result<Option<aidash_application::preview::Proxy>> {
		Ok(None)
	}
	async fn app(
		&self,
		_: &str,
		_: &str,
		_: &str,
		_: &str,
	) -> aidash_application::Result<Option<aidash_application::preview::AppProxyTarget>> {
		Ok(None)
	}
	async fn app_events(
		&self,
		_: &str,
		_: &str,
	) -> aidash_application::Result<Option<aidash_application::preview::AppEventStream>> {
		Ok(None)
	}
	async fn served(
		&self,
		tenant: &str,
		_: uuid::Uuid,
		bytes: u64,
	) -> aidash_application::Result<()> {
		self.served.lock().unwrap().push((tenant.into(), bytes));
		Ok(())
	}
}

fn page(media_type: &str, disposition: Option<&str>) -> Page {
	Page {
		tenant: "acme".into(),
		session: uuid::Uuid::new_v4(),
		frame_ancestor: "https://dashboard.example".into(),
		media_type: media_type.into(),
		content_disposition: disposition.map(str::to_owned),
		bytes: b"<!doctype html>".to_vec(),
	}
}

async fn body(
	response: hyper::Response<Body>,
) -> (hyper::http::StatusCode, hyper::HeaderMap, Vec<u8>) {
	let status = response.status();
	let headers = response.headers().clone();
	let bytes = response
		.into_body()
		.collect()
		.await
		.unwrap()
		.to_bytes()
		.to_vec();
	(status, headers, bytes)
}

#[tokio::test]
async fn a_ticket_exchange_sets_the_host_only_cookie_and_redirects() {
	let fake = Fake {
		page: None,
		revoked: false,
		served: Mutex::new(Vec::new()),
	};
	let response = dispatch(
		&fake,
		Some("label.aidashusercontent.app"),
		&hyper::Method::GET,
		TICKET_PATH,
		"t=ticket",
		None,
	)
	.await;
	let (status, headers, _) = body(response).await;
	assert_eq!(status, hyper::StatusCode::SEE_OTHER);
	assert_eq!(headers[hyper::header::LOCATION], "/");
	let cookie = headers[hyper::header::SET_COOKIE].to_str().unwrap();
	assert!(cookie.starts_with("__Host-aidash-preview="));
	assert!(cookie.contains("SameSite=None"));
	assert!(cookie.contains("Secure"));
	assert!(cookie.contains("HttpOnly"));
	assert!(cookie.contains("Partitioned"));
	assert!(!cookie.contains("Domain"));
}

#[tokio::test]
async fn a_preview_response_carries_the_confinement_headers() {
	let fake = Fake {
		page: Some(page("text/html; charset=utf-8", None)),
		revoked: false,
		served: Mutex::new(Vec::new()),
	};
	let response = dispatch(
		&fake,
		Some("label.aidashusercontent.app"),
		&hyper::Method::GET,
		"/",
		"",
		Some("__Host-aidash-preview=session"),
	)
	.await;
	let (status, headers, bytes) = body(response).await;
	assert_eq!(status, hyper::StatusCode::OK);
	assert_eq!(
		headers[hyper::header::CONTENT_TYPE],
		"text/html; charset=utf-8"
	);
	assert_eq!(
		headers["content-security-policy"],
		"default-src 'self'; script-src 'self' 'unsafe-inline'; style-src 'self' 'unsafe-inline'; img-src 'self' data: blob:; font-src 'self'; connect-src 'self'; media-src 'self'; worker-src 'self' blob:; frame-ancestors https://dashboard.example; base-uri 'self'; form-action 'self'; object-src 'none'"
	);
	assert_eq!(headers["x-content-type-options"], "nosniff");
	assert_eq!(headers["referrer-policy"], "no-referrer");
	assert_eq!(headers[hyper::header::CACHE_CONTROL], "no-store");
	assert!(!headers.contains_key(hyper::header::CONTENT_DISPOSITION));
	assert_eq!(bytes, b"<!doctype html>");
	assert_eq!(*fake.served.lock().unwrap(), [("acme".into(), 15)]);
}

#[tokio::test]
async fn a_pdf_response_is_inline() {
	let fake = Fake {
		page: Some(page("application/pdf", Some("inline"))),
		revoked: false,
		served: Mutex::new(Vec::new()),
	};
	let response = dispatch(
		&fake,
		Some("label.aidashusercontent.app"),
		&hyper::Method::GET,
		"/",
		"",
		Some("__Host-aidash-preview=session"),
	)
	.await;
	let (_, headers, _) = body(response).await;
	assert_eq!(headers[hyper::header::CONTENT_TYPE], "application/pdf");
	assert_eq!(headers[hyper::header::CONTENT_DISPOSITION], "inline");
}

#[tokio::test]
async fn a_revoked_viewer_gets_forbidden_on_the_next_request() {
	let fake = Fake {
		page: Some(page("text/html", None)),
		revoked: true,
		served: Mutex::new(Vec::new()),
	};
	let response = dispatch(
		&fake,
		Some("label.aidashusercontent.app"),
		&hyper::Method::GET,
		"/",
		"",
		Some("__Host-aidash-preview=session"),
	)
	.await;
	let (status, headers, _) = body(response).await;
	assert_eq!(status, hyper::StatusCode::FORBIDDEN);
	assert_eq!(headers["x-content-type-options"], "nosniff");
}

#[tokio::test]
async fn a_request_without_the_session_cookie_is_forbidden() {
	let fake = Fake {
		page: Some(page("text/html", None)),
		revoked: false,
		served: Mutex::new(Vec::new()),
	};
	let response = dispatch(
		&fake,
		Some("label.aidashusercontent.app"),
		&hyper::Method::GET,
		"/",
		"",
		None,
	)
	.await;
	let (status, _, _) = body(response).await;
	assert_eq!(status, hyper::StatusCode::FORBIDDEN);
}

#[test]
fn a_forwarded_request_never_carries_the_viewer_s_cookies() {
	for name in [
		"cookie",
		"authorization",
		"host",
		"x-forwarded-for",
		"sec-fetch-site",
	] {
		assert!(!forwarded_request_header(name), "{name}");
	}
	for name in [
		"accept",
		"content-type",
		"range",
		"if-none-match",
		"hx-request",
		"hx-boosted",
		"hx-current-url",
		"hx-history-restore-request",
		"hx-prompt",
		"hx-target",
		"hx-trigger",
		"hx-trigger-name",
		"last-event-id",
	] {
		assert!(forwarded_request_header(name), "{name}");
	}
	for name in [
		"x-aidash-viewer-token",
		"x-aidash-placement-id",
		"x-aidash-app-id",
		"x-aidash-app-version",
		"x-aidash-node",
	] {
		assert!(!forwarded_request_header(name), "{name}");
	}
}

#[test]
fn a_pod_response_may_not_replace_the_confinement_headers() {
	for name in [
		"content-security-policy",
		"content-length",
		"connection",
		"transfer-encoding",
		"cross-origin-resource-policy",
		"cross-origin-opener-policy",
		"origin-agent-cluster",
		"x-aidash-viewer-token",
	] {
		assert!(!forwarded_response_header(name), "{name}");
	}
	assert!(forwarded_response_header("content-type"));
	assert!(forwarded_response_header("set-cookie"));
}

struct LiveAuthority {
	proxy: aidash_application::preview::Proxy,
	calls: Mutex<Vec<tokio::time::Instant>>,
	// Enforce the default 15-minute idle limit so 17 minutes of echo traffic
	// proves the socket remains authorized only when refreshes reach us.
	last_activity: Mutex<tokio::time::Instant>,
	probes: std::sync::atomic::AtomicUsize,
	revoked: std::sync::atomic::AtomicBool,
}
#[async_trait]
impl Authority for LiveAuthority {
	async fn exchange(&self, _: &str, _: &str) -> aidash_application::Result<Exchange> {
		Err(aidash_application::Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::PolicyDenied,
		))
	}
	async fn view(&self, _: &str, _: &str, _: &str) -> aidash_application::Result<Page> {
		Err(aidash_application::Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::PolicyDenied,
		))
	}
	async fn live(
		&self,
		host: &str,
		cookie: &str,
		activity: bool,
	) -> aidash_application::Result<Option<Proxy>> {
		assert_eq!(host, "live.localhost");
		assert_eq!(cookie, "viewer");
		let now = tokio::time::Instant::now();
		let mut last = self.last_activity.lock().unwrap();
		if now.duration_since(*last) >= Duration::from_secs(15 * 60) {
			return Err(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::AuthorityChanged,
			));
		}
		if activity {
			*last = now;
		}
		drop(last);
		self.probes
			.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
		if activity {
			self.calls.lock().unwrap().push(now);
		}
		if self.revoked.load(std::sync::atomic::Ordering::Relaxed) {
			Err(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::AuthorityChanged,
			))
		} else {
			Ok(Some(self.proxy.clone()))
		}
	}
	async fn served(&self, _: &str, _: uuid::Uuid, _: u64) -> aidash_application::Result<()> {
		Ok(())
	}
}

async fn read_head(stream: &mut TcpStream) -> String {
	let mut bytes = Vec::new();
	while !bytes.ends_with(b"\r\n\r\n") {
		bytes.push(stream.read_u8().await.unwrap());
	}
	String::from_utf8(bytes).unwrap()
}

#[tokio::test]
async fn websocket_traffic_refreshes_activity_but_an_idle_connection_does_not() {
	let mut tasks = tokio::task::JoinSet::new();
	let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
	let address = upstream.local_addr().unwrap();
	tasks.spawn(async move {
		let (mut stream, _) = upstream.accept().await.unwrap();
		assert!(read_head(&mut stream).await.starts_with("GET /socket HTTP/1.1"));
		stream.write_all(b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Accept: fixture\r\n\r\n").await.unwrap();
		let (mut read, mut write) = stream.into_split();
		let _ = tokio::io::copy(&mut read, &mut write).await;
	});
	let authority = Arc::new(LiveAuthority {
		proxy: Proxy {
			preview_id: uuid::Uuid::new_v4(),
			tenant: "acme".into(),
			session: uuid::Uuid::new_v4(),
			frame_ancestor: "https://dashboard.example".into(),
			upstream: address.to_string(),
			screen_token: None,
		},
		calls: Mutex::new(Vec::new()),
		last_activity: Mutex::new(tokio::time::Instant::now()),
		probes: std::sync::atomic::AtomicUsize::new(0),
		revoked: std::sync::atomic::AtomicBool::new(false),
	});
	let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
	let address = listener.local_addr().unwrap();
	let (_stop, stopping) = watch::channel(false);
	let gateway = authority.clone();
	tasks.spawn(async move {
		serve(listener, gateway, stopping).await.unwrap();
	});
	let mut client = TcpStream::connect(address).await.unwrap();
	client.write_all(b"GET /socket HTTP/1.1\r\nHost: live.localhost\r\nCookie: __Host-aidash-preview=viewer\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Key: fixture\r\nSec-WebSocket-Version: 13\r\n\r\n").await.unwrap();
	let head = tokio::time::timeout(Duration::from_secs(5), read_head(&mut client))
		.await
		.unwrap();
	assert!(head.starts_with("HTTP/1.1 101"), "{head}");
	assert!(
		head.to_ascii_lowercase()
			.contains("content-security-policy:")
	);
	// Real bytes traverse both directions; virtual minutes then exercise the
	// activity refresh without making the test wait for the 15-minute limit.
	for minute in 0..17 {
		client.write_all(b"\x81\x01x").await.unwrap();
		let mut echoed = [0; 3];
		tokio::time::timeout(Duration::from_secs(5), client.read_exact(&mut echoed))
			.await
			.unwrap()
			.unwrap();
		assert_eq!(&echoed, b"\x81\x01x");
		tokio::time::pause();
		tokio::time::advance(Duration::from_secs(61)).await;
		for _ in 0..10 {
			tokio::task::yield_now().await;
		}
		assert_eq!(
			authority.probes.load(std::sync::atomic::Ordering::Relaxed),
			minute + 2
		);
		assert_eq!(authority.calls.lock().unwrap().len(), minute + 2);
		tokio::time::resume();
	}
	tokio::time::pause();
	let calls = authority.calls.lock().unwrap().len();
	tokio::time::advance(Duration::from_secs(61)).await;
	for _ in 0..10 {
		tokio::task::yield_now().await;
	}
	assert_eq!(
		authority.calls.lock().unwrap().len(),
		calls,
		"a silent open socket does not extend the idle deadline"
	);
	assert_eq!(
		authority.probes.load(std::sync::atomic::Ordering::Relaxed),
		calls + 1,
		"a silent socket still rechecks authority"
	);
	tokio::time::resume();
}

/// Starts a gateway with the given slots over the `Fake` file view authority.
async fn gateway_with(slots: Slots) -> (std::net::SocketAddr, watch::Sender<bool>) {
	let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
	let address = listener.local_addr().unwrap();
	let (stop, stopping) = watch::channel(false);
	let authority = Arc::new(Fake {
		page: Some(page("text/html", None)),
		revoked: false,
		served: Mutex::new(Vec::new()),
	});
	tokio::spawn(serve_with_slots(
		listener,
		authority,
		Arc::new(slots),
		stopping,
	));
	(address, stop)
}

/// Sends one GET and reads its head and body.
async fn get(stream: &mut TcpStream, host: &str) -> (String, String) {
	stream
		.write_all(
			format!(
				"GET / HTTP/1.1\r\nHost: {host}\r\nCookie: __Host-aidash-preview=viewer\r\n\r\n"
			)
			.as_bytes(),
		)
		.await
		.unwrap();
	let head = tokio::time::timeout(Duration::from_secs(5), read_head(stream))
		.await
		.unwrap()
		.to_ascii_lowercase();
	let length = head
		.lines()
		.find_map(|line| line.strip_prefix("content-length:"))
		.map_or(0, |value| value.trim().parse::<usize>().unwrap());
	let mut body = vec![0; length];
	stream.read_exact(&mut body).await.unwrap();
	(head, String::from_utf8(body).unwrap())
}

#[tokio::test]
async fn silent_connections_fill_only_the_unidentified_slots() {
	let (address, _stop) = gateway_with(Slots::with_sizes(2, 8, 4)).await;
	let mut viewer = TcpStream::connect(address).await.unwrap();
	let (head, _) = get(&mut viewer, "a.preview.test").await;
	assert!(head.starts_with("http/1.1 200"), "{head}");
	// Two connections that never send a head take every unidentified slot.
	let _silent = [
		TcpStream::connect(address).await.unwrap(),
		TcpStream::connect(address).await.unwrap(),
	];
	let mut late = TcpStream::connect(address).await.unwrap();
	let (head, body) = get(&mut late, "b.preview.test").await;
	assert!(head.starts_with("http/1.1 503"), "{head}");
	assert!(head.contains("retry-after: 5"), "{head}");
	assert!(head.contains("connection: close"), "{head}");
	assert_eq!(body, "preview_gateway_busy");
	// The viewer admitted before the flood is still served.
	let (head, _) = get(&mut viewer, "a.preview.test").await;
	assert!(head.starts_with("http/1.1 200"), "{head}");
}

#[tokio::test]
async fn a_full_preview_refuses_its_next_viewer_and_closes() {
	let (address, _stop) = gateway_with(Slots::with_sizes(8, 8, 1)).await;
	let mut first = TcpStream::connect(address).await.unwrap();
	let (head, _) = get(&mut first, "a.preview.test").await;
	assert!(head.starts_with("http/1.1 200"), "{head}");
	let mut second = TcpStream::connect(address).await.unwrap();
	let (head, body) = get(&mut second, "a.preview.test").await;
	assert!(head.starts_with("http/1.1 503"), "{head}");
	assert_eq!(body, "preview_connection_limit");
	let mut rest = Vec::new();
	tokio::time::timeout(Duration::from_secs(5), second.read_to_end(&mut rest))
		.await
		.unwrap()
		.unwrap();
	assert!(rest.is_empty());
	// Another preview still has room.
	let mut other = TcpStream::connect(address).await.unwrap();
	let (head, _) = get(&mut other, "b.preview.test").await;
	assert!(head.starts_with("http/1.1 200"), "{head}");
}

#[tokio::test]
async fn a_connection_naming_another_preview_is_misdirected() {
	let (address, _stop) = gateway_with(Slots::with_sizes(8, 8, 4)).await;
	let mut viewer = TcpStream::connect(address).await.unwrap();
	let (head, _) = get(&mut viewer, "a.preview.test").await;
	assert!(head.starts_with("http/1.1 200"), "{head}");
	let (head, body) = get(&mut viewer, "b.preview.test").await;
	assert!(head.starts_with("http/1.1 421"), "{head}");
	assert_eq!(body, "preview_misdirected");
}

struct AppAuthority {
	target: Option<aidash_application::preview::AppProxyTarget>,
	events: Option<aidash_application::preview::AppEventStream>,
	revoked: bool,
	/// The look at which a starting app is ready.
	ready_after: Option<usize>,
	live_calls: std::sync::atomic::AtomicUsize,
	app_calls: std::sync::atomic::AtomicUsize,
	event_calls: std::sync::atomic::AtomicUsize,
	served: Mutex<Vec<(String, u64)>>,
}

impl AppAuthority {
	fn new(
		target: Option<aidash_application::preview::AppProxyTarget>,
		events: Option<aidash_application::preview::AppEventStream>,
	) -> Self {
		Self {
			target,
			events,
			revoked: false,
			ready_after: None,
			live_calls: std::sync::atomic::AtomicUsize::new(0),
			app_calls: std::sync::atomic::AtomicUsize::new(0),
			event_calls: std::sync::atomic::AtomicUsize::new(0),
			served: Mutex::new(Vec::new()),
		}
	}
}

#[async_trait]
impl Authority for AppAuthority {
	async fn exchange(&self, _: &str, _: &str) -> aidash_application::Result<Exchange> {
		Err(aidash_application::Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::PolicyDenied,
		))
	}
	async fn view(&self, _: &str, _: &str, _: &str) -> aidash_application::Result<Page> {
		Err(aidash_application::Error::NotFound("file".into()))
	}
	async fn live(&self, _: &str, _: &str, _: bool) -> aidash_application::Result<Option<Proxy>> {
		self.live_calls.fetch_add(1, Ordering::Relaxed);
		Ok(None)
	}
	async fn app(
		&self,
		_: &str,
		_: &str,
		_: &str,
		_: &str,
	) -> aidash_application::Result<Option<aidash_application::preview::AppProxyTarget>> {
		let looks = 1 + self.app_calls.fetch_add(1, Ordering::Relaxed);
		if self.revoked {
			return Err(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::PolicyDenied,
			));
		}
		if self.ready_after.is_some_and(|ready| looks >= ready) {
			return Ok(Some(sample_app_target(AppUpstream::Pod {
				address: "127.0.0.1:1".into(),
				viewer_token: "viewer".into(),
			})));
		}
		Ok(self.target.clone())
	}
	async fn app_events(
		&self,
		_: &str,
		_: &str,
	) -> aidash_application::Result<Option<aidash_application::preview::AppEventStream>> {
		self.event_calls.fetch_add(1, Ordering::Relaxed);
		if self.revoked {
			return Err(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::PolicyDenied,
			));
		}
		Ok(self.events.clone())
	}
	async fn app_changes(
		&self,
		_: &str,
		_: &str,
		_: &aidash_application::preview::AppEventStream,
	) -> aidash_application::Result<Box<dyn aidash_application::preview::AppChangeFeed>> {
		Ok(Box::new(Changes(Default::default())))
	}
	async fn served(
		&self,
		tenant: &str,
		_: uuid::Uuid,
		bytes: u64,
	) -> aidash_application::Result<()> {
		self.served.lock().unwrap().push((tenant.into(), bytes));
		Ok(())
	}
}

/// The looks a feed answers in turn; afterwards nothing changes, unless the
/// last answer is `None`, when the viewer lost authority.
struct Changes(std::collections::VecDeque<Option<Vec<aidash_application::preview::AppNotice>>>);

#[async_trait]
impl aidash_application::preview::AppChangeFeed for Changes {
	async fn next(
		&mut self,
	) -> aidash_application::Result<Vec<aidash_application::preview::AppNotice>> {
		match self.0.pop_front() {
			None => Ok(Vec::new()),
			Some(Some(notices)) => Ok(notices),
			Some(None) => Err(aidash_application::Error::NotFound("gone".into())),
		}
	}
}

fn sample_app_events(frame_ancestor: &str) -> aidash_application::preview::AppEventStream {
	aidash_application::preview::AppEventStream {
		preview_id: uuid::Uuid::from_u128(1),
		placement_id: uuid::Uuid::from_u128(2),
		app_version_id: uuid::Uuid::from_u128(3),
		tenant: "acme".into(),
		session: uuid::Uuid::from_u128(4),
		frame_ancestor: frame_ancestor.into(),
		cdn_allowlist: vec!["cdn.jsdelivr.net".into()],
		subject: "alice".into(),
		records: true,
		declared_kinds: vec![aidash_domain::app_api::AidashDataKind::Tasks],
		allowed_nodes: vec![aidash_domain::nodes::NodeName::parse("brave-otter-k3m9q2xa").unwrap()],
	}
}

fn sample_app_target(
	upstream: aidash_application::preview::AppUpstream,
) -> aidash_application::preview::AppProxyTarget {
	aidash_application::preview::AppProxyTarget {
		preview_id: uuid::Uuid::from_u128(1),
		placement_id: uuid::Uuid::from_u128(2),
		app_version_id: uuid::Uuid::from_u128(3),
		app_id: "aidash.example".into(),
		version: "1.0.0".into(),
		tenant: "acme".into(),
		session: uuid::Uuid::from_u128(4),
		frame_ancestor: "https://dashboard.example".into(),
		cdn_allowlist: vec!["cdn.jsdelivr.net".into()],
		upstream,
		read_only: false,
	}
}

fn header_map(pairs: &[(&str, &str)]) -> hyper::HeaderMap {
	let mut map = hyper::HeaderMap::new();
	for (name, value) in pairs {
		let name = hyper::header::HeaderName::from_bytes(name.as_bytes()).unwrap();
		let value = header::HeaderValue::from_str(value).unwrap();
		map.append(name, value);
	}
	map
}

fn assert_isolation_headers(headers: &hyper::HeaderMap) {
	assert_eq!(headers["cross-origin-resource-policy"], "same-origin");
	assert_eq!(headers["cross-origin-opener-policy"], "same-origin");
	assert_eq!(headers["origin-agent-cluster"], "?1");
	assert!(!headers.contains_key("x-aidash-viewer-token"));
}

async fn next_data_frame(response_body: &mut Body) -> Vec<u8> {
	tokio::time::timeout(Duration::from_secs(2), response_body.frame())
		.await
		.expect("timed out waiting for SSE frame")
		.expect("SSE stream ended unexpectedly")
		.expect("SSE frame error")
		.into_data()
		.unwrap_or_else(|_| panic!("expected data frame"))
		.to_vec()
}

#[tokio::test]
async fn cookie_drop_in_iframe_returns_escaped_night_ops_html_fallback() {
	let authority = AppAuthority::new(None, None);
	for headers in [
		header_map(&[("sec-fetch-dest", "iframe")]),
		header_map(&[("sec-fetch-site", "cross-site")]),
	] {
		let response = dispatch_with_headers(
			&authority,
			Some("app.aidashusercontent.app"),
			&hyper::Method::GET,
			"/items/<script>\"x",
			"token=secret123",
			&headers,
		)
		.await;
		let (status, response_headers, bytes) = body(response).await;
		let html = String::from_utf8(bytes).unwrap();
		assert_eq!(status, StatusCode::FORBIDDEN);
		assert_eq!(
			response_headers[header::CONTENT_TYPE],
			"text/html; charset=utf-8"
		);
		assert_eq!(response_headers[header::CACHE_CONTROL], "no-store");
		assert_eq!(response_headers["referrer-policy"], "no-referrer");
		assert_eq!(response_headers["x-content-type-options"], "nosniff");
		let csp = response_headers["content-security-policy"]
			.to_str()
			.unwrap();
		assert!(!csp.contains("frame-ancestors 'none'"), "{csp}");
		assert!(csp.contains("script-src 'sha256-"), "{csp}");
		assert!(!csp.contains("script-src 'unsafe-inline'"), "{csp}");
		assert_isolation_headers(&response_headers);
		assert!(html.contains("#0d0f12"), "{html}");
		assert!(html.contains("#b5e655"), "{html}");
		assert!(html.contains("Open in new tab"), "{html}");
		assert!(html.contains("aidash:cookie-dropped"), "{html}");
		assert!(html.contains("window.parent.postMessage"), "{html}");
		assert!(html.contains("Opened outside the dashboard"), "{html}");
		assert!(html.contains("<noscript>"), "{html}");
		assert!(
			html.contains("data-path=\"/items/&lt;script&gt;&quot;x\""),
			"{html}"
		);
		assert!(
			!html.contains("href=\"https://app.aidashusercontent.app"),
			"{html}"
		);
		assert!(!html.contains("target=\"_blank\""), "{html}");
		assert!(!html.contains("/items/<script>"), "{html}");
		assert!(!html.contains("secret123"), "{html}");
	}
	let response = dispatch_with_headers(
		&authority,
		Some("evil.test/@foo"),
		&hyper::Method::GET,
		"/items?secret=xyz",
		"",
		&header_map(&[("sec-fetch-dest", "iframe")]),
	)
	.await;
	let (_, _, bytes) = body(response).await;
	let html = String::from_utf8(bytes).unwrap();
	assert!(html.contains("data-path=\"/items\""), "{html}");
	assert!(!html.contains("evil.test"), "{html}");
	assert!(!html.contains("href="), "{html}");
	assert!(!html.contains("xyz"), "{html}");
	let unsafe_path = dispatch_with_headers(
		&authority,
		Some("app.aidashusercontent.app"),
		&hyper::Method::GET,
		"//evil.example/path",
		"",
		&header_map(&[("sec-fetch-dest", "iframe")]),
	)
	.await;
	let (_, _, bytes) = body(unsafe_path).await;
	let html = String::from_utf8(bytes).unwrap();
	assert!(html.contains("data-path=\"/\""), "{html}");
	assert_eq!(authority.app_calls.load(Ordering::Relaxed), 0);
	assert_eq!(authority.event_calls.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn app_write_guard_requires_single_same_origin_sec_fetch_site() {
	for method in [
		hyper::Method::POST,
		hyper::Method::PUT,
		hyper::Method::PATCH,
		hyper::Method::DELETE,
	] {
		let authority = AppAuthority::new(
			Some(sample_app_target(AppUpstream::Pod {
				address: "127.0.0.1:1".into(),
				viewer_token: "viewer".into(),
			})),
			None,
		);
		for bad_headers in [
			header_map(&[("cookie", "__Host-aidash-preview=session")]),
			header_map(&[
				("cookie", "__Host-aidash-preview=session"),
				("sec-fetch-site", "cross-site"),
			]),
			header_map(&[
				("cookie", "__Host-aidash-preview=session"),
				("sec-fetch-site", "none"),
			]),
			header_map(&[
				("cookie", "__Host-aidash-preview=session"),
				("sec-fetch-site", "same-site"),
			]),
			header_map(&[
				("cookie", "__Host-aidash-preview=session"),
				("sec-fetch-site", "same-origin"),
				("sec-fetch-site", "cross-site"),
			]),
		] {
			let response = dispatch_with_headers(
				&authority,
				Some("app.aidashusercontent.app"),
				&method,
				"/records",
				"",
				&bad_headers,
			)
			.await;
			assert_eq!(response.status(), StatusCode::FORBIDDEN, "{method}");
		}
		assert_eq!(
			authority.app_calls.load(Ordering::Relaxed),
			0,
			"{method} must fail before minting a write token"
		);

		let ok_response = dispatch_with_headers(
			&authority,
			Some("app.aidashusercontent.app"),
			&method,
			"/records",
			"",
			&header_map(&[
				("cookie", "__Host-aidash-preview=session"),
				("sec-fetch-site", " Same-Origin "),
			]),
		)
		.await;
		let (_, _, bytes) = body(ok_response).await;
		assert_eq!(
			String::from_utf8(bytes).unwrap(),
			"app proxy under test",
			"{method} with same-origin must reach app authority"
		);
		assert_eq!(authority.app_calls.load(Ordering::Relaxed), 1);
	}
}

#[tokio::test]
async fn reserved_theme_and_bridge_routes_bypass_live_and_app_pods() {
	let events = sample_app_events("https://dashboard.example");
	let authority = AppAuthority::new(None, Some(events));
	let expected_csp = aidash_domain::preview::app_content_security_policy(
		"https://dashboard.example",
		&["cdn.jsdelivr.net".into()],
	);

	let theme = dispatch_with_headers(
		&authority,
		Some("app.aidashusercontent.app"),
		&hyper::Method::GET,
		"/_aidash/theme.css",
		"",
		&header_map(&[("cookie", "__Host-aidash-preview=session")]),
	)
	.await;
	let (status, headers, bytes) = body(theme).await;
	let css = String::from_utf8(bytes).unwrap();
	assert_eq!(status, StatusCode::OK);
	assert_eq!(headers[header::CONTENT_TYPE], "text/css; charset=utf-8");
	assert_eq!(headers[header::CACHE_CONTROL], "private, max-age=60");
	assert_eq!(headers["content-security-policy"], expected_csp.as_str());
	assert_isolation_headers(&headers);
	assert!(css.contains("[data-theme=\"dark\"]"), "{css}");
	assert!(css.contains("[data-theme=\"light\"]"), "{css}");
	assert!(css.contains("--color-base-100: #0d0f12;"), "{css}");
	assert!(css.contains("--color-base-100: #f3f5f7;"), "{css}");
	assert!(css.contains("--color-primary: #b5e655;"), "{css}");

	let theme_head = dispatch_with_headers(
		&authority,
		Some("app.aidashusercontent.app"),
		&hyper::Method::HEAD,
		"/_aidash/theme.css",
		"",
		&header_map(&[("cookie", "__Host-aidash-preview=session")]),
	)
	.await;
	let (status, head_headers, head_bytes) = body(theme_head).await;
	assert_eq!(status, StatusCode::OK);
	assert!(head_bytes.is_empty());
	assert_eq!(
		head_headers[header::CONTENT_LENGTH]
			.to_str()
			.unwrap()
			.parse::<usize>()
			.unwrap(),
		css.len()
	);

	let bridge = dispatch_with_headers(
		&authority,
		Some("app.aidashusercontent.app"),
		&hyper::Method::GET,
		"/_aidash/bridge.js",
		"",
		&header_map(&[("cookie", "__Host-aidash-preview=session")]),
	)
	.await;
	let (status, headers, bytes) = body(bridge).await;
	let js = String::from_utf8(bytes).unwrap();
	assert_eq!(status, StatusCode::OK);
	assert_eq!(
		headers[header::CONTENT_TYPE],
		"text/javascript; charset=utf-8"
	);
	assert_eq!(headers[header::CACHE_CONTROL], "private, max-age=60");
	assert_eq!(headers["content-security-policy"], expected_csp.as_str());
	assert_isolation_headers(&headers);
	assert!(
		js.contains("const ALLOWED_ORIGIN = \"https://dashboard.example\";"),
		"{js}"
	);
	assert!(js.contains("aidash:context"), "{js}");
	assert!(js.contains("aidash:navigate"), "{js}");
	assert!(js.contains("{ type: \"aidash:open\", target, id }"), "{js}");
	assert!(js.contains("HIDDEN_CLOSE_MS = 5 * 60 * 1000;"), "{js}");
	assert!(js.contains("placementId"), "{js}");
	assert!(js.contains("NAMED_EVENTS"), "{js}");
	assert!(js.contains("\"data_change\""), "{js}");
	for kind in aidash_domain::app_api::AidashDataKind::ALL {
		assert!(js.contains(&format!("\"{}\"", kind.as_str())), "{js}");
	}
	assert!(js.contains("window.htmx.trigger"), "{js}");
	assert!(!js.contains("data.settings"), "{js}");
	assert!(!js.contains("state.settings"), "{js}");
	assert!(!js.contains("settings:"), "{js}");

	let bad_method = dispatch_with_headers(
		&authority,
		Some("app.aidashusercontent.app"),
		&hyper::Method::POST,
		"/_aidash/theme.css",
		"",
		&header_map(&[
			("cookie", "__Host-aidash-preview=session"),
			("sec-fetch-site", "same-origin"),
		]),
	)
	.await;
	assert_eq!(bad_method.status(), StatusCode::METHOD_NOT_ALLOWED);

	let unknown = dispatch_with_headers(
		&authority,
		Some("app.aidashusercontent.app"),
		&hyper::Method::GET,
		"/_aidash/unknown",
		"",
		&header_map(&[("cookie", "__Host-aidash-preview=session")]),
	)
	.await;
	assert_eq!(unknown.status(), StatusCode::NOT_FOUND);

	assert_eq!(authority.live_calls.load(Ordering::Relaxed), 0);
	assert_eq!(authority.app_calls.load(Ordering::Relaxed), 0);
	assert_eq!(authority.event_calls.load(Ordering::Relaxed), 3);

	let bad_origin = AppAuthority::new(None, Some(sample_app_events("javascript:alert(1)")));
	let refused_bridge = dispatch_with_headers(
		&bad_origin,
		Some("app.aidashusercontent.app"),
		&hyper::Method::GET,
		"/_aidash/bridge.js",
		"",
		&header_map(&[("cookie", "__Host-aidash-preview=session")]),
	)
	.await;
	assert_eq!(refused_bridge.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn reserved_events_route_streams_pointer_only_sse_and_sanitizes_last_event_id() {
	let authority = AppAuthority::new(None, Some(sample_app_events("https://dashboard.example")));
	let response = dispatch_with_headers(
		&authority,
		Some("app.aidashusercontent.app"),
		&hyper::Method::GET,
		"/_aidash/events",
		"",
		&header_map(&[
			("cookie", "__Host-aidash-preview=session"),
			("last-event-id", "evt-42"),
		]),
	)
	.await;
	let status = response.status();
	let headers = response.headers().clone();
	let mut response_body = response.into_body();
	let first = next_data_frame(&mut response_body).await;
	let text = String::from_utf8(first).unwrap();
	assert_eq!(status, StatusCode::OK);
	assert_eq!(
		headers[header::CONTENT_TYPE],
		"text/event-stream; charset=utf-8"
	);
	assert_eq!(headers[header::CACHE_CONTROL], "no-cache");
	assert_eq!(headers["x-accel-buffering"], "no");
	assert_isolation_headers(&headers);
	assert!(text.contains("retry: 15000\n"), "{text}");
	assert!(text.contains("id: evt-42\n"), "{text}");
	assert!(text.contains("event: ready\n"), "{text}");
	assert!(text.contains("\"kinds\":[\"tasks\"]"), "{text}");
	assert!(
		text.contains("\"nodes\":[\"brave-otter-k3m9q2xa\"]"),
		"{text}"
	);
	assert!(text.contains("\"last_event_id\":\"evt-42\""), "{text}");
	assert!(!text.contains("alice"), "{text}");
	assert!(!text.contains("acme"), "{text}");
	// The page refetches once the stream knows where the data stands, so what
	// changed while it was disconnected appears.
	assert_eq!(
		String::from_utf8(next_data_frame(&mut response_body).await).unwrap(),
		"event: data_change\ndata: {\"catch_up\":true}\n\n\
		 event: tasks\ndata: {\"catch_up\":true}\n\n"
	);
	assert!(
		tokio::time::timeout(Duration::from_millis(25), response_body.frame())
			.await
			.is_err(),
		"SSE stream must stay open after its first frames"
	);
	drop(response_body);
	assert_eq!(authority.live_calls.load(Ordering::Relaxed), 0);
	assert_eq!(authority.app_calls.load(Ordering::Relaxed), 0);
	assert_eq!(authority.event_calls.load(Ordering::Relaxed), 1);

	assert_eq!(app::sanitize_last_event_id("ok\nevent:evil"), None);

	let injected = dispatch_with_headers(
		&authority,
		Some("app.aidashusercontent.app"),
		&hyper::Method::GET,
		"/_aidash/events",
		"",
		&header_map(&[
			("cookie", "__Host-aidash-preview=session"),
			("last-event-id", "ok\tevent:evil"),
		]),
	)
	.await;
	let mut injected_body = injected.into_body();
	let first = next_data_frame(&mut injected_body).await;
	let text = String::from_utf8(first).unwrap();
	assert!(!text.contains("event:evil"), "{text}");
	assert!(!text.contains("\nid: "), "{text}");
	drop(injected_body);

	let mut revoked = AppAuthority::new(None, Some(sample_app_events("https://dashboard.example")));
	revoked.revoked = true;
	let response = dispatch_with_headers(
		&revoked,
		Some("app.aidashusercontent.app"),
		&hyper::Method::GET,
		"/_aidash/events",
		"",
		&header_map(&[("cookie", "__Host-aidash-preview=session")]),
	)
	.await;
	assert_eq!(response.status(), StatusCode::FORBIDDEN);

	let revoked_page = dispatch_with_headers(
		&revoked,
		Some("app.aidashusercontent.app"),
		&hyper::Method::GET,
		"/records",
		"",
		&header_map(&[("cookie", "__Host-aidash-preview=session")]),
	)
	.await;
	assert_eq!(revoked_page.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn an_app_event_stream_tells_changes_until_the_viewer_may_no_longer_look() {
	use aidash_application::preview::AppNotice;
	let pointer = serde_json::json!({"node": "alpha"});
	let changes = Changes(
		[
			Some(Vec::new()),
			Some(Vec::new()),
			Some(vec![
				AppNotice {
					kind: Some(aidash_domain::app_api::AidashDataKind::Tasks),
					pointer: pointer.clone(),
				},
				AppNotice {
					kind: None,
					pointer,
				},
			]),
			None,
		]
		.into(),
	);
	let mut body = app::app_events_stream(
		(
			Bytes::from_static(b"event: ready\n\n"),
			Bytes::from_static(b"event: data_change\n\n"),
		),
		(Duration::from_millis(5), Duration::ZERO),
		Box::new(changes),
	);
	assert_eq!(next_data_frame(&mut body).await, b"event: ready\n\n");
	assert_eq!(next_data_frame(&mut body).await, b"event: data_change\n\n");
	assert_eq!(next_data_frame(&mut body).await, b": keepalive\n\n");
	let told = String::from_utf8(next_data_frame(&mut body).await).unwrap();
	assert_eq!(
		told,
		"event: data_change\ndata: {\"kind\":\"tasks\",\"node\":\"alpha\"}\n\n\
		 event: tasks\ndata: {\"kind\":\"tasks\",\"node\":\"alpha\"}\n\n\
		 event: data_change\ndata: {\"kind\":\"records\",\"node\":\"alpha\"}\n\n"
	);
	assert!(
		tokio::time::timeout(Duration::from_secs(2), body.frame())
			.await
			.expect("timed out waiting for SSE close")
			.is_none()
	);
}

#[tokio::test]
async fn static_assets_short_circuit_without_waking_the_app_pod() {
	let asset_bytes = b"body { color: #b5e655; }".to_vec();
	let asset = aidash_application::preview::AppStaticAsset {
		placement_id: uuid::Uuid::from_u128(2),
		tenant: "acme".into(),
		session: uuid::Uuid::from_u128(4),
		frame_ancestor: "https://dashboard.example".into(),
		cdn_allowlist: vec!["cdn.jsdelivr.net".into()],
		media_type: "text/css; charset=utf-8".into(),
		bytes: asset_bytes.clone(),
	};
	let authority = AppAuthority::new(Some(sample_app_target(AppUpstream::Static(asset))), None);
	let expected_csp = aidash_domain::preview::app_content_security_policy(
		"https://dashboard.example",
		&["cdn.jsdelivr.net".into()],
	);

	let response = dispatch_with_headers(
		&authority,
		Some("app.aidashusercontent.app"),
		&hyper::Method::GET,
		"/static/app.css",
		"",
		&header_map(&[("cookie", "__Host-aidash-preview=session")]),
	)
	.await;
	let (status, headers, bytes) = body(response).await;
	assert_eq!(status, StatusCode::OK);
	assert_eq!(headers[header::CONTENT_TYPE], "text/css; charset=utf-8");
	assert_eq!(headers[header::CACHE_CONTROL], "private, max-age=60");
	assert_eq!(headers["content-security-policy"], expected_csp.as_str());
	assert_isolation_headers(&headers);
	let etag = headers[header::ETAG].to_str().unwrap().to_owned();
	assert!(etag.starts_with('"') && etag.ends_with('"'), "{etag}");
	assert_eq!(bytes, asset_bytes);
	assert_eq!(
		*authority.served.lock().unwrap(),
		[("acme".into(), asset_bytes.len() as u64)]
	);

	let not_modified = dispatch_with_headers(
		&authority,
		Some("app.aidashusercontent.app"),
		&hyper::Method::GET,
		"/static/app.css",
		"",
		&header_map(&[
			("cookie", "__Host-aidash-preview=session"),
			("if-none-match", &etag),
		]),
	)
	.await;
	let (status, headers, bytes) = body(not_modified).await;
	assert_eq!(status, StatusCode::NOT_MODIFIED);
	assert!(bytes.is_empty());
	assert_eq!(headers[header::ETAG], etag.as_str());
	assert_eq!(headers["content-security-policy"], expected_csp.as_str());
	assert_isolation_headers(&headers);

	let head_response = dispatch_with_headers(
		&authority,
		Some("app.aidashusercontent.app"),
		&hyper::Method::HEAD,
		"/static/app.css",
		"",
		&header_map(&[("cookie", "__Host-aidash-preview=session")]),
	)
	.await;
	let (status, headers, bytes) = body(head_response).await;
	assert_eq!(status, StatusCode::OK);
	assert!(bytes.is_empty());
	assert_eq!(
		headers[header::CONTENT_LENGTH],
		asset_bytes.len().to_string().as_str()
	);
	assert_eq!(authority.served.lock().unwrap().len(), 1);
}

/// An app whose Pod becomes ready at the third look.
#[tokio::test(start_paused = true)]
async fn a_request_made_by_a_page_waits_for_the_app_pod() {
	let mut authority = AppAuthority::new(Some(sample_app_target(AppUpstream::Starting)), None);
	authority.ready_after = Some(3);
	let found = app::resolve(
		&authority,
		"app.aidashusercontent.app",
		"session",
		&hyper::Method::GET,
		"/rows",
		&header_map(&[("hx-request", "true"), ("sec-fetch-dest", "empty")]),
	)
	.await;
	let Ok(Some(target)) = found else {
		panic!("the request waits until the Pod is ready");
	};
	assert!(matches!(target.upstream, AppUpstream::Pod { .. }));
	assert_eq!(authority.app_calls.load(Ordering::Relaxed), 3);
}

#[rstest::rstest]
#[case::page(&[("sec-fetch-dest", "iframe")], "text/html; charset=utf-8", 2)]
#[case::fragment(&[("hx-request", "true")], "text/plain; charset=utf-8", 120)]
#[tokio::test(start_paused = true)]
async fn a_starting_app_answers_within_its_limit(
	#[case] headers: &[(&str, &str)],
	#[case] media_type: &str,
	#[case] seconds: u64,
) {
	let authority = AppAuthority::new(Some(sample_app_target(AppUpstream::Starting)), None);
	let began = tokio::time::Instant::now();
	let mut headers = headers.to_vec();
	headers.push(("cookie", "__Host-aidash-preview=session"));
	let response = dispatch_with_headers(
		&authority,
		Some("app.aidashusercontent.app"),
		&hyper::Method::GET,
		"/",
		"",
		&header_map(&headers),
	)
	.await;
	let waited = began.elapsed();
	assert!(
		(Duration::from_secs(seconds)..Duration::from_secs(seconds + 1)).contains(&waited),
		"{waited:?}"
	);
	let (status, headers, _) = body(response).await;
	assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
	assert_eq!(headers[header::CONTENT_TYPE], media_type);
}

#[tokio::test]
async fn a_page_says_why_the_app_does_not_open() {
	let page = |kind, language| {
		app::waiting(
			kind,
			&hyper::Method::GET,
			&header_map(&[("sec-fetch-dest", "iframe"), ("accept-language", language)]),
		)
	};
	for (kind, language, status, text) in [
		(
			app::Waiting::Failed,
			"en-US",
			StatusCode::BAD_GATEWAY,
			"The app does not start",
		),
		(
			app::Waiting::Withdrawn,
			"en-US",
			StatusCode::GONE,
			"This app was withdrawn",
		),
		(
			app::Waiting::Withdrawn,
			"ja,en;q=0.8",
			StatusCode::GONE,
			"取り下げられました",
		),
	] {
		let (answered, headers, bytes) = body(page(kind, language)).await;
		assert_eq!(answered, status);
		assert_isolation_headers(&headers);
		let html = String::from_utf8(bytes).unwrap();
		assert!(html.contains(text), "{html}");
		// Nothing changes by waiting, so the page does not load itself again.
		assert!(!html.contains("aria-busy=\"true\""));
	}
}

fn decode_http_body(head_lower: &str, raw_body: &str) -> String {
	if !head_lower.contains("transfer-encoding: chunked") {
		return raw_body.to_owned();
	}
	let mut rest = raw_body;
	let mut out = String::new();
	while let Some((size_line, tail)) = rest.split_once("\r\n") {
		let size = usize::from_str_radix(size_line.trim(), 16).unwrap();
		if size == 0 {
			break;
		}
		out.push_str(&tail[..size]);
		rest = &tail[size + 2..];
	}
	out
}

#[tokio::test]
async fn app_proxy_injects_viewer_token_forwards_htmx_and_strips_token_from_response() {
	let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
	let upstream_addr = upstream.local_addr().unwrap();
	let seen_headers = Arc::new(Mutex::new(
		std::collections::HashMap::<String, String>::new(),
	));
	let seen_for_server = seen_headers.clone();
	let pod_task = tokio::spawn(async move {
		let (mut stream, _) = upstream.accept().await.unwrap();
		let head = read_head(&mut stream).await;
		let mut content_length = 0_usize;
		let mut parsed = std::collections::HashMap::new();
		for line in head.lines().skip(1) {
			if let Some((name, value)) = line.split_once(':') {
				let lower = name.trim().to_ascii_lowercase();
				let value = value.trim().to_owned();
				if lower == "content-length" {
					content_length = value.parse().unwrap();
				}
				parsed.insert(lower, value);
			}
		}
		let mut payload = vec![0_u8; content_length];
		stream.read_exact(&mut payload).await.unwrap();
		assert_eq!(&payload, b"name=demo");
		*seen_for_server.lock().unwrap() = parsed;
		let body = "<div>saved</div>";
		let response = format!(
			"HTTP/1.1 201 Created\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nX-Aidash-Viewer-Token: leaked-back\r\nContent-Security-Policy: default-src *\r\nCross-Origin-Resource-Policy: cross-origin\r\nConnection: close\r\n\r\n{body}",
			body.len()
		);
		stream.write_all(response.as_bytes()).await.unwrap();
	});

	let authority = Arc::new(AppAuthority::new(
		Some(sample_app_target(AppUpstream::Pod {
			address: upstream_addr.to_string(),
			viewer_token: "minted-viewer-token".into(),
		})),
		None,
	));
	let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
	let gateway_addr = listener.local_addr().unwrap();
	let (_stop, stopping) = watch::channel(false);
	let gateway_authority = authority.clone();
	let gateway_task = tokio::spawn(async move {
		serve(listener, gateway_authority, stopping).await.unwrap();
	});

	// Write without Sec-Fetch-Site must be blocked before calling authority.app.
	let mut blocked = TcpStream::connect(gateway_addr).await.unwrap();
	blocked
		.write_all(b"POST /records HTTP/1.1\r\nHost: app.aidashusercontent.app\r\nCookie: __Host-aidash-preview=session\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
		.await
		.unwrap();
	let mut blocked_raw = Vec::new();
	tokio::time::timeout(
		Duration::from_secs(5),
		blocked.read_to_end(&mut blocked_raw),
	)
	.await
	.unwrap()
	.unwrap();
	assert!(
		String::from_utf8(blocked_raw)
			.unwrap()
			.starts_with("HTTP/1.1 403")
	);
	assert_eq!(authority.app_calls.load(Ordering::Relaxed), 0);

	let body_payload = "name=demo";
	let raw_request = format!(
		"POST /records HTTP/1.1\r\n\
		Host: app.aidashusercontent.app\r\n\
		Cookie: __Host-aidash-preview=session\r\n\
		Authorization: Bearer secret\r\n\
		Sec-Fetch-Site: same-origin\r\n\
		Content-Type: application/x-www-form-urlencoded\r\n\
		Content-Length: {}\r\n\
		HX-Request: true\r\n\
		HX-Boosted: true\r\n\
		HX-Current-URL: https://app.aidashusercontent.app/records\r\n\
		HX-History-Restore-Request: false\r\n\
		HX-Prompt: confirm\r\n\
		HX-Target: #list\r\n\
		HX-Trigger: save-btn\r\n\
		HX-Trigger-Name: save\r\n\
		Last-Event-ID: evt-9\r\n\
		X-Aidash-Viewer-Token: forged-token\r\n\
		X-Aidash-App-Id: forged-app\r\n\
		X-Aidash-Node: forged-node\r\n\
		Connection: close\r\n\r\n{body_payload}",
		body_payload.len()
	);
	let mut client = TcpStream::connect(gateway_addr).await.unwrap();
	client.write_all(raw_request.as_bytes()).await.unwrap();
	let mut raw_response = Vec::new();
	tokio::time::timeout(
		Duration::from_secs(5),
		client.read_to_end(&mut raw_response),
	)
	.await
	.unwrap()
	.unwrap();
	pod_task.await.unwrap();
	gateway_task.abort();

	let seen = seen_headers.lock().unwrap();
	assert_eq!(
		seen.get("x-aidash-viewer-token").map(String::as_str),
		Some("minted-viewer-token")
	);
	assert_eq!(
		seen.get("x-aidash-placement-id").map(String::as_str),
		Some(uuid::Uuid::from_u128(2).to_string().as_str())
	);
	assert_eq!(
		seen.get("x-aidash-app-version").map(String::as_str),
		Some(uuid::Uuid::from_u128(3).to_string().as_str())
	);
	for forbidden in [
		"cookie",
		"authorization",
		"sec-fetch-site",
		"x-aidash-app-id",
		"x-aidash-node",
	] {
		assert!(!seen.contains_key(forbidden), "{forbidden} reached App Pod");
	}
	for (name, expected) in [
		("hx-request", "true"),
		("hx-boosted", "true"),
		(
			"hx-current-url",
			"https://app.aidashusercontent.app/records",
		),
		("hx-history-restore-request", "false"),
		("hx-prompt", "confirm"),
		("hx-target", "#list"),
		("hx-trigger", "save-btn"),
		("hx-trigger-name", "save"),
		("last-event-id", "evt-9"),
	] {
		assert_eq!(seen.get(name).map(String::as_str), Some(expected), "{name}");
	}

	let raw_response = String::from_utf8(raw_response).unwrap();
	let (head, raw_body) = raw_response.split_once("\r\n\r\n").unwrap();
	let head_lower = head.to_ascii_lowercase();
	assert!(head_lower.starts_with("http/1.1 201"), "{head}");
	assert!(
		!head_lower.contains("x-aidash-viewer-token"),
		"viewer token leaked to browser: {head}"
	);
	assert!(!raw_body.contains("leaked-back"), "{raw_body}");
	let expected_csp = aidash_domain::preview::app_content_security_policy(
		"https://dashboard.example",
		&["cdn.jsdelivr.net".into()],
	)
	.to_ascii_lowercase();
	assert!(
		head_lower.contains(&format!("content-security-policy: {expected_csp}")),
		"{head}"
	);
	assert!(
		head_lower.contains("cross-origin-resource-policy: same-origin"),
		"{head}"
	);
	assert!(
		head_lower.contains("cross-origin-opener-policy: same-origin"),
		"{head}"
	);
	assert!(head_lower.contains("origin-agent-cluster: ?1"), "{head}");
	assert!(head_lower.contains("cache-control: no-store"), "{head}");
	assert!(
		head_lower.contains("x-content-type-options: nosniff"),
		"{head}"
	);
	assert!(
		head_lower.contains("referrer-policy: no-referrer"),
		"{head}"
	);
	assert_eq!(decode_http_body(&head_lower, raw_body), "<div>saved</div>");
}

/// An endless upload is refused at the limit, not after it was read (#1658).
#[rstest::rstest]
#[case::fits(Some(2), Ok(8))]
#[case::endless(None, Err(hyper::http::StatusCode::PAYLOAD_TOO_LARGE))]
#[tokio::test]
async fn a_forwarded_body_is_read_only_up_to_its_limit(
	#[case] frames: Option<usize>,
	#[case] expected: Result<usize, hyper::http::StatusCode>,
) {
	use std::sync::atomic::{AtomicUsize, Ordering};
	let read = AtomicUsize::new(0);
	let body = StreamBody::new(Box::pin(futures_util::stream::unfold((), |()| {
		let next = read.fetch_add(1, Ordering::SeqCst);
		async move {
			frames.is_none_or(|frames| next < frames).then(|| {
				(
					Ok::<_, BoxError>(Frame::data(Bytes::from_static(b"1234"))),
					(),
				)
			})
		}
	})));
	let collected = bounded(body, 8).await;
	assert_eq!(
		collected
			.map(|bytes| bytes.len())
			.map_err(|(status, _)| status),
		expected
	);
	assert_eq!(read.load(Ordering::SeqCst), 3);
}
