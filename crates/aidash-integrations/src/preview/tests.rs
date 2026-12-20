use super::*;

#[test]
fn the_session_cookie_is_host_only_and_framed_cross_site() {
	let cookie = session_cookie("secret", 3600);
	assert_eq!(
		cookie,
		"__Host-aidash-preview=secret; Path=/; Max-Age=3600; Secure; HttpOnly; SameSite=None"
	);
	assert!(cookie.contains("__Host-"));
	assert!(!cookie.contains("Domain"));
	assert!(cookie.contains("Path=/"));
	assert!(cookie.contains("Secure"));
	assert!(cookie.contains("HttpOnly"));
	assert!(cookie.contains("SameSite=None"));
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
			return Err(aidash_application::Error::Forbidden(
				aidash_domain::settlement::ForbiddenReason::Unspecified,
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
	for name in ["accept", "content-type", "range", "if-none-match"] {
		assert!(forwarded_request_header(name), "{name}");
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
		Err(aidash_application::Error::Forbidden(
			aidash_domain::settlement::ForbiddenReason::Unspecified,
		))
	}
	async fn view(&self, _: &str, _: &str, _: &str) -> aidash_application::Result<Page> {
		Err(aidash_application::Error::Forbidden(
			aidash_domain::settlement::ForbiddenReason::Unspecified,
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
			return Err(aidash_application::Error::Forbidden(
				aidash_domain::settlement::ForbiddenReason::Unspecified,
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
			Err(aidash_application::Error::Forbidden(
				aidash_domain::settlement::ForbiddenReason::Unspecified,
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
