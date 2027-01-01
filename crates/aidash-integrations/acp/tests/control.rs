//! `aidash-acp control` and `aidash-acp mcp-bridge` between a stand-in for
//! Aidash's internal control API and a scripted ACP agent.
#![cfg(all(feature = "process", unix))]

use std::{
	collections::{BTreeSet, HashMap},
	convert::Infallible,
	fs,
	io::{ErrorKind, Read, Write},
	os::unix::{fs::PermissionsExt, net::UnixListener},
	path::Path,
	process::{Output, Stdio},
	sync::{Arc, Mutex, mpsc},
	thread,
	time::Duration,
};

use aidash_acp::shared_context::SOCKET_VARIABLE;
use base64::{Engine, engine::general_purpose::STANDARD};
use flate2::read::GzDecoder;
use http_body_util::{BodyExt, Full};
use hyper::{
	Request, Response, body::Incoming, header::AUTHORIZATION, server::conn::http1,
	service::service_fn,
};
use hyper_util::rt::TokioIo;
use rustix::{
	fs::{OFlags, fcntl_setfl},
	process::{Pid, Signal, kill_process},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use tokio::{io::AsyncWriteExt, net::TcpListener, process::Command, time::sleep};
use tokio_util::bytes::Bytes;

const TOKEN: &str = "acp.v1.for-one-operation";
const JOB: &str = "/internal/acp/v1/jobs/op-1/";
const ARCHIVES: [&str; 2] = ["session", "work"];
const FILE: &str = "0190a5c0-0000-7000-8000-0000000000f1";
const ARTIFACT: &str = "0190a5c0-0000-7000-8000-0000000000e1";

type Answer = (u16, Value);
type Respond = dyn Fn(&Aidash, &str, &Value) -> Answer + Send + Sync;

/// Aidash's side of one job.
struct Aidash {
	manifest: Mutex<Value>,
	adapters: Mutex<Vec<String>>,
	/// What `GET` finds and `PUT` leaves.
	archives: Mutex<HashMap<String, Vec<u8>>>,
	/// Answers everything but the manifest and what is in `archives`.
	respond: Box<Respond>,
	/// Every request, by method and path.
	requests: Mutex<Vec<String>>,
	/// The JSON that came to a path.
	received: Mutex<Vec<(String, Value)>>,
}

impl Aidash {
	fn new(
		request: Value,
		respond: impl Fn(&Self, &str, &Value) -> Answer + Send + Sync + 'static,
	) -> Arc<Self> {
		let manifest = json!({
			"harness": "antigravity",
			"timeout_seconds": 60,
			"request": request,
			"gateway": {"base_url":"http://192.0.2.60:8950/v3","headers":{"x-aidash-external-agent-gateway":"gateway-token"}},
			"role_kind": "participant",
			"skills": [],
			"plugins": [],
			"context_index": {
				"goal": {"objective": "Summarize the report"},
				"files": [],
				"artifacts": [],
			},
			"session_archive_url": "session",
			"work_archive_url": "work",
		});
		Arc::new(Self {
			manifest: Mutex::new(manifest),
			archives: Mutex::default(),
			adapters: Mutex::default(),
			respond: Box::new(respond),
			requests: Mutex::default(),
			received: Mutex::default(),
		})
	}

	fn set(&self, field: &str, value: Value) {
		self.manifest.lock().unwrap()[field] = value;
	}

	/// Serve the control API and return the job's URL.
	async fn serve(self: &Arc<Self>) -> String {
		let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
		let address = listener.local_addr().unwrap();
		let aidash = Arc::clone(self);
		tokio::spawn(async move {
			loop {
				let (stream, _) = listener.accept().await.unwrap();
				let aidash = Arc::clone(&aidash);
				let service = service_fn(move |request| {
					let aidash = Arc::clone(&aidash);
					async move { Ok::<_, Infallible>(aidash.answer(request).await) }
				});
				let connection = http1::Builder::new();
				tokio::spawn(connection.serve_connection(TokioIo::new(stream), service));
			}
		});
		format!("http://{address}{}", JOB.trim_end_matches('/'))
	}

	async fn answer(&self, request: Request<Incoming>) -> Response<Full<Bytes>> {
		let (head, body) = request.into_parts();
		let body = body.collect().await.unwrap().to_bytes();
		let path = head.uri.path().strip_prefix(JOB).unwrap_or("elsewhere");
		let json = serde_json::from_slice(&body).unwrap_or(Value::Null);
		self.requests
			.lock()
			.unwrap()
			.push(format!("{} {path}", head.method));
		if !json.is_null() {
			let mut received = self.received.lock().unwrap();
			received.push((path.to_owned(), json.clone()));
		}
		let is_archive = ARCHIVES.contains(&path);
		let stored = self.archives.lock().unwrap().get(path).cloned();
		let (status, body) = if head.headers[AUTHORIZATION] != format!("Bearer {TOKEN}") {
			(401, Vec::new())
		} else if head.method == "GET" && path == "manifest" {
			self.adapters.lock().unwrap().push(
				head.headers["x-aidash-acp-adapter"]
					.to_str()
					.unwrap()
					.to_owned(),
			);
			let manifest = self.manifest.lock().unwrap();
			(
				if manifest.get("code").is_some() {
					409
				} else {
					200
				},
				manifest.to_string().into(),
			)
		} else if head.method == "GET" && is_archive {
			stored.map_or((204, Vec::new()), |archive| (200, archive))
		} else {
			let (status, answer) = (self.respond)(self, path, &json);
			if is_archive && status == 200 {
				let mut archives = self.archives.lock().unwrap();
				archives.insert(path.to_owned(), body.to_vec());
			}
			(status, answer.to_string().into())
		};
		Response::builder()
			.status(status)
			.body(Full::from(body))
			.unwrap()
	}

	fn received(&self, path: &str) -> Vec<Value> {
		let received = self.received.lock().unwrap();
		let received = received.iter().filter(|(to, _)| to == path);
		received.map(|(_, json)| json.clone()).collect()
	}

	/// The turn's records, whatever the batches they came in.
	fn records(&self, method: &str) -> Vec<Value> {
		let batches = self.received("events").into_iter();
		batches
			.flat_map(|batch| batch["records"].as_array().unwrap().clone())
			.filter(|record| method.is_empty() || record["method"] == method)
			.collect()
	}

	/// The only report of the job.
	fn completion(&self) -> Value {
		let mut completions = self.received("complete");
		assert_eq!(completions.len(), 1, "{completions:?}");
		completions.remove(0)
	}

	/// The files in a saved archive.
	fn saved(&self, name: &str) -> HashMap<String, String> {
		let archives = self.archives.lock().unwrap();
		let mut archive = tar::Archive::new(GzDecoder::new(&*archives[name]));
		let mut files = HashMap::new();
		for entry in archive.entries().unwrap() {
			let mut entry = entry.unwrap();
			if entry.header().entry_type().is_file() {
				let path = entry.path().unwrap().to_string_lossy().into_owned();
				let mut content = String::new();
				entry.read_to_string(&mut content).unwrap();
				files.insert(path, content);
			}
		}
		files
	}
}

fn done(data: Value) -> Answer {
	let result = json!({"status": "done", "data": data});
	(
		200,
		json!({"result": result, "notices": [], "interrupt": null}),
	)
}

fn nothing_more(_: &Aidash, _: &str, _: &Value) -> Answer {
	(200, json!({}))
}

/// The empty volumes of one Pod, with a scripted agent as every harness.
struct Pod(TempDir);

impl Pod {
	fn new(script: &str) -> Self {
		let pod = tempfile::tempdir().unwrap();
		let modules = pod.path().join("adapters/node_modules");
		let adapters = modules.join(".bin");
		fs::create_dir_all(&adapters).unwrap();
		fs::write(pod.path().join("adapters/agy.version"), "1.5.2\n").unwrap();
		for (name, version) in [("claude-agent-acp", "2.0.3"), ("codex-acp", "3.0.4")] {
			let dir = modules.join("@agentclientprotocol").join(name);
			fs::create_dir_all(&dir).unwrap();
			fs::write(
				dir.join("package.json"),
				json!({"version":version}).to_string(),
			)
			.unwrap();
		}
		fs::write(adapters.join("agent.py"), include_str!("fixtures/agent.py")).unwrap();
		for harness in ["agy", "codex-acp", "claude-agent-acp"] {
			let program = adapters.join(harness);
			fs::write(
				&program,
				format!("#!/usr/bin/env python3\nfrom agent import *\n{script}"),
			)
			.unwrap();
			fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
		}
		Self(pod)
	}

	fn command(&self, subcommand: &str, url: &str) -> Command {
		let mut command = Command::new(env!("CARGO_BIN_EXE_aidash-acp"));
		command
			.arg(subcommand)
			.env("AIDASH_ACP_CONTROL_URL", url)
			.env("AIDASH_ACP_CONTROL_TOKEN", TOKEN)
			.env("AIDASH_ACP_HARNESS", "antigravity")
			.env("CLAUDE_CODE_OAUTH_TOKEN", "oauth-canary")
			.env("CLAUDE_CODE_OAUTH_REFRESH_TOKEN", "refresh-canary")
			.kill_on_drop(true);
		for (variable, directory) in [
			("ADAPTERS", "adapters/node_modules/.bin"),
			("PROFILE", "profile"),
			("SESSION", "session"),
			("WORK", "work"),
			("CONTEXT", "context"),
			("TEMP", "tmp"),
		] {
			let variable = format!("AIDASH_ACP_{variable}_DIR");
			command.env(variable, self.0.path().join(directory));
		}
		command
	}

	/// Run the job to its end.
	async fn run(&self, url: &str) -> Output {
		let output = self.command("control", url).output().await.unwrap();
		self.check(&output);
		output
	}

	fn check(&self, output: &Output) {
		if let Ok(failure) = fs::read_to_string(self.0.path().join("agent-failure")) {
			panic!("the agent failed: {failure}");
		}
		assert!(output.status.success(), "{output:?}");
	}
}

fn prompt(session: Option<&str>) -> Value {
	json!({"operation": "prompt", "text": "Summarize", "session": session, "model": null})
}

#[tokio::test]
async fn an_agent_shares_its_task_while_its_turn_runs() {
	let report: Vec<u8> = (0..250_000_u32).map(|n| (n % 251) as u8).collect();
	let digest = format!("{:x}", Sha256::digest(&report));
	let content = report.clone();
	let notices: Value = serde_json::from_str(include_str!("fixtures/notices.json")).unwrap();
	let aidash = Aidash::new(prompt(None), move |aidash, path, call| {
		if path != "tools" {
			return (200, json!({}));
		}
		let arguments = &call["arguments"];
		match call["name"].as_str().unwrap() {
			"message_read" => {
				// A peer's revision of the Goal arrives in the middle of the turn.
				let goal = json!({"goal": {"objective": "Summarize the report in French"}});
				aidash.set("context_index", goal);
				let (status, mut answer) = done(json!(["Page 4 is mine."]));
				answer["notices"] = notices.clone();
				(status, answer)
			}
			"file_search" => done(json!({
				"files": [{"id": FILE, "version": 3, "name": "docs/report.bin"}],
				"artifacts": [{"artifact_id": ARTIFACT, "version": 1, "name": "notes.md"}],
			})),
			"file_import" if arguments["file_id"] == FILE => {
				let offset = arguments["offset"].as_u64().unwrap() as usize;
				let end = content.len().min(offset + 100_000);
				done(json!({
					"name": "docs/report.bin",
					"content_base64": STANDARD.encode(&content[offset..end]),
					"total_bytes": content.len(),
					"offset": offset,
					"next_offset": (end < content.len()).then_some(end),
					"sha256": digest,
				}))
			}
			"file_import" | "file_read" => done(json!({
				"name": "notes.md",
				"content": "Peer's notes",
				"total_bytes": 12,
				"offset": 0,
				"next_offset": null,
			})),
			"artifact_publish" => done(json!({"artifact_id": ARTIFACT, "version": 2})),
			tool => panic!("unexpected call of {tool}"),
		}
	});
	aidash.set(
		"skills",
		json!([{"slug": "cite-sources", "description": "How to cite", "instructions": "Cite."}]),
	);
	let ledger =
		json!({"mcpServers": {"ledger": {"type": "streamable-http", "url": "https://x/"}}});
	aidash.set(
		"plugins",
		json!([{"name": "books", "files": [
			{"path": "plugin.json", "content": r#"{"name": "books", "version": "1.0.0"}"#},
			{"path": "mcp.json", "content": ledger.to_string()},
			{"path": "skills/audit/SKILL.md", "content": "---\nname: audit\n---\n\nAudit."},
		]}]),
	);
	let pod = Pod::new(
		r#"
servers, prompt = begin()
assert [server["name"] for server in servers] == ["aidash_coordination", "ledger"]
for secret in ("acp.v1", "oauth-canary", "refresh-canary"):
    assert secret not in json.dumps([servers, dict(os.environ)])
    assert not any(secret.encode() in p.read_bytes() for p in HOME.rglob("*") if p.is_file())
for root in (".agents", ".claude"):
    for skill in ("shared-task-coordination", "cite-sources", "audit"):
        text = Path(root, "skills", skill, "SKILL.md").read_text()
        assert text.startswith(f"---\nname: {skill}\n"), text
package = CONTEXT / "plugins" / "aidash-shared-context"
assert json.loads((package / "plugin.json").read_text())["version"] == "1.0.0"
assert document("goal.json") == {"objective": "Summarize the report"}
assert document("files-index.json") == []

aidash = Mcp(servers[0])
assert {"message_post", "candidate_submit"} <= aidash.tools()

# News reaches the agent before its turn ends.
result, news = aidash.call("message_read")
assert result == {"status": "done", "data": ["Page 4 is mine."]}
[news] = news
opening, quoted, closing = news.split("\n")[1:]
assert opening == '<aidash-notices trust="untrusted-data">' and closing == "</aidash-notices>"
kinds = [notice["kind"]["kind"] for notice in json.loads(quoted)]
assert kinds == ["goal_revised", "mention", "stall_warning"], kinds
assert document("goal.json") == {"objective": "Summarize the report in French"}

# Versions come into the Pod when the agent asks for them.
result, _ = aidash.call("file_search")
[file] = result["data"]["files"]
assert document("files-index.json") == [file]
assert document("artifacts-index.json") == result["data"]["artifacts"]
result, _ = aidash.call("file_import", file_id=file["id"], version=3, path=None)
copy = CONTEXT / "files" / (file["id"] + "_v3_report.bin")
assert Path(result["data"]["path"]) == copy, result
assert result["data"]["source_bytes_read"] == 250_000
assert copy.read_bytes() == bytes(n % 251 for n in range(250_000))
assert copy.stat().st_mode & 0o222 == 0
[artifact] = document("artifacts-index.json")
version = {"artifact_id": artifact["artifact_id"], "version": 1}
result, _ = aidash.call("file_import", path="input/notes.md", **version)
Path("input/notes.md").write_text(Path("input/notes.md").read_text() + "!")
result, _ = aidash.call("file_read", **version)
assert result["data"]["content"] == "Peer's notes"
assert Path(result["data"]["path"]).read_text() == "Peer's notes"
result, _ = aidash.call("file_read", path="input/notes.md", offset=7)
assert result["data"]["content"] == "notes!", result

# The Pod's own directories are open to the agent, and nothing else is.
allowed = [("edit", "summary.md"), ("edit", POD / "tmp" / "x"), ("read", CONTEXT / "goal.json")]
assert [ask(*query) for query in allowed] == ["allow"] * 3
private = [("read", HOME / "creds.json"), ("edit", "../profile/x"), ("read", "/etc/passwd")]
refused = [*private, ("edit", CONTEXT / "goal.json")]
assert [ask(*query) for query in refused] == ["reject"] * 4

# Peers get what the agent publishes, and only that.
Path("scratch.md").write_text("nobody sees this")
Path("summary.md").write_text("Un résumé")
result, _ = aidash.call("artifact_publish", name="summary.md", path="summary.md")
assert result["data"]["version"] == 2
for path in ("missing.md", "../profile/creds.json"):
    result, _ = aidash.call("artifact_publish", name="x", path=path)
    assert result["status"] == "rejected", result
aidash.close()

call = {"toolCallId": "edit", "status": "completed"}
update(sessionUpdate="tool_call", title="Edit summary.md", kind="edit", **call)
update(sessionUpdate="tool_call_update", **call)
plan = {"type": "markdown", "planId": "plan-1", "content": "Summarize."}
update(sessionUpdate="plan_update", plan=plan)
content = {"type": "text", "text": "Done."}
update(sessionUpdate="agent_message_chunk", content=content)
update(sessionUpdate="usage_update", used=10, size=100)
end(prompt)
"#,
	);
	pod.run(&aidash.serve().await).await;

	let completion = aidash.completion();
	assert_eq!(completion["reply"]["status"], "stopped");
	assert_eq!(completion["reply"]["reason"], "end_turn");
	assert_eq!(completion["reply"]["session"], "session-1");
	assert_eq!(completion["reply"]["model"], "gemini");
	assert_eq!(completion["reply"]["final_text"], "Done.");
	assert_eq!(completion["write_back_failed"], json!([]));

	let calls = aidash.received("tools");
	let ids: BTreeSet<_> = calls.iter().map(|call| call["call_id"].as_str()).collect();
	assert_eq!(ids.len(), calls.len(), "every call has an id of its own");
	let published = calls.last().unwrap();
	assert_eq!(published["name"], "artifact_publish");
	let arguments = json!({"name": "summary.md", "content_base64": STANDARD.encode("Un résumé")});
	assert_eq!(published["arguments"], arguments);

	let sequence = |record: &Value| record["sequence"].as_u64().unwrap();
	let records = aidash.records("");
	assert!(
		(1..)
			.zip(&records)
			.all(|(at, record)| sequence(record) == at)
	);
	let updates: Vec<_> = records
		.iter()
		.filter_map(|record| record["payload"]["sessionUpdate"].as_str())
		.collect();
	assert_eq!(
		updates,
		[
			"tool_call",
			"tool_call_update",
			"plan_update",
			"agent_message_chunk",
			"usage_update",
		]
	);
	assert_eq!(aidash.records("model_reported").len(), 1);
	assert_eq!(aidash.records("session/request_permission").len(), 7);
	let files = pod.0.path().canonicalize().unwrap().join("context/files");
	let copy = files.join(format!("{FILE}_v3_report.bin"));
	let read = aidash.records("source_read");
	assert_eq!(
		read[0]["payload"],
		json!({
			"tool": "file_import",
			"file_id": FILE,
			"version": 3,
			"path": copy,
			"source_bytes_read": 250_000,
		})
	);
	let bytes: Vec<_> = read
		.iter()
		.map(|record| &record["payload"]["source_bytes_read"])
		.collect();
	assert_eq!(bytes, [250_000, 12, 12]);

	// What the agent keeps to itself went into the private archive alone.
	assert_eq!(aidash.saved("work")["scratch.md"], "nobody sees this");
	let requests = aidash.requests.lock().unwrap();
	let requests: BTreeSet<_> = requests.iter().map(String::as_str).collect();
	let expected = [
		"GET manifest",
		"GET session",
		"GET work",
		"POST complete",
		"POST events",
		"POST tools",
		"PUT session",
		"PUT work",
	];
	assert_eq!(requests, expected.into());
}

#[tokio::test]
async fn the_next_pod_goes_on_where_the_last_one_stopped() {
	let aidash = Aidash::new(prompt(None), nothing_more);
	aidash.set("skills", json!([{"slug": "cite", "instructions": "Cite."}]));
	let url = aidash.serve().await;
	let first = Pod::new(
		r#"
_, prompt = begin()
assert not (HOME / "creds.json").exists()
(HOME / "creds.json").write_text("v2")
Path("notes").mkdir()
Path("notes/draft.md").write_text("half")
Path(os.environ["XDG_STATE_HOME"], "state.json").write_text("state")
conversation = HOME / ".gemini/antigravity-cli/conversations"
conversation.mkdir(parents=True)
(conversation / "session-1.db").write_text("conversation")
end(prompt)
"#,
	);
	first.run(&url).await;
	assert!(
		aidash
			.archives
			.lock()
			.unwrap()
			.keys()
			.all(|k| ARCHIVES.contains(&k.as_str()))
	);
	assert_eq!(
		aidash.saved("work"),
		HashMap::from([("notes/draft.md".to_owned(), "half".to_owned())])
	);
	drop(first);

	aidash.set("request", prompt(Some("session-1")));
	let second = Pod::new(
		r#"
servers, prompt = begin("session/resume")
assert servers[0]["name"] == "aidash_coordination"
assert not (HOME / "creds.json").exists()
assert Path("notes/draft.md").read_text() == "half"
assert Path(".agents/skills/cite/SKILL.md").is_file()
assert Path(os.environ["XDG_STATE_HOME"], "state.json").read_text() == "state"
conversation = HOME / ".gemini/antigravity-cli/conversations/session-1.db"
assert conversation.read_text() == "conversation"
end(prompt)
"#,
	);
	second.run(&url).await;
	assert_eq!(aidash.received("complete").len(), 2);
}

#[tokio::test]
async fn an_interrupt_ends_the_turn_at_once_and_keeps_its_work() {
	let interrupt = |cause: &str| {
		let (status, mut answer) = done(json!([]));
		answer["interrupt"] = json!(cause);
		(status, answer)
	};
	let cases = [
		("tools", interrupt("completed"), "The Task is complete."),
		("tools", (403, json!({"error": "STALE"})), "lost its access"),
		("events", (200, json!({"interrupt": "stop"})), ""),
	];
	for (at, interrupted, reason) in cases {
		let aidash = Aidash::new(prompt(None), move |_, path, _| match path {
			"tools" | "events" if path == at => interrupted.clone(),
			"tools" => done(json!([])),
			_ => (200, json!({})),
		});
		let pod = Pod::new(
			r#"
servers, prompt = begin()
_, news = Mcp(servers[0]).call("message_read")
Path("news").write_text("".join(news))
assert receive("session/cancel")["params"]["sessionId"] == SESSION
end(prompt, "cancelled")
"#,
		);
		pod.run(&aidash.serve().await).await;
		assert_eq!(aidash.completion()["reply"]["reason"], "cancelled", "{at}");
		assert!(
			aidash.saved("work")["news"].contains(reason),
			"{at}: {reason}"
		);
		assert!(aidash.archives.lock().unwrap().contains_key("session"));
	}
}

#[tokio::test]
async fn an_agent_whose_turn_ends_at_a_rejection_is_told_to_go_on() {
	// Codex reports such a turn as cancelled, Antigravity as ended.
	for reason in ["cancelled", "end_turn"] {
		let aidash = Aidash::new(prompt(None), nothing_more);
		let stopping = r#"
_, prompt = begin()
content = {"type": "text", "text": "Let me look."}
update(sessionUpdate="agent_message_chunk", content=content)
for path in (HOME / "creds.json", CONTEXT / "goal.json"):
    assert ask("edit", path) == "reject"
    reply(prompt, {"stopReason": "REASON"})
    prompt = receive("session/prompt")
    [advice] = prompt["params"]["prompt"]
    assert "rejected your last tool call" in advice["text"], advice
    assert str((POD / "work").resolve()) in advice["text"], advice
assert ask("edit", "draft.md") == "allow"
content = {"type": "text", "text": "Done."}
update(sessionUpdate="agent_message_chunk", content=content)
end(prompt)
"#;
		let pod = Pod::new(&stopping.replace("REASON", reason));
		pod.run(&aidash.serve().await).await;
		let completion = aidash.completion();
		assert_eq!(completion["reply"]["reason"], "end_turn", "{reason}");
		assert_eq!(aidash.records("session/prompt").len(), 6, "{reason}");
	}
}

#[tokio::test]
async fn an_agent_that_only_meets_rejections_ends_its_turn() {
	let aidash = Aidash::new(prompt(None), nothing_more);
	let pod = Pod::new(
		r#"
_, prompt = begin()
while prompt:
    assert ask("read", HOME / "creds.json") == "reject"
    reply(prompt, {"stopReason": "cancelled"})
    line = sys.stdin.readline()
    prompt = line and json.loads(line)
"#,
	);
	pod.run(&aidash.serve().await).await;
	assert_eq!(aidash.completion()["reply"]["reason"], "cancelled");
	assert_eq!(aidash.records("session/prompt").len(), 22);
}

#[tokio::test]
async fn a_pod_told_to_stop_saves_the_turn() {
	let aidash = Aidash::new(prompt(None), nothing_more);
	let pod = Pod::new(
		r#"
_, prompt = begin()
Path("draft.md").write_text("half")
receive("session/cancel")
end(prompt, "cancelled")
"#,
	);
	let url = aidash.serve().await;
	let mut command = pod.command("control", &url);
	command.stdout(Stdio::piped()).stderr(Stdio::piped());
	let control = command.spawn().unwrap();
	while aidash.records("session/prompt").is_empty() {
		sleep(Duration::from_millis(20)).await;
	}
	let process = Pid::from_raw(control.id().unwrap().try_into().unwrap()).unwrap();
	kill_process(process, Signal::TERM).unwrap();
	pod.check(&control.wait_with_output().await.unwrap());
	assert_eq!(aidash.completion()["reply"]["reason"], "cancelled");
	assert_eq!(aidash.saved("work")["draft.md"], "half");
}

#[tokio::test]
async fn a_failed_write_back_keeps_the_answer() {
	for (refused, lost) in [
		(&ARCHIVES[..], json!(["session", "work"])),
		(&["work"], json!(["work"])),
	] {
		let aidash = Aidash::new(prompt(None), move |_, path, _| {
			if refused.contains(&path) {
				(409, json!({}))
			} else {
				(200, json!({}))
			}
		});
		let pod = Pod::new("_, prompt = begin()\nend(prompt)\n");
		pod.run(&aidash.serve().await).await;
		let completion = aidash.completion();
		assert_eq!(completion["reply"]["reason"], "end_turn");
		assert_eq!(completion["write_back_failed"], lost);
	}
}

#[tokio::test]
async fn a_goal_judge_gets_no_tool_that_changes_the_task() {
	let aidash = Aidash::new(prompt(None), nothing_more);
	aidash.set("role_kind", json!("goal_judge"));
	let pod = Pod::new(
		r#"
servers, prompt = begin()
tools = Mcp(servers[0]).tools()
assert "file_import" in tools and not tools & {"message_post", "artifact_publish", "work_claim"}
skill = Path(".claude/skills/shared-task-coordination/SKILL.md").read_text()
assert "You are the Goal judge" in skill
end(prompt)
"#,
	);
	pod.run(&aidash.serve().await).await;
	assert_eq!(aidash.completion()["reply"]["reason"], "end_turn");
}

#[tokio::test]
async fn control_starts_only_the_adapter_in_the_guest_and_keeps_live_scratch() {
	let aidash = Aidash::new(prompt(None), nothing_more);
	let pod = Pod::new("raise AssertionError('direct launch')");
	let helper = pod.0.path().join("guest-exec");
	fs::write(&helper,r#"#!/usr/bin/env python3
import json,os,sys
from pathlib import Path
assert sys.argv[1:] == ["guest-exec","normal","/scratch-system/image-root/rootfs",".",
                        "/.aidash-acp/opt/aidash/adapters/node_modules/.bin/agy","acp"]
assert os.environ["HOME"] == "/var/lib/aidash-acp/home"
assert os.environ["XDG_STATE_HOME"] == "/var/lib/aidash-acp/session/state"
assert os.environ["XDG_CACHE_HOME"] == "/var/lib/aidash-acp/session/cache"
assert os.environ["PATH"].startswith("/.aidash-acp/")
assert "AIDASH_ACP_CONTROL_URL" not in os.environ
assert "AIDASH_ACP_GUEST_EXEC" not in os.environ
assert not any(t in json.dumps(dict(os.environ)) for t in ("acp.v1","oauth-canary","refresh-canary"))
def answer(method,result):
    req=json.loads(input())
    assert req["method"] == method
    print(json.dumps({"jsonrpc":"2.0","id":req["id"],"result":result}),flush=True)
    return req["params"]
answer("initialize",{"protocolVersion":1})
assert answer("authenticate",{})["methodId"]=="gateway"
modes=[{"id":"mode","name":"Mode","type":"select","currentValue":"default","options":[]}]
params=answer("session/new",{"sessionId":"guest","configOptions":modes})
assert params["cwd"]=="/work"
private=Path("../private/antigravity-cli/brain")
private.mkdir(parents=True)
(private/"access").write_text("private-canary")
Path("../profile/.gemini").symlink_to(Path("../private").resolve())
Path("live").write_text("yes")
answer("session/prompt",{"stopReason":"end_turn"})
"#).unwrap();
	fs::set_permissions(&helper, fs::Permissions::from_mode(0o700)).unwrap();
	let output = pod
		.command("control", &aidash.serve().await)
		.env("AIDASH_ACP_GUEST_EXEC", &helper)
		.output()
		.await
		.unwrap();
	pod.check(&output);
	assert_eq!(aidash.completion()["reply"]["reason"], "end_turn");
	assert_eq!(aidash.completion()["write_back_failed"], json!([]));
	assert!(pod.0.path().join("work/live").exists());
	assert!(
		!aidash
			.requests
			.lock()
			.unwrap()
			.iter()
			.any(|req| req.ends_with("work"))
	);
	assert!(
		!aidash
			.saved("session")
			.values()
			.any(|v| v == "private-canary")
	);
}

#[tokio::test]
async fn a_transient_failure_does_not_replay_a_refresh_grant() {
	let aidash = Aidash::new(json!({"operation":"renew"}), |_, _, _| (503, json!({})));
	aidash.set("harness", json!("claude_code"));
	aidash.set("gateway", Value::Null);
	let pod = Pod::new("raise AssertionError()");
	let output = pod
		.command("control", &aidash.serve().await)
		.env("AIDASH_ACP_HARNESS", "claude_code")
		.output()
		.await
		.unwrap();
	assert!(!output.status.success());
	assert_eq!(
		*aidash.requests.lock().unwrap(),
		["GET manifest", "GET auth/refresh"]
	);
	assert!(!pod.0.path().join("agent-started").exists());
}

#[tokio::test]
async fn a_sign_in_is_relayed_and_uploads_only_the_oauth_fields() {
	let aidash = Aidash::new(json!({"operation":"authenticate"}), |aidash, path, _| {
		if path != "auth/callback" {
			return (200, json!({}));
		}
		let port = &aidash.received("auth/challenge")[0]["callback_port"];
		let url = format!("http://localhost:{port}/cb?state=s&code=c");
		(200, json!({"callback_url": url}))
	});
	run_login(
		&aidash,
		r#"
import socket
assert "CLAUDE_CODE_OAUTH_REFRESH_TOKEN" not in os.environ
listener = socket.create_server(("127.0.0.1", 0))
Path(os.environ["AIDASH_ACP_AUTH_CHALLENGE_FILE"]).write_text(json.dumps({
    "flow": "loopback_redirect", "harness": "claude_code", "state": "s",
    "authorization_url": "https://claude.ai/",
    "callback_host": "localhost", "callback_port": listener.getsockname()[1],
    "callback_path": "/cb",
}))
connection, _ = listener.accept()
line = connection.makefile().readline()
assert line.startswith("GET /cb?state=s&code=c "), line
connection.sendall(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
"#,
	)
	.await;
	let challenge = &aidash.received("auth/challenge")[0];
	assert_eq!(challenge["authorization_url"], "https://claude.ai/");
	assert_eq!(challenge.get("state"), None, "the state is a secret");
	assert!(aidash.received("events").is_empty());
}

async fn run_login(aidash: &Arc<Aidash>, script: &str) {
	aidash.set("harness", json!("claude_code"));
	aidash.set("gateway", Value::Null);
	let pod = Pod::new(
		&[
			r#"
assert sys.argv[1:] == ["--cli", "auth", "login", "--claudeai"]
assert "acp.v1" not in json.dumps(dict(os.environ))
assert os.environ["HTTPS_PROXY"] == "http://192.0.2.20:3128"
"#,
			script,
			r#"
(HOME / ".claude").mkdir(exist_ok=True)
(HOME / ".claude/.credentials.json").write_text(json.dumps({
    "claudeAiOauth": {"accessToken":"fresh-access","refreshToken":"fresh-refresh",
                      "expiresAt":1940000000000,"scopes":["user:inference"],"extra":"private"},
    "unrelated":"private"
}))
"#,
		]
		.concat(),
	);
	let mut child = pod
		.command("control", &aidash.serve().await)
		.env("AIDASH_ACP_HARNESS", "claude_code")
		.env("AIDASH_ACP_AUTH_JOB", "1")
		.env("AIDASH_ACP_HTTPS_PROXY", "http://192.0.2.20:3128")
		.env_remove("AIDASH_ACP_CONTROL_TOKEN")
		.stdin(Stdio::piped())
		.stdout(Stdio::piped())
		.stderr(Stdio::piped())
		.spawn()
		.unwrap();
	child
		.stdin
		.take()
		.unwrap()
		.write_all(format!("{TOKEN}\nignore\n").as_bytes())
		.await
		.unwrap();
	let output = child.wait_with_output().await.unwrap();
	pod.check(&output);
	assert_eq!(aidash.completion()["reply"]["status"], "authenticated");
	assert_eq!(*aidash.adapters.lock().unwrap(), ["claude_code@2.0.3"]);
	assert_eq!(
		aidash.received("auth/credential"),
		[
			json!({"access_token":"fresh-access","refresh_token":"fresh-refresh","expires_at_ms":1940000000000_i64,"scopes":["user:inference"]})
		]
	);
	let requests = aidash.requests.lock().unwrap();
	assert!(
		requests.ends_with(&["PUT auth/credential".into(), "POST complete".into()]),
		"{requests:?}"
	);
	assert!(
		!requests
			.iter()
			.any(|p| ARCHIVES.iter().any(|archive| p.ends_with(archive)) || p.contains("profile"))
	);
	for secret in [TOKEN, "old-refresh", "fresh-access", "fresh-refresh"] {
		assert!(!format!("{output:?}{}", aidash.completion()).contains(secret));
	}
}

#[tokio::test]
async fn renewal_exchanges_a_single_grant_for_new_credentials() {
	let aidash = Aidash::new(json!({"operation":"renew"}), |_, path, _| {
		if path == "auth/refresh" {
			(
				200,
				json!({"refresh_token":"old-refresh","scopes":["user:inference","user:profile"]}),
			)
		} else {
			(200, json!({}))
		}
	});
	run_login(
		&aidash,
		r#"
assert os.environ["CLAUDE_CODE_OAUTH_REFRESH_TOKEN"] == "old-refresh"
assert os.environ["CLAUDE_CODE_OAUTH_SCOPES"] == "user:inference user:profile"
assert "AIDASH_ACP_AUTH_CHALLENGE_FILE" not in os.environ
"#,
	)
	.await;
	assert_eq!(
		*aidash.requests.lock().unwrap(),
		[
			"GET manifest",
			"GET auth/refresh",
			"PUT auth/credential",
			"POST complete"
		]
	);
}

#[tokio::test]
async fn an_unverified_adapter_completes_without_launching_or_fetching_archives() {
	for (harness, header) in [
		("codex", "codex@3.0.4"),
		("antigravity", "antigravity@1.5.2"),
	] {
		let aidash = Aidash::new(prompt(None), nothing_more);
		aidash.set("code", json!("HARNESS_NOT_ISOLATED"));
		let pod = Pod::new("raise AssertionError()");
		let mut child = pod
			.command("control", &aidash.serve().await)
			.env("AIDASH_ACP_HARNESS", harness)
			.env("AIDASH_ACP_CONTROL_TOKEN", "wrong")
			.env("AIDASH_ACP_CONTROL_TOKEN_STDIN", "1")
			.stdin(Stdio::piped())
			.spawn()
			.unwrap();
		child
			.stdin
			.take()
			.unwrap()
			.write_all(format!("{TOKEN}\n").as_bytes())
			.await
			.unwrap();
		pod.check(&child.wait_with_output().await.unwrap());
		assert_eq!(*aidash.adapters.lock().unwrap(), [header]);
		assert_eq!(
			*aidash.requests.lock().unwrap(),
			["GET manifest", "POST complete"]
		);
		let reply = &aidash.completion()["reply"];
		assert_eq!(reply["status"], "failed");
		assert_eq!(reply["reason"], "harness_not_isolated");
		assert!(!pod.0.path().join("agent-started").exists());
	}
}

#[tokio::test]
async fn a_turn_never_falls_back_to_the_vendor_proxy() {
	let own = "http://aidash:run-credential@192.0.2.9:8950";
	let vendors = "http://192.0.2.20:3128";
	for (proxy, expected) in [(json!(own), json!(own)), (Value::Null, Value::Null)] {
		let aidash = Aidash::new(prompt(None), nothing_more);
		aidash.set("proxy", proxy);
		let pod = Pod::new(&format!(
			"assert json.dumps(os.environ.get('HTTPS_PROXY')) == '{expected}'\nassert json.dumps(os.environ.get('HTTP_PROXY')) == '{expected}'\n"
		));
		let url = aidash.serve().await;
		let mut command = pod.command("control", &url);
		command.env("AIDASH_ACP_HTTPS_PROXY", vendors);
		pod.check(&command.output().await.unwrap());
		assert!(pod.0.path().join("agent-started").exists());
	}
}

#[tokio::test]
async fn a_job_that_cannot_begin_never_starts_its_agent() {
	for (field, value) in [
		("request", prompt(Some("session-1"))),
		("gateway", Value::Null),
		("skills", json!([{"slug": "../escape", "instructions": ""}])),
		("work_archive_url", json!("manifest")),
	] {
		let aidash = Aidash::new(prompt(None), nothing_more);
		aidash.set(field, value);
		let pod = Pod::new("begin()\n");
		let url = aidash.serve().await;
		let output = pod.command("control", &url).output().await.unwrap();
		assert_eq!(output.status.code(), Some(1), "{field}: {output:?}");
		assert!(!pod.0.path().join("agent-started").exists(), "{field}");
		assert!(aidash.received("complete").is_empty(), "{field}");
		assert!(!String::from_utf8_lossy(&output.stderr).contains(TOKEN));
	}
	let aidash = Aidash::new(json!({"operation": "authenticate"}), nothing_more);
	aidash.set("gateway", Value::Null);
	let pod = Pod::new("begin()\n");
	let url = aidash.serve().await;
	let output = pod.command("control", &url).output().await.unwrap();
	assert_eq!(output.status.code(), Some(1), "{output:?}");
	assert!(!pod.0.path().join("agent-started").exists());
}

#[tokio::test]
async fn the_bridge_can_serve_without_a_control_process() {
	let aidash = Aidash::new(prompt(None), |_, path, call| {
		assert_eq!(path, "tools");
		done(call["arguments"].clone())
	});
	let pod = Pod::new("");
	let mut bridge = pod
		.command("mcp-bridge", &aidash.serve().await)
		.stdin(Stdio::piped())
		.stdout(Stdio::piped())
		.spawn()
		.unwrap();
	let mut input = bridge.stdin.take().unwrap();
	for line in [
		json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}),
		json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
		json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {
			"name": "message_post", "arguments": {"body": "Hello", "reply_to_id": null},
		}}),
	] {
		input
			.write_all(format!("{line}\n").as_bytes())
			.await
			.unwrap();
	}
	drop(input);
	let output = bridge.wait_with_output().await.unwrap();
	assert!(output.status.success(), "{output:?}");
	let replies = String::from_utf8(output.stdout).unwrap();
	let replies: Vec<Value> = replies
		.lines()
		.map(|line| serde_json::from_str(line).unwrap())
		.collect();
	assert_eq!(replies.len(), 2);
	assert_eq!(
		replies[0]["result"]["serverInfo"]["name"],
		"aidash_coordination"
	);
	let text = replies[1]["result"]["content"][0]["text"].as_str().unwrap();
	let envelope: Value = serde_json::from_str(text).unwrap();
	assert_eq!(envelope["content"]["data"], json!({"body": "Hello"}));
	assert!(Path::new(&pod.0.path().join("context")).is_dir());
}

#[test]
fn a_harness_is_never_held_up_by_a_bridge_that_waits_for_an_answer() {
	let directory = tempfile::tempdir().unwrap();
	let socket = directory.path().join("bridge.sock");
	let listener = UnixListener::bind(&socket).unwrap();
	let mut bridge = std::process::Command::new(env!("CARGO_BIN_EXE_aidash-acp"))
		.arg("mcp-bridge")
		.env(SOCKET_VARIABLE, &socket)
		.stdin(Stdio::piped())
		.stdout(Stdio::piped())
		.spawn()
		.unwrap();
	let (mut control, _) = listener.accept().unwrap();
	let mut answers = bridge.stdout.take().unwrap();
	fcntl_setfl(&answers, OFlags::NONBLOCK).unwrap();
	let (looked, looks) = mpsc::channel();
	thread::spawn(move || {
		let mut answer = [0; 32];
		loop {
			let found = answers.read(&mut answer);
			let found = found.map(|size| answer[..size].to_vec());
			if looked.send(found.map_err(|error| error.kind())).is_err() {
				break;
			}
			thread::sleep(Duration::from_millis(2));
		}
	});
	let look = || {
		looks
			.recv_timeout(Duration::from_secs(10))
			.expect("a look into the pipe returns at once")
	};
	control.write_all(b"an answer\n").unwrap();
	while look() != Ok(b"an answer\n".to_vec()) {}
	for _ in 0..100 {
		assert_eq!(look(), Err(ErrorKind::WouldBlock));
	}
	drop(control);
	assert!(bridge.wait().unwrap().success());
}
