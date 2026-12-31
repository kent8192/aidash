//! What a viewer sees when the authority, the Pod or the request itself is at fault.
use super::*;
use aidash_application::Error;

const HOST: &str = "live.localhost";
const PATIENCE: Duration = Duration::from_secs(5);

/// Answers every question about a viewer with `live`; a viewer it admits without a Pod sees
/// `page`. It can never record a viewing session.
struct Answers<F> {
	live: F,
	page: Option<Page>,
}

#[async_trait]
impl<F> Authority for Answers<F>
where
	F: Fn() -> aidash_application::Result<Option<Proxy>> + Send + Sync,
{
	async fn exchange(&self, _: &str, _: &str) -> aidash_application::Result<Exchange> {
		(self.live)()?;
		Ok(Exchange {
			cookie: aidash_domain::preview::PreviewSecret::parse("s".repeat(43)).unwrap(),
			max_age: 3600,
		})
	}
	async fn view(&self, _: &str, _: &str, _: &str) -> aidash_application::Result<Page> {
		self.page
			.clone()
			.ok_or_else(|| Error::NotFound("file".into()))
	}
	async fn live(&self, _: &str, _: &str, _: bool) -> aidash_application::Result<Option<Proxy>> {
		(self.live)()
	}
	async fn served(
		&self,
		_: WorkspaceId,
		_: uuid::Uuid,
		_: u64,
	) -> aidash_application::Result<()> {
		Err(Error::Internal("no viewing session".into()))
	}
}

fn answers(
	live: impl Fn() -> aidash_application::Result<Option<Proxy>> + Send + Sync + 'static,
	page: Option<Page>,
) -> Arc<dyn Authority> {
	Arc::new(Answers { live, page })
}

fn slots() -> Slots {
	Slots::with_sizes(8, 8, 8)
}

fn proxy(upstream: &str) -> Proxy {
	Proxy {
		preview_id: uuid::Uuid::from_u128(2),
		workspace_id: WORKSPACE,
		session: uuid::Uuid::from_u128(3),
		frame_ancestor: "https://dashboard.example".into(),
		upstream: upstream.into(),
		screen_token: None,
	}
}

/// A gateway whose viewers are all admitted to `proxy`.
async fn gateway_to(slots: Slots, proxy: Proxy) -> (std::net::SocketAddr, watch::Sender<bool>) {
	gateway_over(slots, answers(move || Ok(Some(proxy.clone())), None)).await
}

/// A gateway whose viewers all see `page`.
async fn gateway_showing(page: Page) -> (std::net::SocketAddr, watch::Sender<bool>) {
	gateway_over(slots(), answers(|| Ok(None), Some(page))).await
}

/// A Pod that reads one request head, answers with exactly `reply` and closes.
async fn pod(reply: Vec<u8>) -> String {
	let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
	let address = listener.local_addr().unwrap().to_string();
	tokio::spawn(async move {
		let (mut stream, _) = listener.accept().await.unwrap();
		read_head(&mut stream).await;
		// The gateway may stop reading before the reply ends.
		let _ = stream.write_all(&reply).await;
	});
	address
}

/// Sends one request of a viewer that holds a cookie, on a connection of its own.
async fn send(address: std::net::SocketAddr, line: &str, headers: &str) -> TcpStream {
	let mut stream = TcpStream::connect(address).await.unwrap();
	stream
		.write_all(
			format!(
				"{line} HTTP/1.1\r\nHost: {HOST}\r\nCookie: __Host-aidash-preview=viewer\r\n{headers}\r\n"
			)
			.as_bytes(),
		)
		.await
		.unwrap();
	stream
}

async fn ask(address: std::net::SocketAddr, line: &str, headers: &str) -> (String, String) {
	read_response(&mut send(address, line, headers).await).await
}

fn status(head: &str) -> u16 {
	head.split_whitespace().nth(1).unwrap().parse().unwrap()
}

const UPGRADE: &str = "Connection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Key: fixture\r\nSec-WebSocket-Version: 13\r\n";

#[rstest::rstest]
#[case::signed_out(|| Error::Unauthorized, 403, "preview forbidden")]
#[case::unknown(|| Error::NotFound("Preview".into()), 404, "preview unavailable")]
#[case::too_large(|| Error::Refused("preview_size_limit".into()), 413, "file version too large")]
#[case::not_running(|| Error::Conflict("PREVIEW_UNAVAILABLE".into()), 503, "preview unavailable")]
#[case::ended(|| Error::Conflict("PREVIEW_EXPIRED".into()), 410, "preview stopped")]
#[case::another_conflict(|| Error::Conflict("secret cause".into()), 500, "preview unavailable")]
#[case::broken(|| Error::Internal("secret cause".into()), 500, "preview unavailable")]
#[tokio::test]
async fn a_refusal_of_the_authority_reaches_the_viewer_without_its_cause(
	#[case] error: fn() -> Error,
	#[case] expected: u16,
	#[case] message: &str,
) {
	let (address, _stop) = gateway_over(slots(), answers(move || Err(error()), None)).await;

	for line in [format!("GET {TICKET_PATH}?t=ticket"), "GET /".to_owned()] {
		let (head, body) = ask(address, &line, "").await;
		assert_eq!(status(&head), expected, "{line}: {head}");
		assert_eq!(body, message, "{line}");
		assert!(!head.contains("set-cookie"), "{line}: {head}");
		assert!(head.contains("cache-control: no-store"), "{line}: {head}");
	}
}

#[tokio::test]
async fn a_request_the_gateway_does_not_offer_is_refused_and_not_recorded() {
	let fake = Arc::new(Fake {
		page: Some(page("text/html", None)),
		revoked: false,
		served: Mutex::new(Vec::new()),
	});
	let (address, _stop) = gateway_over(slots(), fake.clone()).await;

	for (line, headers, expected) in [
		(format!("GET {TICKET_PATH}"), "", 403),
		(format!("GET {TICKET_PATH}?next=/"), "", 403),
		(
			format!("POST {TICKET_PATH}?t=ticket"),
			"Content-Length: 0\r\n",
			405,
		),
		("POST /".to_owned(), "Content-Length: 0\r\n", 405),
		// Only another preview is on the same site as this one.
		("GET /".to_owned(), "Sec-Fetch-Site: same-site\r\n", 403),
	] {
		let (head, body) = ask(address, &line, headers).await;
		assert_eq!(status(&head), expected, "{line}: {head}");
		assert_eq!(body, "preview forbidden", "{line}");
		assert!(!head.contains("set-cookie"), "{line}: {head}");
	}
	assert!(fake.served.lock().unwrap().is_empty());
}

#[rstest::rstest]
#[case::own_page("%2Fvnc.html%3Fautoconnect%3D1", "/vnc.html?autoconnect=1")]
#[case::another_origin("%2F%2Fevil.example", "/")]
#[case::absolute("https%3A%2F%2Fevil.example%2F", "/")]
#[tokio::test]
async fn a_ticket_lands_only_on_a_path_of_its_own_preview(
	#[case] next: &str,
	#[case] landing: &str,
) {
	let (address, _stop) = gateway_showing(page("text/html", None)).await;

	let line = format!("GET {TICKET_PATH}?t=ticket&next={next}");
	let (head, _) = ask(address, &line, "").await;

	assert_eq!(status(&head), 303, "{head}");
	assert!(
		head.contains(&format!("\r\nlocation: {landing}\r\n")),
		"{head}"
	);
}

/// Neither page may be shown: one could be framed by anyone, the other fills the gateway.
#[rstest::rstest]
#[case::no_frame_ancestor(
	Page { frame_ancestor: "not an origin".into(), ..page("text/html", None) },
	500,
	"preview unavailable"
)]
#[case::too_large(
	Page { bytes: vec![0; MAX_PAGE_BYTES as usize + 1], ..page("text/html", None) },
	413,
	"file version too large"
)]
#[tokio::test]
async fn a_page_the_gateway_cannot_confine_or_hold_is_not_shown(
	#[case] page: Page,
	#[case] expected: u16,
	#[case] message: &str,
) {
	let (address, _stop) = gateway_showing(page).await;

	let (head, body) = ask(address, "GET /", "").await;

	assert_eq!(status(&head), expected, "{head}");
	assert_eq!(body, message);
}

#[tokio::test]
async fn a_head_request_names_the_length_without_sending_or_recording_the_page() {
	let fake = Arc::new(Fake {
		page: Some(page("text/html", None)),
		revoked: false,
		served: Mutex::new(Vec::new()),
	});
	let (address, _stop) = gateway_over(slots(), fake.clone()).await;

	let mut stream = send(address, "HEAD /", "Connection: close\r\n").await;
	let mut response = String::new();
	tokio::time::timeout(PATIENCE, stream.read_to_string(&mut response))
		.await
		.unwrap()
		.unwrap();

	assert_eq!(status(&response), 200, "{response}");
	let (head, body) = response.split_once("\r\n\r\n").unwrap();
	assert!(
		head.to_ascii_lowercase().contains("content-length: 15"),
		"{head}"
	);
	assert_eq!(body, "");
	assert!(fake.served.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_page_is_shown_even_if_its_viewing_session_cannot_be_recorded() {
	let (address, _stop) = gateway_showing(page("text/html", None)).await;

	let (head, body) = ask(address, "GET /", "").await;

	assert_eq!(status(&head), 200, "{head}");
	assert_eq!(body, "<!doctype html>");
}

#[tokio::test]
async fn a_forwarded_body_that_breaks_off_is_the_viewers_fault() {
	let body = StreamBody::new(futures_util::stream::iter([
		Ok(Frame::data(Bytes::from_static(b"1234"))),
		Err(BoxError::from("connection lost")),
	]));

	assert_eq!(
		bounded(body, 8).await,
		Err((StatusCode::BAD_REQUEST, "preview forbidden"))
	);
}

/// The gateway answers for a Pod it cannot use, and passes on nothing that Pod sent.
#[rstest::rstest]
#[case::silent(b"", "https://dashboard.example", 502)]
#[case::unconfined(
	b"HTTP/1.1 200 OK\r\nX-Pod: pod\r\nContent-Length: 3\r\n\r\npod",
	"not an origin",
	500
)]
#[tokio::test]
async fn a_live_page_that_cannot_be_shown_is_answered_by_the_gateway(
	#[case] reply: &[u8],
	#[case] frame_ancestor: &str,
	#[case] expected: u16,
) {
	let proxy = Proxy {
		frame_ancestor: frame_ancestor.into(),
		..proxy(&pod(reply.to_vec()).await)
	};
	let (address, _stop) = gateway_to(slots(), proxy).await;

	let (head, body) = ask(address, "GET /", "").await;

	assert_eq!(status(&head), expected, "{head}");
	assert_eq!(body, "preview unavailable");
	assert!(!head.contains("x-pod"), "{head}");
}

#[rstest::rstest]
#[case::closed(b"".to_vec(), "https://dashboard.example", 502)]
#[case::not_upgraded(b"HTTP/1.1 200 OK\r\n\r\n".to_vec(), "https://dashboard.example", 502)]
#[case::unconfined(
	b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n\r\n".to_vec(),
	"not an origin",
	500
)]
#[tokio::test]
async fn a_socket_the_pod_does_not_open_properly_is_refused(
	#[case] reply: Vec<u8>,
	#[case] frame_ancestor: &str,
	#[case] expected: u16,
) {
	let proxy = Proxy {
		frame_ancestor: frame_ancestor.into(),
		..proxy(&pod(reply).await)
	};
	let (address, _stop) = gateway_to(slots(), proxy).await;

	let (head, body) = ask(address, "GET /socket", UPGRADE).await;

	assert_eq!(status(&head), expected, "{head}");
	assert_eq!(body, "preview unavailable");
}

/// The Pod keeps the connection open, so only the gateway's own limit can end the wait.
#[tokio::test]
async fn a_handshake_answer_without_an_end_is_given_up() {
	let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
	let upstream = listener.local_addr().unwrap().to_string();
	tokio::spawn(async move {
		let (mut stream, _) = listener.accept().await.unwrap();
		read_head(&mut stream).await;
		// The gateway may stop reading before the answer ends.
		let _ = stream.write_all(&[b'x'; 70_000]).await;
		std::future::pending::<()>().await;
	});
	let (address, _stop) = gateway_to(slots(), proxy(&upstream)).await;

	let (head, body) = ask(address, "GET /socket", UPGRADE).await;

	assert_eq!(status(&head), 502, "{head}");
	assert_eq!(body, "preview unavailable");
}

#[tokio::test]
async fn a_socket_to_a_pod_without_an_address_is_refused() {
	let (address, _stop) = gateway_to(slots(), proxy("no-port")).await;

	let (head, body) = ask(address, "GET /socket", UPGRADE).await;

	assert_eq!(status(&head), 502, "{head}");
	assert_eq!(body, "preview unavailable");
}

/// A development server may send its first message together with the handshake.
#[tokio::test]
async fn a_socket_carries_every_byte_until_the_pod_ends_it() {
	let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
	let upstream = listener.local_addr().unwrap().to_string();
	let pod = tokio::spawn(async move {
		let (mut stream, _) = listener.accept().await.unwrap();
		read_head(&mut stream).await;
		stream
			.write_all(b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Accept: fixture\r\nContent-Security-Policy: pod\r\nSet-Cookie: pod=1\r\n\r\nearly")
			.await
			.unwrap();
		let mut asked = [0; 4];
		stream.read_exact(&mut asked).await.unwrap();
		stream.write_all(b"pong").await.unwrap();
		stream.shutdown().await.unwrap();
		let mut rest = Vec::new();
		stream.read_to_end(&mut rest).await.unwrap();
		(asked, rest)
	});
	let (address, _stop) = gateway_to(slots(), proxy(&upstream)).await;

	let mut client = send(address, "GET /socket", UPGRADE).await;
	let head = tokio::time::timeout(PATIENCE, read_head(&mut client))
		.await
		.unwrap()
		.to_ascii_lowercase();
	client.write_all(b"ping").await.unwrap();
	let mut received = String::new();
	tokio::time::timeout(PATIENCE, client.read_to_string(&mut received))
		.await
		.unwrap()
		.unwrap();
	drop(client);

	assert_eq!(status(&head), 101, "{head}");
	assert!(head.contains("sec-websocket-accept: fixture"), "{head}");
	assert!(!head.contains("policy: pod"), "{head}");
	assert!(!head.contains("set-cookie"), "{head}");
	assert_eq!(received, "earlypong");
	let (asked, rest) = tokio::time::timeout(PATIENCE, pod).await.unwrap().unwrap();
	assert_eq!(&asked, b"ping");
	assert!(rest.is_empty());
}

/// The Pod's screen router serves whatever token it is asked for, so the gateway must compare.
#[tokio::test]
async fn a_browser_screen_is_opened_only_with_its_own_token() {
	let upstream = pod(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n".to_vec()).await;
	let proxy = Proxy {
		screen_token: Some("right".into()),
		..proxy(&upstream)
	};
	let (address, _stop) = gateway_to(slots(), proxy).await;

	for line in ["GET /websockify?token=wrong", "GET /websockify"] {
		let (head, body) = ask(address, line, "").await;
		assert_eq!(status(&head), 403, "{line}: {head}");
		assert_eq!(body, "preview forbidden", "{line}");
	}
	let mut admitted = send(address, "GET /websockify?token=right", "").await;
	let head = tokio::time::timeout(PATIENCE, read_head(&mut admitted))
		.await
		.unwrap();
	assert_eq!(status(&head), 200, "{head}");
}

#[tokio::test]
async fn a_live_preview_without_a_free_slot_is_refused_before_its_pod_is_asked() {
	let (address, _stop) = gateway_to(Slots::with_sizes(8, 8, 0), proxy("no-port")).await;

	let (head, body) = ask(address, "GET /", "").await;

	assert_eq!(status(&head), 503, "{head}");
	assert!(head.contains("retry-after: 5"), "{head}");
	assert_eq!(body, "preview_connection_limit");
}

#[tokio::test]
async fn an_open_socket_ends_once_its_viewer_may_no_longer_see_the_preview() {
	let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
	let authority = live_authority(listener.local_addr().unwrap());
	let pod = tokio::spawn(async move {
		let (mut stream, _) = listener.accept().await.unwrap();
		read_head(&mut stream).await;
		stream
			.write_all(b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n")
			.await
			.unwrap();
		let mut asked = [0; 4];
		stream.read_exact(&mut asked).await.unwrap();
		stream.write_all(&asked).await.unwrap();
		stream.read_to_end(&mut Vec::new()).await.unwrap()
	});
	let (address, _stop) = gateway_over(slots(), authority.clone()).await;
	let mut client = send(address, "GET /socket", UPGRADE).await;
	let mut echoed = [0; 4];
	// An echo shows that the tunnel, and so the timer of its next check, runs.
	tokio::time::timeout(PATIENCE, async {
		read_head(&mut client).await;
		client.write_all(b"ping").await.unwrap();
		client.read_exact(&mut echoed).await.unwrap();
	})
	.await
	.unwrap();
	assert_eq!(&echoed, b"ping");

	authority
		.revoked
		.store(true, std::sync::atomic::Ordering::Relaxed);
	tokio::time::pause();
	tokio::time::advance(PROBE_INTERVAL + Duration::from_secs(1)).await;
	tokio::time::resume();

	let mut rest = Vec::new();
	tokio::time::timeout(PATIENCE, client.read_to_end(&mut rest))
		.await
		.unwrap()
		.unwrap();
	assert!(rest.is_empty());
	let after = tokio::time::timeout(PATIENCE, pod).await.unwrap().unwrap();
	assert_eq!(after, 0, "the Pod's side ends too, without another byte");
}
