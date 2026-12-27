#![cfg(all(feature = "process", unix))]

use serde_json::{Value, json};
use std::{
	fs,
	io::{BufRead, BufReader, Write},
	net::TcpListener,
	os::unix::fs::{PermissionsExt, symlink},
	path::Path,
	process::{Command, Output, Stdio},
	thread,
};

fn run(root: &Path, args: &[&str], input: &[u8], code: i32) -> Output {
	// A rejected command can exit before reading stdin. Fill the pipe before spawning.
	assert!(
		input.len() <= 512,
		"fixture must fit in an empty POSIX pipe"
	);
	let (reader, mut writer) = std::io::pipe().unwrap();
	writer.write_all(input).unwrap();
	drop(writer);
	let out = Command::new(env!("CARGO_BIN_EXE_aidash-acp"))
		.current_dir(root)
		.env("TMPDIR", root)
		.args(args)
		.stdin(reader)
		.stdout(Stdio::piped())
		.stderr(Stdio::piped())
		.output()
		.unwrap();
	assert_eq!(out.status.code(), Some(code), "{out:?}");
	out
}

#[test]
fn image_handshake() {
	let tmp = tempfile::tempdir().unwrap();
	let version = run(tmp.path(), &["--version"], b"", 0);
	assert_eq!(
		version.stdout,
		format!("aidash-acp {}\n", env!("CARGO_PKG_VERSION")).as_bytes()
	);
	let caps = run(tmp.path(), &["--capabilities"], b"", 0);
	assert_eq!(
		serde_json::from_slice::<Value>(&caps.stdout).unwrap(),
		json!({"protocol_version":"1.0.0","capabilities":["account_sign_in","acp_process","direct_control","job_files"]})
	);
}

const SHA: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

#[test]
fn binary_transfer_matches_python_manifest_and_rejects_changed_bytes() {
	let tmp = tempfile::tempdir().unwrap();
	let root = tmp.path();
	let stage = ["files", "stage", "sub/input", "3", SHA];
	for bad in [b"ab".as_slice(), b"abcd", b"xyz"] {
		run(root, &stage, bad, 1);
		assert!(!root.join("sub/input").exists());
	}
	run(root, &stage, b"abc", 0);
	run(root, &stage, b"abc", 1);
	symlink("sub/input", root.join("alias")).unwrap();
	let manifest = run(root, &["files", "manifest"], b"", 0);
	assert_eq!(
		serde_json::from_slice::<Value>(&manifest.stdout).unwrap(),
		json!([{"id":"344cefcd-cf44-5590-8dd2-d8b19a9326ee","path":"sub/input","size":3,"digest":SHA}])
	);
	let fetch = ["files", "fetch", "sub/input", "3", SHA];
	assert_eq!(run(root, &fetch, b"", 0).stdout, b"abc");
	fs::write(root.join("sub/input"), b"xyz").unwrap();
	run(root, &fetch, b"", 1);
	fs::File::create(root.join("large"))
		.unwrap()
		.set_len((1 << 30) + 1)
		.unwrap();
	run(root, &["files", "manifest"], b"", 1);
}

#[test]
fn empty_out_of_contract_directories_do_not_break_artifact_collection() {
	let tmp = tempfile::tempdir().unwrap();
	let root = tmp.path();
	run(root, &["files", "stage", "report.txt", "3", SHA], b"abc", 0);
	// Create empty directories whose paths violate the file contract (backslash and, on Linux, >1024 bytes).
	let bad_dir = root.join("empty\\dir");
	fs::create_dir(&bad_dir).unwrap();
	#[cfg(target_os = "linux")]
	{
		let mut deep = root.join("cache");
		for _ in 0..45 {
			deep.push("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
		}
		fs::create_dir_all(&deep).unwrap();
	}
	let manifest = run(root, &["files", "manifest"], b"", 0);
	assert_eq!(
		serde_json::from_slice::<Value>(&manifest.stdout).unwrap(),
		json!([{"id":"023344cb-d4ee-5497-ba65-7358bc61ce9a","path":"report.txt","size":3,"digest":SHA}])
	);
	// A regular file inside an out-of-contract directory must still be rejected.
	fs::write(bad_dir.join("bad.txt"), b"x").unwrap();
	run(root, &["files", "manifest"], b"", 1);
}

#[test]
fn cannot_escape_or_follow_links() {
	let tmp = tempfile::tempdir().unwrap();
	let root = tmp.path().join("work");
	fs::create_dir(&root).unwrap();
	fs::write(tmp.path().join("secret"), b"abc").unwrap();
	symlink("..", root.join("link")).unwrap();
	symlink("../secret", root.join("leaf")).unwrap();
	for path in [
		"link/secret",
		"leaf",
		"../secret",
		"/etc/passwd",
		"./file",
		"a//b",
		"a\\b",
	] {
		assert!(
			run(&root, &["files", "fetch", path, "3", SHA], b"", 1)
				.stdout
				.is_empty()
		);
	}
	run(&root, &["files", "stage", "link/new", "3", SHA], b"abc", 1);
	assert!(!tmp.path().join("new").exists());
	run(
		&root,
		&["files", "stage", "huge", "1073741825", SHA],
		b"",
		1,
	);
}

#[test]
fn single_use_loopback_callback_and_private_state() {
	let tmp = tempfile::tempdir().unwrap();
	let root = tmp.path();
	let read = ["account-sign-in", "--read-challenge"];
	let deliver = ["account-sign-in", "--deliver-callback"];
	run(root, &read, b"", 1);
	let listener = TcpListener::bind("127.0.0.1:0").unwrap();
	let port = listener.local_addr().unwrap().port();
	let dir = root.join("acp-sign-in");
	fs::create_dir(&dir).unwrap();
	let challenge = dir.join("challenge.json");
	let state = json!({
		"state": "one+two", "flow": "loopback_redirect", "harness": "codex",
		"authorization_url": "https://auth.openai.com/",
		"callback_host": "localhost", "callback_port": port, "callback_path": "/callback",
	});
	fs::write(&challenge, state.to_string()).unwrap();
	fs::set_permissions(&challenge, fs::Permissions::from_mode(0o600)).unwrap();
	let public: Value = serde_json::from_slice(&run(root, &read, b"", 0).stdout).unwrap();
	assert!(public.get("state").is_none());
	assert_eq!(public["callback_port"], port);
	let payload = |query: &str| {
		json!({"callback_url":format!("http://localhost:{port}/callback?{query}")}).to_string()
	};
	run(root, &deliver, payload("code=a&state=wrong").as_bytes(), 3);
	let server = thread::spawn(move || {
		let (mut socket, _) = listener.accept().unwrap();
		let mut reader = BufReader::new(&socket);
		let mut line = String::new();
		reader.read_line(&mut line).unwrap();
		assert_eq!(line, "GET /callback?code=a&state=one%2Btwo HTTP/1.1\r\n");
		let headers = reader
			.lines()
			.map(Result::unwrap)
			.take_while(|line| !line.is_empty())
			.collect::<Vec<_>>();
		assert!(
			headers
				.iter()
				.any(|h| h.eq_ignore_ascii_case(&format!("Host: localhost:{port}")))
		);
		socket
			.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nsecret")
			.unwrap();
	});
	let valid = payload("code=a&state=one%2Btwo");
	let response = run(root, &deliver, valid.as_bytes(), 0);
	server.join().unwrap();
	assert_eq!(response.stdout, b"{\"delivered\":true}\n");
	assert!(response.stderr.is_empty());
	assert_eq!(
		dir.join("delivered")
			.metadata()
			.unwrap()
			.permissions()
			.mode() & 0o777,
		0o600
	);
	run(root, &deliver, valid.as_bytes(), 2);
	run(root, &read, b"", 2);
	fs::remove_file(dir.join("delivered")).unwrap();
	run(root, &deliver, valid.as_bytes(), 4);
	run(root, &read, b"", 2);
}

#[test]
fn worker_timeout_cleans_state_and_redacts_output() {
	let tmp = tempfile::tempdir().unwrap();
	let payload = br#"{"job":{"request":{"operation":"authenticate"},"timeout_seconds":0,"harness":"codex"}}"#;
	let out = run(tmp.path(), &["account-sign-in"], payload, 0);
	assert_eq!(
		serde_json::from_slice::<Value>(&out.stdout).unwrap(),
		json!({"status":"failed","reason":"timed_out","records":[],"prompt_queued":false,"history_truncated":false})
	);
	assert!(!tmp.path().join("acp-sign-in").exists());
}
