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
	run_job_with_gateway(root, harness, request, None)
}

fn run_job_with_gateway(
	root: &Path,
	harness: &str,
	request: Value,
	gateway: Option<Value>,
) -> Value {
	let output = spawn_job_with_gateway(root, harness, request, gateway, false)
		.wait_with_output()
		.unwrap();
	assert!(output.status.success());
	serde_json::from_slice(&output.stdout).unwrap()
}

fn spawn_job(root: &Path, harness: &str, request: Value, stream: bool) -> Child {
	spawn_job_with_gateway(root, harness, request, None, stream)
}

fn spawn_job_with_gateway(
	root: &Path,
	harness: &str,
	request: Value,
	gateway: Option<Value>,
	stream: bool,
) -> Child {
	let mut child = Command::new(env!("CARGO_BIN_EXE_aidash-acp"))
		.args([
			root.join("adapters"),
			root.join("profile"),
			root.join("work"),
		])
		.env("HTTPS_PROXY", "http://untrusted.test:5555")
		.env("AIDASH_ACP_HTTPS_PROXY", "http://192.0.2.20:3128")
		.env("AIDASH_FIXTURE_SECRET", "supervisor-only")
		.env(
			"AIDASH_ACP_AUTH_CHALLENGE_FILE",
			root.join("challenge.json"),
		)
		.env("AIDASH_ACP_STREAM_HISTORY", if stream { "1" } else { "0" })
		.stdin(Stdio::piped())
		.stdout(Stdio::piped())
		.spawn()
		.unwrap();
	{
		let mut input = child.stdin.take().unwrap();
		let mut payload = json!({
			"harness": harness,
			"timeout_seconds": 5,
			"request": request
		});
		if let Some(gateway) = gateway {
			payload["gateway"] = gateway;
		}
		serde_json::to_writer(&mut input, &payload).unwrap();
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
assert "AIDASH_ACP_AUTH_CHALLENGE_FILE" not in os.environ
assert "AIDASH_ACP_AUTH_HARNESS" not in os.environ
assert "DISPLAY" not in os.environ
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
mode = {"id": "mode", "name": "Mode", "type": "select", "currentValue": "default", "options": []}
reply(session, {"sessionId": "slides", "configOptions": [mode]})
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
mode = {"id": "mode", "name": "Mode", "type": "select", "currentValue": "default", "options": []}
for method, result in [
    ("initialize", {"protocolVersion": 1}),
    ("session/new", {"sessionId": "slides", "configOptions": [mode]}),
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
    {"id": "oauth-personal", "name": "Log in with Google"},
]
print(json.dumps({"jsonrpc": "2.0", "id": initial["id"], "result": {
    "protocolVersion": 1, "authMethods": options,
}}), flush=True)
for line in sys.stdin:
    assert method in ("chat-gpt", "oauth-personal")
    browser = Path(os.environ["BROWSER"])
    assert browser.parts[-3:] == ("adapters", "login", "xdg-open")
    assert os.environ["PATH"].split(os.pathsep)[0] == str(browser.parent)
    assert os.environ["AIDASH_ACP_AUTH_CHALLENGE_FILE"].endswith("/challenge.json")
    assert os.environ["AIDASH_ACP_AUTH_HARNESS"] == ("codex" if method == "chat-gpt" else "antigravity")
    if method == "oauth-personal":
        assert os.environ["DISPLAY"] == ":99"
    else:
        assert "DISPLAY" not in os.environ
    request = json.loads(line)
    assert request["method"] == "authenticate"
    assert request["params"] == {"methodId": method}
    print(json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": {}}), flush=True)
"#;
	fs::write(root.path().join("adapters/vendor.py"), agent).unwrap();
	for (program, method) in [
		("codex-acp", "chat-gpt"),
		("agy", "oauth-personal"),
		("claude-agent-acp", "terminal"),
	] {
		let script = if program == "claude-agent-acp" {
			format!(
				"#!/bin/sh\nif [ \"$1\" = \"--cli\" ]; then\n  exec python3 -c 'import os, sys; from pathlib import Path; assert sys.argv[1:] == [\"--cli\", \"auth\", \"login\", \"--claudeai\"]; assert not os.isatty(0); assert os.environ[\"AIDASH_ACP_AUTH_HARNESS\"] == \"claude_code\"; assert os.environ[\"AIDASH_ACP_AUTH_CHALLENGE_FILE\"].endswith(\"/challenge.json\"); assert Path(os.environ[\"BROWSER\"]).parts[-3:] == (\"adapters\", \"login\", \"xdg-open\"); assert \"DISPLAY\" not in os.environ; Path(os.environ[\"HOME\"], \"signed-in\").write_text(\"fixture\")' \"$@\"\nfi\nexec python3 \"$(dirname \"$0\")/vendor.py\" {method}\n"
			)
		} else {
			format!("#!/bin/sh\nexec python3 \"$(dirname \"$0\")/vendor.py\" {method}\n")
		};
		fixture(&root.path().join("adapters").join(program), &script);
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
	assert_eq!(result["status"], "authenticated");
	assert_eq!(result["records"], json!([]));
	assert_eq!(result["prompt_queued"], false);
	assert_eq!(
		fs::read_to_string(root.path().join("profile/signed-in")).unwrap(),
		"fixture"
	);
	for harness in ["codex", "antigravity"] {
		let result = run_job(root.path(), harness, json!({"operation":"authenticate"}));
		assert_eq!(result["status"], "authenticated");
		assert_eq!(result["records"], json!([]));
		assert_eq!(result["prompt_queued"], false);
	}
}

#[test]
fn every_harness_reaches_its_model_through_the_gateway() {
	let token = "secret-gateway-token";
	for (harness, program, provider, checks) in [
		(
			"claude_code",
			"claude-agent-acp",
			"anthropic/op-123",
			r#"
mode = "default"
assert sys.argv[1:] == ["--hide-claude-auth"]
assert os.environ["ANTHROPIC_BASE_URL"] == base
assert os.environ["ANTHROPIC_CUSTOM_HEADERS"] == f"x-aidash-external-agent-gateway: {token}"
"#,
		),
		(
			"codex",
			"codex-acp",
			"openai/op-123/v1",
			r#"
mode = "workspace-write"
assert sys.argv[1:] == []
assert os.environ["OPENAI_BASE_URL"] == base
assert os.environ["OPENAI_API_KEY"] == token
"#,
		),
		(
			"antigravity",
			"agy",
			"google/op-123",
			r#"
mode = "default"
assert sys.argv[1:] == ["acp"]
assert os.environ["AGY_ACP_ENABLE_GATEWAY_AUTH"] == "1"
assert os.environ["GOOGLE_GEMINI_BASE_URL"] == base
assert os.environ["GEMINI_API_BASE_URL"] == base
assert "GEMINI_API_KEY" not in os.environ
"#,
		),
	] {
		let root = tempfile::tempdir().unwrap();
		for dir in ["adapters", "profile", "work"] {
			fs::create_dir(root.path().join(dir)).unwrap();
		}
		let base = format!("http://10.96.0.90:8950/v3/external-agent-gateway/{provider}");
		fixture(
			&root.path().join("adapters").join(program),
			&format!(
				r#"#!/usr/bin/env python3
import json, os, sys

base, token = "{base}", "{token}"
{checks}
assert os.environ["NO_PROXY"] == "localhost,127.0.0.1,::1,10.96.0.90"

def answer(method, result):
    request = json.loads(input())
    assert request["method"] == method, request
    print(json.dumps({{"jsonrpc": "2.0", "id": request["id"], "result": result}}), flush=True)
    return request["params"]

initialize = answer("initialize", {{"protocolVersion": 1}})
assert initialize["clientCapabilities"]["auth"]["_meta"] == {{"gateway": True}}
headers = {{"x-aidash-external-agent-gateway": token}}
assert answer("authenticate", {{}}) == {{
    "methodId": "gateway", "_meta": {{"gateway": {{"baseUrl": base, "headers": headers}}}},
}}
def options(current):
    choices = [{{"value": value, "name": value}} for value in ("auto", mode)]
    return [{{"id": "mode", "name": "Mode", "type": "select", "currentValue": current, "options": choices}}]

answer("session/new", {{"sessionId": "gw-session", "configOptions": options("auto")}})
chosen = answer("session/set_config_option", {{"configOptions": options(mode)}})
assert (chosen["configId"], chosen["value"]) == ("mode", mode), chosen
answer("session/prompt", {{"stopReason": "end_turn"}})
sys.stdin.read()
"#
			),
		);
		let gateway = json!({
			"base_url": base,
			"headers": {"x-aidash-external-agent-gateway": token},
		});
		let result = run_job_with_gateway(
			root.path(),
			harness,
			json!({"operation": "prompt", "text": "Draft slides"}),
			Some(gateway.clone()),
		);
		assert_eq!(result["reason"], "end_turn", "{harness}");
		assert_eq!(result["session"], "gw-session");
		assert_eq!(result["prompt_queued"], true);
		assert_eq!(result["records"].as_array().unwrap().len(), 2);
		let serialized = result.to_string();
		assert!(!serialized.contains(token));
		assert!(!serialized.contains("x-aidash-external-agent-gateway"));

		// The gateway replaces the person's account, so there is no sign-in.
		let sign_in = run_job_with_gateway(
			root.path(),
			harness,
			json!({"operation": "authenticate"}),
			Some(gateway),
		);
		assert_eq!(sign_in["status"], "failed", "{harness}");
		assert_eq!(sign_in["reason"], "authentication_unavailable");
	}
}

#[test]
fn gateway_config_debug_redacts_header_values() {
	let config = aidash_acp::GatewayConfig {
		base_url: "http://10.96.0.90:8950/v3/external-agent-gateway/op-1".into(),
		headers: std::collections::BTreeMap::from([(
			"x-aidash-external-agent-gateway".into(),
			"top-secret-token".into(),
		)]),
	};
	let debug = format!("{config:?}");
	assert!(debug.contains("x-aidash-external-agent-gateway"));
	assert!(debug.contains("<redacted>"));
	assert!(!debug.contains("top-secret-token"));
}

#[test]
fn session_dir_moves_only_xdg_state_and_reply_preserves_structured_failures() {
	let root = tempfile::tempdir().unwrap();
	for dir in ["adapters", "profile", "work", "session"] {
		fs::create_dir(root.path().join(dir)).unwrap();
	}
	fixture(
		&root.path().join("adapters/codex-acp"),
		r#"#!/usr/bin/env python3
import json, os
from pathlib import Path

assert Path(os.environ["HOME"]).name == "profile"
assert "AIDASH_ACP_SESSION_DIR" not in os.environ
state = Path(os.environ["XDG_STATE_HOME"])
cache = Path(os.environ["XDG_CACHE_HOME"])
assert state.name == "state" and state.parent.name in ("session", ".acp-session") and state.is_dir()
assert cache.name == "cache" and cache.parent.name in ("session", ".acp-session") and cache.is_dir()
assert not (Path(os.environ["HOME"]) / "state").exists()

init = json.loads(input())
print(json.dumps({"jsonrpc": "2.0", "id": init["id"], "result": {"protocolVersion": 1}}), flush=True)
sess = json.loads(input())
mode = {"id": "mode", "name": "Mode", "type": "select", "currentValue": "workspace-write", "options": []}
print(json.dumps({"jsonrpc": "2.0", "id": sess["id"], "result": {"sessionId": "s1", "configOptions": [mode]}}), flush=True)
prompt = json.loads(input())
error_data = json.loads(Path(sess["params"]["cwd"], "error.json").read_text())
print(json.dumps({"jsonrpc": "2.0", "id": prompt["id"], "error": error_data}), flush=True)
input()
"#,
	);
	let run_with_session = |session_dir: &Path, error: Value| -> (bool, Value) {
		fs::write(
			root.path().join("work/error.json"),
			serde_json::to_vec(&error).unwrap(),
		)
		.unwrap();
		let mut child = Command::new(env!("CARGO_BIN_EXE_aidash-acp"))
			.args([
				root.path().join("adapters"),
				root.path().join("profile"),
				root.path().join("work"),
			])
			.env("AIDASH_ACP_SESSION_DIR", session_dir)
			.stdin(Stdio::piped())
			.stdout(Stdio::piped())
			.stderr(Stdio::piped())
			.spawn()
			.unwrap();
		{
			let mut input = child.stdin.take().unwrap();
			serde_json::to_writer(
				&mut input,
				&json!({
					"harness": "codex",
					"timeout_seconds": 5,
					"request": {"operation": "prompt", "text": "Hello"}
				}),
			)
			.unwrap();
			input.flush().unwrap();
		}
		let output = child.wait_with_output().unwrap();
		if output.status.success() {
			(true, serde_json::from_slice(&output.stdout).unwrap())
		} else {
			(false, Value::Null)
		}
	};

	let (ok, rate_limited) = run_with_session(
		&root.path().join("session"),
		json!({"code": -32603, "message": "429", "data": {"reason": "rate_limited", "retryAfterSecs": 30}}),
	);
	assert!(ok);
	assert_eq!(rate_limited["status"], "failed");
	assert_eq!(rate_limited["reason"], "rate_limited");
	assert_eq!(rate_limited["retry_after_secs"], 30);
	assert_eq!(rate_limited["prompt_queued"], true);

	let (ok, rejected) = run_with_session(
		&root.path().join("session"),
		json!({"code": -32000, "message": "bad key", "data": {"reason": "api_key_rejected"}}),
	);
	assert!(ok);
	assert_eq!(rejected["status"], "failed");
	assert_eq!(rejected["reason"], "api_key_rejected");

	let (ok, unknown) = run_with_session(
		&root.path().join("session"),
		json!({"code": -32603, "message": "vendor", "data": {"reason": "custom_vendor_throttle", "resetsAtUnix": 1900000000, "retryAfterSecs": 15}}),
	);
	assert!(ok);
	assert_eq!(unknown["status"], "failed");
	assert_eq!(unknown["reason"], "custom_vendor_throttle");
	assert_eq!(unknown["resets_at_unix"], 1_900_000_000);
	assert_eq!(unknown["retry_after_secs"], 15);

	// Session dir overlapping profile must be rejected.
	let profile_sub = root.path().join("profile/sub");
	fs::create_dir(&profile_sub).unwrap();
	let (ok, _) = run_with_session(&profile_sub, json!({"code": -32603, "message": "x"}));
	assert!(!ok);

	// Session dir inside /work is accepted when explicitly chosen.
	let work_session = root.path().join("work/.acp-session");
	fs::create_dir(&work_session).unwrap();
	let (ok, inside_work) = run_with_session(
		&work_session,
		json!({"code": -32603, "message": "429", "data": {"reason": "rate_limited", "retryAfterSecs": 5}}),
	);
	assert!(ok);
	assert_eq!(inside_work["reason"], "rate_limited");
	assert_eq!(inside_work["retry_after_secs"], 5);
	assert!(work_session.join("state").is_dir());
	assert!(work_session.join("cache").is_dir());
}
