use super::*;
use rstest::rstest;

fn key(session: Uuid) -> Key {
	Key {
		session,
		tenant: "t".into(),
		subject: "s".into(),
		provider: "chatgpt".into(),
	}
}

async fn get(port: u16, target: &str) -> String {
	let mut stream = TcpStream::connect((LOOPBACK_HOST, port)).await.unwrap();
	stream
		.write_all(format!("GET {target} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n").as_bytes())
		.await
		.unwrap();
	let mut response = String::new();
	stream.read_to_string(&mut response).await.unwrap();
	response
}

#[rstest]
#[case(
	b"GET /auth/callback?state=s HTTP/1.1\r\n\r\n",
	Some("/auth/callback?state=s")
)]
#[case(b"POST /auth/callback?state=s HTTP/1.1\r\n\r\n", None)]
#[case(b"GET http://evil/ HTTP/1.1\r\n\r\n", None)]
#[case(b"GET /a b HTTP/1.1\r\n\r\n", None)]
#[case(b"GET /a SPDY/3\r\n\r\n", None)]
fn request_lines_are_strict(#[case] request: &[u8], #[case] expected: Option<&str>) {
	assert_eq!(parse_request_line(request).as_deref(), expected);
}

const ORIGIN: &str = "https://dashboard.example";

async fn pending(_: Key, _: String) -> crate::Result<bool> {
	Ok(true)
}

async fn listen(key: &Key, state: &str) -> u16 {
	let (port, bound) = bind(None).await;
	let installed = crate::database::provider_io::run_owner(
		crate::database::provider_io::run_root(async move |outside| {
			install(
				outside,
				key.clone(),
				hex_digest(state),
				bound,
				Instant::now() + Duration::from_secs(900),
				ORIGIN.into(),
				pending,
			)
		}),
	)
	.await;
	assert!(installed);
	port
}

async fn wait_closed(port: u16) {
	for _ in 0..64 {
		if TcpStream::connect((LOOPBACK_HOST, port)).await.is_err() {
			return;
		}
		tokio::task::yield_now().await;
	}
	assert!(
		TcpStream::connect((LOOPBACK_HOST, port)).await.is_err(),
		"listener on port {port} stayed open"
	);
}

fn receipt(page: &str) -> &str {
	page.split_once(r#""receipt":""#)
		.unwrap()
		.1
		.split('"')
		.next()
		.unwrap()
}

#[tokio::test]
async fn only_the_matching_callback_receives_a_receipt() {
	let key = key(Uuid::new_v4());
	let id = hex_digest("s1");
	let port = listen(&key, "s1").await;
	for refused in [
		"/auth/callback?code=c&state=other",
		"/auth/callback?code=c&state=s1&state=s1",
		"/favicon.ico",
		"/elsewhere?code=c&state=s1",
	] {
		let response = get(port, refused).await;
		assert!(response.starts_with("HTTP/1.1 404"), "{refused}");
		assert!(!response.contains("receipt"));
	}

	let target = "/auth/callback?code=private&state=s1";
	let response = get(port, target).await;
	assert!(response.starts_with("HTTP/1.1 200"));
	assert!(response.contains("Cache-Control: no-store"));
	assert!(response.contains("Referrer-Policy: no-referrer"));
	assert!(response.contains("script-src 'nonce-"));
	assert!(response.contains(r#","https://dashboard.example");"#));
	assert!(!response.contains("private"));
	assert!(!response.contains("Location:"));
	let proof = receipt(&response);
	assert_eq!(proof.len(), 64);
	assert_eq!(captured(&key, &id, &"0".repeat(64)), None);
	assert_eq!(
		captured(&key, &id, proof),
		Some(format!("http://127.0.0.1:{port}{target}"))
	);
	assert!(TcpStream::connect((LOOPBACK_HOST, port)).await.is_err());
	close(&key, &id);
	assert_eq!(captured(&key, &id, proof), None);
}

#[tokio::test]
async fn a_late_close_or_poll_cannot_take_the_replacement() {
	let key = key(Uuid::new_v4());
	let first_port = listen(&key, "s1").await;
	let second_port = listen(&key, "s2").await;
	wait_closed(first_port).await;
	let response = get(second_port, "/auth/callback?code=c&state=s2").await;
	let proof = receipt(&response);
	close(&key, &hex_digest("s1"));
	assert_eq!(captured(&key, &hex_digest("s1"), proof), None);
	assert!(captured(&key, &hex_digest("s2"), proof).is_some());
	close(&key, &hex_digest("s2"));
}

#[tokio::test]
async fn an_occupied_port_falls_back_to_paste_and_returns_the_permit() {
	let sockets = Arc::new(Semaphore::new(1));
	let occupied = TcpListener::bind((LOOPBACK_HOST, 0)).await.unwrap();
	let (port, bound) =
		redirect(bind_on(sockets.clone(), occupied.local_addr().unwrap().port()).await);
	assert_eq!(port, 1457);
	assert!(bound.is_none());
	assert!(bind_on(sockets, 0).await.is_some());
	let (port, bound) = bind(Some(49123)).await;
	assert_eq!(port, 49123);
	assert!(bound.is_none());
}

#[tokio::test]
async fn concurrent_starts_compete_for_the_last_socket_and_a_capture_releases_it() {
	let sockets = Arc::new(Semaphore::new(64));
	let _other = sockets.try_acquire_many(63).unwrap();
	let (left, right) = tokio::join!(bind_on(sockets.clone(), 0), bind_on(sockets.clone(), 0));
	assert_ne!(left.is_some(), right.is_some());
	let bound = left.or(right).unwrap();
	let port = bound.port;
	assert_eq!(redirect(bind_on(sockets.clone(), 0).await).0, PASTE_PORT);
	let key = key(Uuid::new_v4());
	let id = hex_digest("s");
	let (install_key, install_id) = (key.clone(), id.clone());
	let installed = crate::database::provider_io::run_owner(
		crate::database::provider_io::run_root(async move |outside| {
			install(
				outside,
				install_key,
				install_id,
				Some(bound),
				Instant::now() + Duration::from_secs(900),
				ORIGIN.into(),
				pending,
			)
		}),
	)
	.await;
	assert!(installed);
	let response = get(port, "/auth/callback?code=c&state=s").await;
	assert!(bind_on(sockets.clone(), 0).await.is_some());
	assert!(captured(&key, &id, receipt(&response)).is_some());
	close(&key, &id);
}

#[tokio::test(start_paused = true)]
async fn a_delayed_reservation_only_gets_the_time_left_on_the_row() {
	let key = key(Uuid::new_v4());
	let (port, bound) = bind(None).await;
	let deadline = Instant::now() + Duration::from_secs(900);
	tokio::time::advance(Duration::from_secs(898)).await;
	let install_key = key.clone();
	let installed = crate::database::provider_io::run_owner(
		crate::database::provider_io::run_root(async move |outside| {
			install(
				outside,
				install_key,
				hex_digest("s"),
				bound,
				deadline,
				ORIGIN.into(),
				pending,
			)
		}),
	)
	.await;
	assert!(installed);
	tokio::time::advance(Duration::from_secs(3)).await;
	wait_closed(port).await;
	let (port, bound) = bind(None).await;
	let installed_late = crate::database::provider_io::run_owner(
		crate::database::provider_io::run_root(async move |outside| {
			install(
				outside,
				key,
				hex_digest("late"),
				bound,
				deadline,
				ORIGIN.into(),
				pending,
			)
		}),
	)
	.await;
	assert!(!installed_late);
	assert!(TcpStream::connect((LOOPBACK_HOST, port)).await.is_err());
}

#[tokio::test]
async fn a_capture_expires_at_the_listener_deadline() {
	let key = key(Uuid::new_v4());
	let port = listen(&key, "s").await;
	let response = get(port, "/auth/callback?code=c&state=s").await;
	let proof = receipt(&response);
	assert!(captured(&key, &hex_digest("s"), proof).is_some());
	tokio::time::pause();
	tokio::time::advance(Duration::from_secs(901)).await;
	assert_eq!(captured(&key, &hex_digest("s"), proof), None);
}

#[tokio::test]
async fn replacement_on_another_replica_retires_a_retained_receipt() {
	let key = key(Uuid::new_v4());
	let (port, bound) = bind(None).await;
	let (current, observed) = tokio::sync::watch::channel(hex_digest("first"));
	let install_key = key.clone();
	let installed = crate::database::provider_io::run_owner(
		crate::database::provider_io::run_root(async move |outside| {
			install(
				outside,
				install_key,
				hex_digest("first"),
				bound,
				Instant::now() + Duration::from_secs(900),
				ORIGIN.into(),
				move |_, id| std::future::ready(Ok(id == *observed.borrow())),
			)
		}),
	)
	.await;
	assert!(installed);
	let response = get(port, "/auth/callback?code=c&state=first").await;
	let proof = receipt(&response);
	assert!(captured(&key, &hex_digest("first"), proof).is_some());
	tokio::time::pause();
	current.send(hex_digest("second")).unwrap();
	tokio::time::advance(Duration::from_secs(3)).await;
	for _ in 0..64 {
		if captured(&key, &hex_digest("first"), proof).is_none() {
			break;
		}
		tokio::task::yield_now().await;
	}
	assert!(captured(&key, &hex_digest("first"), proof).is_none());
}

#[tokio::test]
async fn disconnect_only_retires_attempts_deleted_by_its_transaction() {
	let first = key(Uuid::new_v4());
	let other = key(Uuid::new_v4());
	let port = listen(&first, "deleted").await;
	let retained = listen(&other, "unrelated").await;
	disconnect(&HashSet::from([hex_digest("deleted")]));
	wait_closed(port).await;
	let response = get(retained, "/auth/callback?code=c&state=unrelated").await;
	assert!(response.starts_with("HTTP/1.1 200"));
	close(&other, &hex_digest("unrelated"));
}
