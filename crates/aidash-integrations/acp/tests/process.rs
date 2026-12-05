#![cfg(all(feature = "process", unix))]

use std::{
	fs,
	io::{BufRead, BufReader, Write},
	os::unix::fs::PermissionsExt,
	path::Path,
	process::{Child, Command, Stdio},
};

use serde_json::{Value, json};

fn fixture(path: &Path, content: &str) {
	fs::write(path, content).unwrap();
	fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

fn run(root: &Path, harness: &str) -> Value {
	run_job(
		root,
		harness,
		json!({"operation":"prompt", "text":"Draft slides"}),
	)
}

fn run_job(root: &Path, harness: &str, request: Value) -> Value {
	let output = spawn_job(root, harness, request, false)
		.wait_with_output()
		.unwrap();
	assert!(output.status.success());
	serde_json::from_slice(&output.stdout).unwrap()
}

fn spawn_job(root: &Path, harness: &str, request: Value, stream: bool) -> Child {
	let mut child = Command::new(env!("CARGO_BIN_EXE_aidash-acp"))
		.args([
			root.join("adapters"),
			root.join("profile"),
			root.join("work"),
		])
		.env("HTTPS_PROXY", "http://untrusted.test:5555")
		.env("AIDASH_ACP_HTTPS_PROXY", "http://192.0.2.20:3128")
		.env("AIDASH_FIXTURE_SECRET", "supervisor-only")
		.env("AIDASH_ACP_AUTH_BROWSER_PORT", "41234")
		.env("AIDASH_ACP_STREAM_HISTORY", if stream { "1" } else { "0" })
		.stdin(Stdio::piped())
		.stdout(Stdio::piped())
		.spawn()
		.unwrap();
	{
		let mut input = child.stdin.take().unwrap();
		serde_json::to_writer(
			&mut input,
			&json!({
				"harness": harness,
				"timeout_seconds": 5,
				"request": request
			}),
		)
		.unwrap();
		input.flush().unwrap();
	}
	child
}

#[test]
fn supervised_process_receives_only_its_profile_and_returns_scoped_history() {
	let root = tempfile::tempdir().unwrap();
	for dir in ["adapters", "profile", "work"] {
		fs::create_dir(root.path().join(dir)).unwrap();
	}
	fs::write(root.path().join("profile/signed-in"), "").unwrap();
	fixture(
		&root.path().join("adapters/agy"),
		r#"#!/usr/bin/env python3
import json, os, sys, time
from pathlib import Path

assert sys.argv[1:] == ["acp"]
assert Path.cwd().name == "work"
assert Path(os.environ["HOME"], "signed-in").is_file()
assert "AIDASH_FIXTURE_SECRET" not in os.environ
assert "AIDASH_ACP_AUTH_BROWSER_PORT" not in os.environ
assert "BROWSER" not in os.environ
assert os.environ["HTTPS_PROXY"] == "http://192.0.2.20:3128"
assert os.environ["NO_PROXY"] == "localhost,127.0.0.1,::1"
assert "AIDASH_ACP_HTTPS_PROXY" not in os.environ
assert "AIDASH_ACP_STREAM_HISTORY" not in os.environ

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
    "agentInfo": {"name": "fixture", "version": "1.2.3"},
})
session = receive("session/new")
assert Path(session["params"]["cwd"]).resolve() == Path.cwd()
reply(session, {"sessionId": "slides"})
prompt = receive("session/prompt")
assert prompt["params"]["prompt"] == [{"type": "text", "text": "Draft slides"}]
send({"method": "session/update", "params": {
    "sessionId": "slides", "update": {
        "sessionUpdate": "agent_message_chunk",
        "content": {"type": "text", "text": "Draft ready."},
    }
}})
while not Path("finish-turn").exists():
    time.sleep(0.01)
reply(prompt, {"stopReason": "end_turn"})
sys.stdin.read()
"#,
	);
	let mut child = spawn_job(
		root.path(),
		"antigravity",
		json!({"operation":"prompt", "text":"Draft slides"}),
		true,
	);
	let mut frames = BufReader::new(child.stdout.take().unwrap())
		.lines()
		.map(|line| serde_json::from_str::<Value>(&line.unwrap()).unwrap());
	let queued = frames.next().unwrap();
	let message = frames.next().unwrap();
	assert_eq!(queued["payload"]["prompt"][0]["text"], "Draft slides");
	assert_eq!(message["payload"]["content"]["text"], "Draft ready.");
	fs::write(root.path().join("work/finish-turn"), "").unwrap();
	let stop = frames.next().unwrap();
	let result = frames.next().unwrap();
	assert!(frames.next().is_none());
	assert!(child.wait().unwrap().success());
	assert_eq!(result["records"], json!([queued, message, stop]));
	assert_eq!(result["status"], "stopped");
	assert_eq!(result["reason"], "end_turn");
	assert_eq!(result["prompt_queued"], true);
	assert_eq!(result["session"], "slides");
	assert_eq!(result["agent_name"], "fixture");
	assert_eq!(result["agent_version"], "1.2.3");
	assert_eq!(result["history_truncated"], false);
	assert_eq!(result["records"].as_array().unwrap().len(), 3);
	assert_eq!(
		result["records"][0]["payload"]["prompt"][0]["text"],
		"Draft slides"
	);
	assert_eq!(
		result["records"][1]["payload"]["content"]["text"],
		"Draft ready."
	);
	assert_eq!(result["records"][2]["payload"]["stopReason"], "end_turn");
}

#[test]
fn a_disconnected_replay_keeps_the_requested_session_and_captured_records() {
	let root = tempfile::tempdir().unwrap();
	for dir in ["adapters", "profile", "work"] {
		fs::create_dir(root.path().join(dir)).unwrap();
	}
	fixture(
		&root.path().join("adapters/agy"),
		r#"#!/usr/bin/env python3
import json

def send(message):
    print(json.dumps({"jsonrpc": "2.0", **message}), flush=True)

initialize = json.loads(input())
assert initialize["method"] == "initialize"
send({"id": initialize["id"], "result": {
    "protocolVersion": 1, "agentCapabilities": {"loadSession": True}
}})
load = json.loads(input())
assert load["method"] == "session/load"
assert load["params"]["sessionId"] == "prior"
send({"method": "session/update", "params": {
    "sessionId": "prior", "update": {
        "sessionUpdate": "agent_message_chunk",
        "content": {"type": "text", "text": "Saved reply."},
    }
}})
"#,
	);
	let result = run_job(
		root.path(),
		"antigravity",
		json!({"operation":"recover_history","session":"prior"}),
	);
	assert_eq!(result["status"], "failed");
	assert_eq!(result["reason"], "disconnected");
	assert_eq!(result["session"], "prior");
	assert_eq!(result["prompt_queued"], false);
	assert_eq!(result["history_truncated"], true);
	assert_eq!(result["records"][0]["source"], "replayed");
	assert_eq!(
		result["records"][0]["payload"]["content"]["text"],
		"Saved reply."
	);
}

#[test]
fn authentication_required_returns_before_queuing_a_prompt() {
	let root = tempfile::tempdir().unwrap();
	for dir in ["adapters", "profile", "work"] {
		fs::create_dir(root.path().join(dir)).unwrap();
	}
	fixture(
		&root.path().join("adapters/codex-acp"),
		r#"#!/usr/bin/env python3
import json

request = json.loads(input())
assert request["method"] == "initialize"
print(json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": {"protocolVersion": 1}}), flush=True)
request = json.loads(input())
assert request["method"] == "session/new"
print(json.dumps({"jsonrpc": "2.0", "id": request["id"], "error": {"code": -32000, "message": "Authentication required"}}), flush=True)
"#,
	);
	let result = run(root.path(), "codex");
	assert_eq!(result["status"], "failed");
	assert_eq!(result["reason"], "authentication_required");
	assert_eq!(result["prompt_queued"], false);
	assert_eq!(result["records"], json!([]));
}

#[test]
fn claude_checks_the_native_profile_before_queuing_a_prompt() {
	let root = tempfile::tempdir().unwrap();
	for dir in ["adapters", "profile", "work"] {
		fs::create_dir(root.path().join(dir)).unwrap();
	}
	fixture(
		&root.path().join("adapters/claude-agent-acp"),
		r#"#!/usr/bin/env python3
import json, os, sys
from pathlib import Path

assert "AIDASH_FIXTURE_SECRET" not in os.environ
signed_in = Path(os.environ["HOME"], "signed-in").is_file()
if sys.argv[1:]:
    assert sys.argv[1:] == ["--cli", "auth", "status", "--json"]
    assert Path.cwd().name == "profile"
    print(json.dumps({"loggedIn": signed_in, "account": "sensitive"}))
    sys.exit(0 if signed_in else 1)

assert signed_in and Path.cwd().name == "work"
for method, result in [
    ("initialize", {"protocolVersion": 1}),
    ("session/new", {"sessionId": "slides"}),
    ("session/prompt", {"stopReason": "end_turn"}),
]:
    request = json.loads(input())
    assert request["method"] == method
    print(json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": result}), flush=True)
sys.stdin.read()
"#,
	);
	let result = run(root.path(), "claude_code");
	assert_eq!(result["status"], "failed");
	assert_eq!(result["reason"], "authentication_required");
	assert_eq!(result["prompt_queued"], false);
	assert_eq!(result["records"], json!([]));
	assert!(!result.to_string().contains("sensitive"));

	fs::write(root.path().join("profile/signed-in"), "").unwrap();
	let result = run(root.path(), "claude_code");
	assert_eq!(result["status"], "stopped");
	assert_eq!(result["reason"], "end_turn");
	assert_eq!(result["prompt_queued"], true);
	assert_eq!(result["records"].as_array().unwrap().len(), 2);
	assert!(!result.to_string().contains("sensitive"));
}

#[test]
fn account_login_uses_only_the_vendor_subscription_method() {
	let root = tempfile::tempdir().unwrap();
	for dir in ["adapters", "profile", "work"] {
		fs::create_dir(root.path().join(dir)).unwrap();
	}
	let agent = r#"#!/usr/bin/env python3
import json, os, sys
from pathlib import Path

initial = json.loads(input())
assert initial["params"]["clientCapabilities"]["auth"]["terminal"]
method = sys.argv[1]
options = [
    {"id": "api-key", "name": "API key"},
    {"id": "chat-gpt", "name": "ChatGPT"},
    {"id": "claude-ai-login", "type": "terminal", "name": "Claude Subscription",
     "args": ["--cli", "auth", "login", "--claudeai"],
     "env": {"DO_NOT_RECORD": "sensitive"}},
]
print(json.dumps({"jsonrpc": "2.0", "id": initial["id"], "result": {
    "protocolVersion": 1, "authMethods": options,
}}), flush=True)
for line in sys.stdin:
    assert method == "chat-gpt"
    browser = Path(os.environ["BROWSER"])
    assert browser.parts[-3:] == ("adapters", "login", "xdg-open")
    assert os.environ["PATH"].split(os.pathsep)[0] == str(browser.parent)
    assert os.environ["AIDASH_ACP_AUTH_BROWSER_PORT"] == "41234"
    request = json.loads(line)
    assert request["method"] == "authenticate"
    assert request["params"] == {"methodId": method}
    print(json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": {}}), flush=True)
"#;
	fs::write(root.path().join("adapters/vendor.py"), agent).unwrap();
	for (program, method) in [("codex-acp", "chat-gpt"), ("claude-agent-acp", "terminal")] {
		fixture(
			&root.path().join("adapters").join(program),
			&format!("#!/bin/sh\nexec python3 \"$(dirname \"$0\")/vendor.py\" {method}\n"),
		);
	}
	let inspect = run_job(
		root.path(),
		"claude_code",
		json!({"operation":"inspect_authentication"}),
	);
	assert_eq!(inspect["status"], "authentication_inspected");
	assert_eq!(
		inspect["authentication_methods"][2],
		json!({"id":"claude-ai-login","flow":"terminal"})
	);
	assert!(!inspect.to_string().contains("sensitive"));
	let result = run_job(
		root.path(),
		"claude_code",
		json!({"operation":"authenticate"}),
	);
	assert_eq!(result["reason"], "interactive_authentication_required");
	assert_eq!(result["prompt_queued"], false);
	let result = run_job(root.path(), "codex", json!({"operation":"authenticate"}));
	assert_eq!(result["status"], "authenticated");
	assert_eq!(result["records"], json!([]));
	assert_eq!(result["prompt_queued"], false);
}

#[test]
fn terminal_login_uses_the_claude_subscription_command() {
	let root = tempfile::tempdir().unwrap();
	for dir in ["adapters", "profile", "work"] {
		fs::create_dir(root.path().join(dir)).unwrap();
	}
	fixture(
		&root.path().join("adapters/claude-agent-acp"),
		r#"#!/usr/bin/env python3
import os, sys
from pathlib import Path

assert sys.argv[1:] == ["--cli", "auth", "login", "--claudeai"]
assert os.isatty(0) and os.isatty(1)
assert Path(os.environ["HOME"]).name == "profile"
assert "AIDASH_FIXTURE_SECRET" not in os.environ
Path(os.environ["HOME"], "signed-in").write_text("fixture")
"#,
	);
	let status = Command::new("python3")
		.arg("-c")
		.arg(
			r#"
import os, pty, subprocess, sys

master, slave = pty.openpty()
try:
    subprocess.run(sys.argv[1:], stdin=slave, stdout=slave, timeout=5, check=True)
finally:
    os.close(slave)
    os.close(master)
"#,
		)
		.arg(env!("CARGO_BIN_EXE_aidash-acp"))
		.arg("claude-terminal-login")
		.args([
			root.path().join("adapters"),
			root.path().join("profile"),
			root.path().join("work"),
		])
		.env("AIDASH_FIXTURE_SECRET", "supervisor-only")
		.status()
		.unwrap();
	assert!(status.success());
	assert_eq!(
		fs::read_to_string(root.path().join("profile/signed-in")).unwrap(),
		"fixture"
	);
}
