use serde_json::{Value, json};
use std::{
	fs,
	io::Write,
	os::unix::fs::PermissionsExt,
	path::PathBuf,
	process::{Command, Stdio},
	time::{Duration, SystemTime},
};
use tokio::{
	io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
	net::{TcpListener, TcpStream},
	time::timeout,
};

const BIN: &str = env!("CARGO_BIN_EXE_aidash-sandbox-tools");

fn cli(args: &[&str], input: Value) -> Value {
	let mut child = Command::new(BIN)
		.args(args)
		.stdin(Stdio::piped())
		.stdout(Stdio::piped())
		.stderr(Stdio::piped())
		.spawn()
		.unwrap();
	if !input.is_null() {
		write!(child.stdin.take().unwrap(), "{input}").unwrap();
	}
	let output = child.wait_with_output().unwrap();
	assert!(output.status.success(), "{args:?} failed");
	assert!(output.stderr.is_empty());
	serde_json::from_slice(&output.stdout).unwrap()
}

struct Run(String);

impl Run {
	fn new() -> Self {
		let id = tempfile::tempdir().unwrap();
		Self(format!(
			"test-{}-{}",
			std::process::id(),
			id.path()
				.file_name()
				.unwrap()
				.to_string_lossy()
				.replace('.', "")
		))
	}

	fn dir(&self) -> PathBuf {
		PathBuf::from("/tmp/aidash-browser").join(&self.0)
	}
}

impl Drop for Run {
	fn drop(&mut self) {
		let _ = Command::new(BIN)
			.args(["browser", "ctl", "cleanup", &self.0])
			.output();
	}
}

#[test]
fn capabilities() {
	assert_eq!(
		cli(&["--capabilities"], Value::Null),
		json!({"protocol_version":"1.0.0","capabilities":["browser","overlay","render"]})
	);
}

#[test]
fn handover_is_private_revocable_and_expires() {
	let run = Run::new();
	let id = run.0.as_str();
	let token = "a".repeat(43);
	let input = json!({"token": token, "handover_port": 6080, "storage_state":{"cookies":[]}});
	assert_eq!(
		cli(&["browser", "ctl", "prepare", id], input.clone()),
		json!({"prepared":true})
	);
	let req = run.dir().join("request.json");
	assert_eq!(
		fs::metadata(&req).unwrap().permissions().mode() & 0o777,
		0o600
	);
	assert_eq!(
		serde_json::from_slice::<Value>(&fs::read(req).unwrap()).unwrap(),
		input
	);
	let write = || cli(&["browser", "tokens", "write", id, "5901"], input.clone());
	let verify = |value: &str| cli(&["browser", "tokens", "verify", id], json!({"token":value}));
	write();
	let path = run.dir().with_file_name("tokens").join(format!("{id}.tok"));
	assert_eq!(
		fs::metadata(&path).unwrap().permissions().mode() & 0o777,
		0o600
	);
	assert_eq!(
		fs::read_to_string(&path).unwrap(),
		format!("{token}: 127.0.0.1:5901\n")
	);
	assert_eq!(verify(&token), json!({"valid":true}));
	assert_eq!(verify(&"b".repeat(43)), json!({"valid":false}));
	fs::File::options()
		.write(true)
		.open(&path)
		.unwrap()
		.set_modified(SystemTime::now() - Duration::from_secs(120))
		.unwrap();
	assert_eq!(verify(&token), json!({"valid":false}));
	write();
	for _ in 0..2 {
		cli(&["browser", "tokens", "remove", id], Value::Null);
		assert!(!path.exists());
	}
	assert_eq!(verify(&token), json!({"valid":false}));
}

async fn head(socket: &mut TcpStream, phase: &str) -> String {
	let mut bytes = vec![];
	while !bytes.ends_with(b"\r\n\r\n") {
		assert!(bytes.len() < 65536);
		let byte = socket.read_u8().await.unwrap_or_else(|error| {
			panic!(
				"{phase}: header read failed after {} bytes: {error}",
				bytes.len()
			)
		});
		bytes.push(byte);
	}
	String::from_utf8(bytes).unwrap()
}

async fn start_proxy(addr: std::net::SocketAddr) -> (tokio::process::Child, u16) {
	let mut proxy = tokio::process::Command::new(BIN)
		.args(["browser", "proxy"])
		.env("HTTPS_PROXY", format!("http://aidash:secret@{addr}"))
		.stdout(Stdio::piped())
		.stderr(Stdio::piped())
		.kill_on_drop(true)
		.spawn()
		.unwrap();
	let mut line = String::new();
	BufReader::new(proxy.stdout.take().unwrap())
		.read_line(&mut line)
		.await
		.unwrap();
	let port: u16 =
		serde_json::from_value(serde_json::from_str::<Value>(&line).unwrap()["port"].clone())
			.unwrap();
	(proxy, port)
}

async fn stop_proxy(mut proxy: tokio::process::Child) {
	proxy.kill().await.unwrap();
	let mut stderr = vec![];
	proxy
		.stderr
		.take()
		.unwrap()
		.read_to_end(&mut stderr)
		.await
		.unwrap();
	assert!(stderr.is_empty());
}

#[tokio::test]
async fn connect_replaces_client_credentials_and_relays_both_directions() {
	timeout(Duration::from_secs(10), async {
		let gateway = TcpListener::bind("127.0.0.1:0").await.unwrap();
		let (proxy, port) = start_proxy(gateway.local_addr().unwrap()).await;
		let mut client = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
		client
			.write_all(b"CONNECT example.com:443 HTTP/1.1\r\nProxy-Authorization: bad\r\n\r\nping")
			.await
			.unwrap();
		let (mut upstream, _) = gateway.accept().await.unwrap();
		assert_eq!(
			head(&mut upstream, "initial CONNECT").await,
			"CONNECT example.com:443 HTTP/1.1\r\nProxy-Authorization: Basic YWlkYXNoOnNlY3JldA==\r\n\r\n"
		);
		let mut ping = [0; 4];
		upstream.read_exact(&mut ping).await.unwrap();
		assert_eq!(&ping, b"ping");
		upstream
			.write_all(b"HTTP/1.1 200 OK\r\n\r\npong")
			.await
			.unwrap();
		drop(upstream);
		let mut reply = String::new();
		client.read_to_string(&mut reply).await.unwrap();
		assert_eq!(reply, "HTTP/1.1 200 OK\r\n\r\npong");
		drop(client);

		let mut disconnected = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
		disconnected
			.write_all(b"CONNECT example.org:443 HTTP/1.1\r\n\r\n")
			.await
			.unwrap();
		let (mut idle, _) = gateway.accept().await.unwrap();
		assert!(
			head(&mut idle, "idle CONNECT")
				.await
				.starts_with("CONNECT example.org:443 ")
		);
		drop(disconnected);
		assert_eq!(idle.read(&mut [0; 1]).await.unwrap(), 0);

		stop_proxy(proxy).await;
	})
	.await
	.unwrap();
}

#[tokio::test]
async fn an_unavailable_gateway_returns_bad_gateway() {
	timeout(Duration::from_secs(10), async {
		// Keep this endpoint bound but never listen. Dropping a listener here
		// lets another CLI fixture claim the port before the proxy dials it.
		let reserved = tokio::net::TcpSocket::new_v4().unwrap();
		reserved.bind("127.0.0.1:0".parse().unwrap()).unwrap();
		let (proxy, port) = start_proxy(reserved.local_addr().unwrap()).await;
		let mut client = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
		client
			.write_all(b"CONNECT example.org:443 HTTP/1.1\r\n\r\n")
			.await
			.unwrap();
		assert!(
			head(&mut client, "gateway refusal")
				.await
				.starts_with("HTTP/1.1 502")
		);
		stop_proxy(proxy).await;
		drop(reserved);
	})
	.await
	.unwrap();
}

#[tokio::test]
async fn tab_cap_keeps_known_pages_and_ignores_workers() {
	timeout(Duration::from_secs(10), async {
		let run = Run::new();
		let cdp = TcpListener::bind("127.0.0.1:0").await.unwrap();
		fs::create_dir_all(run.dir()).unwrap();
		fs::write(
			run.dir().join("status.json"),
			json!({"cdp_port":cdp.local_addr().unwrap().port()}).to_string(),
		)
		.unwrap();
		let order = run.dir().join("tabs.json");
		fs::write(&order, r#"["gone","a","b","c","d","e"]"#).unwrap();
		let mut child = tokio::process::Command::new(BIN)
			.args(["browser", "tabs", &run.0])
			.stdout(Stdio::piped())
			.kill_on_drop(true)
			.spawn()
			.unwrap();
		let mut targets = vec![json!({"type":"worker","id":"worker"})];
		for id in ["f", "e", "d", "c", "b", "a"] {
			targets.push(json!({"type":"page","id":id}));
		}
		for (path, body) in [
			("list", json!(targets).to_string()),
			("close/f", "ok".into()),
		] {
			let (mut stream, _) = cdp.accept().await.unwrap();
			assert!(
				head(&mut stream, path)
					.await
					.starts_with(&format!("GET /json/{path} HTTP/1.1\r\n"))
			);
			stream
				.write_all(
					format!(
						"HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
						body.len()
					)
					.as_bytes(),
				)
				.await
				.unwrap();
		}
		assert!(child.wait().await.unwrap().success());
		let mut output = String::new();
		child
			.stdout
			.take()
			.unwrap()
			.read_to_string(&mut output)
			.await
			.unwrap();
		assert_eq!(
			serde_json::from_str::<Value>(&output).unwrap(),
			json!({"closed":1})
		);
		assert_eq!(
			serde_json::from_slice::<Value>(&fs::read(order).unwrap()).unwrap(),
			json!(["a", "b", "c", "d", "e"])
		);
	})
	.await
	.unwrap();
}

#[test]
fn overlay_publishes_or_preserves_the_previous_tree() {
	let root = tempfile::tempdir().unwrap();
	let pending = root.path().join("pending");
	let live = root.path().join("live");
	let publish = || {
		Command::new(BIN)
			.arg("overlay")
			.arg(&pending)
			.arg(&live)
			.output()
			.unwrap()
			.status
			.success()
	};
	fs::create_dir(&pending).unwrap();
	fs::write(pending.join("manifest"), "old").unwrap();
	assert!(publish());
	assert!(!pending.exists());
	assert!(!publish());
	assert_eq!(fs::read_to_string(live.join("manifest")).unwrap(), "old");
	fs::create_dir(&pending).unwrap();
	fs::write(pending.join("manifest"), "new").unwrap();
	assert_eq!(publish(), cfg!(target_os = "linux"));
	let (new, old) = if cfg!(target_os = "linux") {
		(&live, &pending)
	} else {
		(&pending, &live)
	};
	assert_eq!(fs::read_to_string(new.join("manifest")).unwrap(), "new");
	assert_eq!(fs::read_to_string(old.join("manifest")).unwrap(), "old");
}

#[test]
fn malformed_render_and_lost_mcp_calls_are_distinct() {
	assert_eq!(
		cli(&["render", "invalid"], Value::Null),
		json!({"state":"malformed"})
	);
	let run = Run::new();
	let mut child = Command::new(BIN)
		.args(["browser", "ctl", "call", &run.0, "5"])
		.stdin(Stdio::piped())
		.stdout(Stdio::piped())
		.stderr(Stdio::piped())
		.spawn()
		.unwrap();
	child
		.stdin
		.take()
		.unwrap()
		.write_all(br#"{"tool":"browser_click","arguments":{"value":"sensitive"}}"#)
		.unwrap();
	let output = child.wait_with_output().unwrap();
	assert_eq!(output.status.code(), Some(1));
	assert!(output.stdout.is_empty());
	assert!(!String::from_utf8_lossy(&output.stderr).contains("sensitive"));
}
