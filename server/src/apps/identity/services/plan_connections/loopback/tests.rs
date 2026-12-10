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
		.write_all(format!("GET {target} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n").as_bytes())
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

#[tokio::test]
async fn only_this_authorizations_callback_is_captured() {
	let key = key(Uuid::new_v4());
	let bound = bind().await.unwrap();
	let port = bound.port;
	bound.serve(key.clone(), hex_digest("s1"), Duration::from_secs(60));

	for refused in [
		"/auth/callback?code=c&state=other",
		"/favicon.ico",
		"/elsewhere?code=c&state=s1",
	] {
		assert!(
			get(port, refused).await.starts_with("HTTP/1.1 404"),
			"{refused}"
		);
		assert_eq!(take(&key), None, "{refused}");
	}

	let response = get(port, "/auth/callback?code=c&state=s1").await;
	assert!(response.starts_with("HTTP/1.1 200"));
	assert!(response.contains("Cache-Control: no-store"));
	assert_eq!(
		take(&key).as_deref(),
		Some(&*format!(
			"http://127.0.0.1:{port}/auth/callback?code=c&state=s1"
		))
	);
	// Taken once; the listener is gone with it.
	assert_eq!(take(&key), None);
	assert!(TcpStream::connect((LOOPBACK_HOST, port)).await.is_err());
}

#[tokio::test]
async fn a_new_start_replaces_the_earlier_listener() {
	let key = key(Uuid::new_v4());
	let first = bind().await.unwrap();
	let first_port = first.port;
	first.serve(key.clone(), hex_digest("s1"), Duration::from_secs(60));
	let second = bind().await.unwrap();
	let second_port = second.port;
	second.serve(key.clone(), hex_digest("s2"), Duration::from_secs(60));
	tokio::task::yield_now().await;
	tokio::time::sleep(Duration::from_millis(50)).await;

	assert!(
		TcpStream::connect((LOOPBACK_HOST, first_port))
			.await
			.is_err()
	);
	assert!(
		get(second_port, "/auth/callback?code=c&state=s2")
			.await
			.starts_with("HTTP/1.1 200")
	);
	assert!(take(&key).is_some());
}

#[tokio::test]
async fn close_ends_the_listener() {
	let key = key(Uuid::new_v4());
	let bound = bind().await.unwrap();
	let port = bound.port;
	bound.serve(key.clone(), hex_digest("s1"), Duration::from_secs(60));
	close(&key);
	tokio::time::sleep(Duration::from_millis(50)).await;
	assert!(TcpStream::connect((LOOPBACK_HOST, port)).await.is_err());
	assert_eq!(take(&key), None);
}
