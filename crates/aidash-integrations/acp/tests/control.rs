#![cfg(all(feature = "process", unix))]

use flate2::{Compression, read::GzDecoder, write::GzEncoder};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
	collections::HashMap,
	fs,
	io::Read,
	os::unix::fs::PermissionsExt,
	process::Command,
	sync::{Arc, Mutex},
};
use tokio::{
	io::{AsyncReadExt, AsyncWriteExt},
	net::TcpListener,
};
use uuid::Uuid;

fn make_tar_gz(files: &[(&str, &[u8])]) -> Vec<u8> {
	let encoder = GzEncoder::new(Vec::new(), Compression::fast());
	let mut builder = tar::Builder::new(encoder);
	for (path, data) in files {
		let mut header = tar::Header::new_gnu();
		header.set_entry_type(tar::EntryType::Regular);
		header.set_size(data.len() as u64);
		header.set_mode(0o600);
		header.set_mtime(0);
		header.set_cksum();
		builder.append_data(&mut header, path, *data).unwrap();
	}
	builder.into_inner().unwrap().finish().unwrap()
}

fn read_tar_gz(bytes: &[u8]) -> HashMap<String, Vec<u8>> {
	let decoder = GzDecoder::new(bytes);
	let mut archive = tar::Archive::new(decoder);
	let mut out = HashMap::new();
	for entry in archive.entries().unwrap() {
		let mut entry = entry.unwrap();
		if entry.header().entry_type().is_file() {
			let path = entry.path().unwrap().to_string_lossy().into_owned();
			let mut buf = Vec::new();
			entry.read_to_end(&mut buf).unwrap();
			out.insert(path, buf);
		}
	}
	out
}

#[derive(Default)]
struct MockControlState {
	profile_uploaded: Option<Vec<u8>>,
	session_uploaded: Option<Vec<u8>>,
	outputs_uploaded: HashMap<String, Vec<u8>>,
	history_batches: Vec<Value>,
	permissions_asked: Vec<(String, Value)>,
	completed: Option<Value>,
}

async fn read_http_request(
	stream: &mut tokio::net::TcpStream,
) -> (String, String, HashMap<String, String>, Vec<u8>) {
	let mut raw = Vec::new();
	let header_end = loop {
		let mut buf = [0u8; 4096];
		let n = stream.read(&mut buf).await.unwrap();
		assert!(n > 0, "unexpected EOF reading request");
		raw.extend_from_slice(&buf[..n]);
		if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
			break pos;
		}
	};
	let head = String::from_utf8_lossy(&raw[..header_end]).into_owned();
	let mut lines = head.lines();
	let first = lines.next().unwrap();
	let mut parts = first.split_whitespace();
	let method = parts.next().unwrap().to_owned();
	let path = parts.next().unwrap().to_owned();
	let mut headers = HashMap::new();
	for line in lines {
		if let Some((k, v)) = line.split_once(':') {
			headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
		}
	}
	let content_length = headers
		.get("content-length")
		.and_then(|v| v.parse::<usize>().ok())
		.unwrap_or(0);
	let body_start = header_end + 4;
	while raw.len() < body_start + content_length {
		let mut buf = [0u8; 4096];
		let n = stream.read(&mut buf).await.unwrap();
		assert!(n > 0, "unexpected EOF reading body");
		raw.extend_from_slice(&buf[..n]);
	}
	let body = raw[body_start..body_start + content_length].to_vec();
	(method, path, headers, body)
}

async fn write_http_response(
	stream: &mut tokio::net::TcpStream,
	status: &str,
	content_type: &str,
	body: &[u8],
) {
	let head = format!(
		"HTTP/1.1 {status}\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
		body.len()
	);
	stream.write_all(head.as_bytes()).await.unwrap();
	stream.write_all(body).await.unwrap();
}

/// End-to-end verification of `aidash-acp control` (ADR 0279):
/// - authenticates with a single-Operation bearer token read from a token file
/// - unpacks `/profile`, `/session`, and admitted `/work` inputs onto emptyDirs
/// - streams captured ACP history events to `/history`
/// - resolves interactive `session/request_permission` via `/permissions/{id}`
/// - uploads changed `/work` outputs, updated `/session`, and updated `/profile`
/// - commits the final reply and output manifest to `/complete`
///
/// `/session` and `/profile` uploads are answered with `write_back`.
async fn run_direct_turn(write_back: &'static str) -> MockControlState {
	let root = tempfile::tempdir().unwrap();
	let adapters = root.path().join("adapters");
	let profile = root.path().join("profile");
	let session = root.path().join("session");
	let work = root.path().join("work");
	fs::create_dir(&adapters).unwrap();

	let adapter_path = adapters.join("agy");
	fs::write(
		&adapter_path,
		r#"#!/usr/bin/env python3
import json, os, sys
from pathlib import Path

assert sys.argv[1:] == ["acp"]
# Unpacked /profile, /session, and admitted /work input must be visible.
assert Path(os.environ["HOME"], "creds.json").read_text() == '{"token":"v1"}'
assert Path(os.environ["XDG_STATE_HOME"], "prior.txt").read_text() == "turn-1"
assert Path("input.txt").read_text() == "hello input"
# Control token must never leak to the untrusted adapter child process.
assert "AIDASH_ACP_CONTROL_TOKEN" not in os.environ
assert "AIDASH_ACP_CONTROL_TOKEN_FILE" not in os.environ

def receive(method):
    request = json.loads(input())
    assert request["method"] == method, request
    return request

def send(message):
    print(json.dumps({"jsonrpc": "2.0", **message}), flush=True)

def reply(request, result):
    send({"id": request["id"], "result": result})

reply(receive("initialize"), {
    "protocolVersion": 1,
    "agentInfo": {"name": "fixture", "version": "2.0.0"},
})
sess = receive("session/new")
reply(sess, {"sessionId": "sess-direct"})
prompt = receive("session/prompt")

# Ask for a permission and verify the HTTP control endpoint approves it.
send({
    "id": "perm-call-1",
    "method": "session/request_permission",
    "params": {
        "sessionId": "sess-direct",
        "toolCall": {
            "toolCallId": "tc-1",
            "title": "Write report",
            "kind": "edit",
            "locations": [{"path": "report.txt"}],
        },
        "options": [
            {"optionId": "allow", "name": "Allow once", "kind": "allow_once"},
            {"optionId": "reject", "name": "Reject once", "kind": "reject_once"},
        ],
    },
})
decision = json.loads(input())
assert decision["id"] == "perm-call-1"
assert decision["result"]["outcome"]["optionId"] == "allow"

# Update /work output, /session state, and /profile credential bundle.
Path("report.txt").write_text("final report")
Path(os.environ["XDG_STATE_HOME"], "turn2.txt").write_text("turn-2")
Path(os.environ["HOME"], "creds.json").write_text('{"token":"v2"}')

send({
    "method": "session/update",
    "params": {
        "sessionId": "sess-direct",
        "update": {
            "sessionUpdate": "agent_message_chunk",
            "content": {"type": "text", "text": "Report written."},
        },
    },
})
reply(prompt, {"stopReason": "end_turn"})
sys.stdin.read()
"#,
	)
	.unwrap();
	fs::set_permissions(&adapter_path, fs::Permissions::from_mode(0o700)).unwrap();

	let input_bytes = b"hello input".to_vec();
	let input_id = Uuid::new_v4();
	let input_digest = format!("{:x}", Sha256::digest(&input_bytes));
	let initial_profile = make_tar_gz(&[("creds.json", br#"{"token":"v1"}"#)]);
	let initial_session = make_tar_gz(&[("state/prior.txt", b"turn-1")]);
	let token = "aidash-acp-op-v1.test-single-op-token";
	let token_file = root.path().join("token");
	fs::write(&token_file, token).unwrap();

	let state = Arc::new(Mutex::new(MockControlState::default()));
	let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
	let addr = listener.local_addr().unwrap();
	let server_state = Arc::clone(&state);
	let expected_auth = format!("Bearer {token}");
	let input_path = format!("/internal/acp/v1/jobs/op1/inputs/{input_id}");
	let server = tokio::spawn(async move {
		loop {
			let Ok((mut stream, _)) = listener.accept().await else {
				break;
			};
			let state = Arc::clone(&server_state);
			let expected_auth = expected_auth.clone();
			let initial_profile = initial_profile.clone();
			let initial_session = initial_session.clone();
			let input_bytes = input_bytes.clone();
			let input_digest = input_digest.clone();
			let input_path = input_path.clone();
			tokio::spawn(async move {
				let (method, path, headers, body) = read_http_request(&mut stream).await;
				if headers.get("authorization").map(String::as_str) != Some(expected_auth.as_str())
				{
					write_http_response(&mut stream, "401 Unauthorized", "application/json", b"{}")
						.await;
					return;
				}
				match (method.as_str(), path.as_str()) {
					("GET", "/internal/acp/v1/jobs/op1/manifest") => {
						let payload = json!({
							"job": {
								"harness": "antigravity",
								"timeout_seconds": 60,
								"permission_wait_seconds": 30,
								"request": {"operation": "prompt", "text": "Write report", "model": null}
							},
							"files": [{
								"id": input_id,
								"path": "input.txt",
								"size": input_bytes.len(),
								"digest": input_digest,
							}],
							"has_profile": true,
							"has_session": true,
							"profile_writable": true,
							"session_writable": true,
						})
						.to_string();
						write_http_response(
							&mut stream,
							"200 OK",
							"application/json",
							payload.as_bytes(),
						)
						.await;
					}
					("GET", "/internal/acp/v1/jobs/op1/profile") => {
						write_http_response(
							&mut stream,
							"200 OK",
							"application/gzip",
							&initial_profile,
						)
						.await;
					}
					("PUT", "/internal/acp/v1/jobs/op1/profile") => {
						state.lock().unwrap().profile_uploaded = Some(body);
						write_http_response(&mut stream, write_back, "application/json", b"{}")
							.await;
					}
					("GET", "/internal/acp/v1/jobs/op1/session") => {
						write_http_response(
							&mut stream,
							"200 OK",
							"application/gzip",
							&initial_session,
						)
						.await;
					}
					("PUT", "/internal/acp/v1/jobs/op1/session") => {
						state.lock().unwrap().session_uploaded = Some(body);
						write_http_response(&mut stream, write_back, "application/json", b"{}")
							.await;
					}
					("GET", p) if p == input_path => {
						write_http_response(
							&mut stream,
							"200 OK",
							"application/octet-stream",
							&input_bytes,
						)
						.await;
					}
					("PUT", p) if p.starts_with("/internal/acp/v1/jobs/op1/outputs/") => {
						let file_id = p.rsplit('/').next().unwrap().to_owned();
						state.lock().unwrap().outputs_uploaded.insert(file_id, body);
						write_http_response(&mut stream, "200 OK", "application/json", b"{}").await;
					}
					("POST", "/internal/acp/v1/jobs/op1/history") => {
						let parsed: Value = serde_json::from_slice(&body).unwrap();
						state.lock().unwrap().history_batches.push(parsed);
						write_http_response(&mut stream, "200 OK", "application/json", b"{}").await;
					}
					("POST", p) if p.starts_with("/internal/acp/v1/jobs/op1/permissions/") => {
						let perm_id = p.rsplit('/').next().unwrap().to_owned();
						let parsed: Value = serde_json::from_slice(&body).unwrap();
						state
							.lock()
							.unwrap()
							.permissions_asked
							.push((perm_id, parsed));
						let reply = json!({"answer": "allow_once"}).to_string();
						write_http_response(
							&mut stream,
							"200 OK",
							"application/json",
							reply.as_bytes(),
						)
						.await;
					}
					("POST", "/internal/acp/v1/jobs/op1/complete") => {
						let parsed: Value = serde_json::from_slice(&body).unwrap();
						state.lock().unwrap().completed = Some(parsed);
						write_http_response(&mut stream, "200 OK", "application/json", b"{}").await;
					}
					(m, p) => {
						panic!("unexpected control request: {m} {p}");
					}
				}
			});
		}
	});

	let control_url = format!("http://{addr}/internal/acp/v1/jobs/op1");
	let adapters_c = adapters.clone();
	let profile_c = profile.clone();
	let session_c = session.clone();
	let work_c = work.clone();
	let token_file_c = token_file.clone();
	let output = tokio::task::spawn_blocking(move || {
		Command::new(env!("CARGO_BIN_EXE_aidash-acp"))
			.arg("control")
			.env("AIDASH_ACP_CONTROL_URL", &control_url)
			.env("AIDASH_ACP_CONTROL_TOKEN_FILE", &token_file_c)
			.env("AIDASH_ACP_ADAPTERS_DIR", &adapters_c)
			.env("AIDASH_ACP_PROFILE_DIR", &profile_c)
			.env("AIDASH_ACP_SESSION_DIR", &session_c)
			.env("AIDASH_ACP_WORK_DIR", &work_c)
			.output()
			.unwrap()
	})
	.await
	.unwrap();
	server.abort();

	assert!(
		output.status.success(),
		"aidash-acp control failed:\nstdout: {}\nstderr: {}",
		String::from_utf8_lossy(&output.stdout),
		String::from_utf8_lossy(&output.stderr)
	);

	let mut state = state.lock().unwrap();
	std::mem::take(&mut *state)
}

#[tokio::test]
async fn direct_control_mode_runs_full_turn_over_http() {
	let state = run_direct_turn("200 OK").await;
	let completed = state.completed.as_ref().expect("complete was committed");
	assert_eq!(completed["reply"]["status"], "stopped");
	assert_eq!(completed["reply"]["reason"], "end_turn");
	assert_eq!(completed["reply"]["session"], "sess-direct");
	assert_eq!(completed["artifacts_state"], "collected");
	assert!(completed["write_back_failed"].is_null());
	let artifacts = completed["artifacts"].as_array().unwrap();
	assert_eq!(artifacts.len(), 1);
	assert_eq!(artifacts[0]["path"], "report.txt");
	let report_id = artifacts[0]["id"].as_str().unwrap();
	assert_eq!(
		state.outputs_uploaded.get(report_id).map(Vec::as_slice),
		Some(&b"final report"[..])
	);
	assert_eq!(state.permissions_asked.len(), 1);
	assert_eq!(state.permissions_asked[0].1["kind"], "edit");
	assert!(!state.history_batches.is_empty());

	let uploaded_session = read_tar_gz(state.session_uploaded.as_ref().unwrap());
	assert_eq!(
		uploaded_session.get("state/turn2.txt").map(Vec::as_slice),
		Some(&b"turn-2"[..])
	);
	let uploaded_profile = read_tar_gz(state.profile_uploaded.as_ref().unwrap());
	assert_eq!(
		uploaded_profile.get("creds.json").map(Vec::as_slice),
		Some(&br#"{"token":"v2"}"#[..])
	);
}

#[tokio::test]
async fn a_failed_write_back_keeps_the_answer_and_its_files() {
	let state = run_direct_turn("400 Bad Request").await;
	let completed = state.completed.as_ref().expect("complete was committed");
	assert_eq!(completed["reply"]["reason"], "end_turn");
	assert_eq!(completed["artifacts_state"], "collected");
	assert_eq!(completed["artifacts"][0]["path"], "report.txt");
	assert_eq!(
		completed["write_back_failed"],
		json!(["session", "profile"])
	);
}
