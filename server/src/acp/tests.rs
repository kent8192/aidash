//! A turn from both ends: a Worker waits for a job, while the test takes the place of the Runner
//! that has the job and of the Pod and the gateway that call Aidash about it.
use super::*;
use crate::{
	database::test_root,
	models::{RunActivities, RunActivityContents},
	testing::{connect, in_tenant, tenant_of, workspace},
};
use aidash_application::registry::INFERENCE;
use aidash_domain::{
	AgentEngine, RunPhase,
	budgets::{Charge, Payment},
	identity::Principal,
	ids::{IdentityId, TaskId},
	memory::NoteContent,
	message::{BoardEntryKind, NewMessage},
	provider::usage::{ProviderCost, ReportedUsage, UsageOutcome},
	task::{AgentRef, GoalText, NewTask, TaskLimits, specialist::NewSpecialist},
};
use aidash_integrations::{
	egress::{ExternalAgentAuthority as _, ModelApi, ModelCall},
	runner::{RunnerHttp, fixture::Fixture},
};
use aidash_runner_protocol::job::JobRequest;
use regex::Regex;
use reinhardt_test::msw::{MockResponse, MockServiceWorker, rest};
use rstest::rstest;
use std::{
	collections::{BTreeMap, BTreeSet},
	sync::Mutex,
};
use tokio::{sync::watch, task::JoinHandle};

mod accounts;
mod paid;
mod turns;

const HOST: &str = "api.anthropic.com";
const PATIENCE: Duration = Duration::from_secs(30);

/// Every job by its operation, with its status.
type Jobs = Arc<Mutex<BTreeMap<Uuid, (JobRequest, &'static str)>>>;

/// A Runner that starts no Pod. The test says when a job is over.
struct FakeRunner {
	jobs: Jobs,
	runner: Runner,
	_front: Fixture,
	_server: MockServiceWorker,
}

impl FakeRunner {
	async fn start() -> Self {
		let jobs = Jobs::default();
		let server = MockServiceWorker::new();
		let known = jobs.clone();
		let route = Regex::new("/v3/external-agent-jobs$").unwrap();
		server.handle(rest::post(route).respond_with(move |request| {
			let job: JobRequest = request.body_json().unwrap();
			let id = job.operation_id;
			known.lock().unwrap().entry(id).or_insert((job, "running"));
			MockResponse::json(json!({"operation_id": id, "status": "running"}))
		}));
		let known = jobs.clone();
		let route = Regex::new("/v3/external-agent-jobs/[0-9a-f-]+$").unwrap();
		server.handle(rest::get(route).respond_with(move |request| {
			let id: Uuid = request.url.rsplit('/').next().unwrap().parse().unwrap();
			match known.lock().unwrap().get(&id) {
				Some((_, status)) => {
					MockResponse::json(json!({"operation_id": id, "status": status}))
				}
				None => MockResponse::json(json!({"status": "absent"})),
			}
		}));
		let known = jobs.clone();
		let route = Regex::new("/v3/external-agent-jobs/[0-9a-f-]+/(ack|cancel)$").unwrap();
		server.handle(rest::post(route).respond_with(move |request| {
			let mut path = request.url.rsplit('/');
			let is_cancelled = path.next() == Some("cancel");
			let id: Uuid = path.next().unwrap().parse().unwrap();
			if let Some((_, status)) = known.lock().unwrap().get_mut(&id)
				&& is_cancelled
			{
				*status = "cancelled";
			}
			MockResponse::json(json!({"operation_id": id, "status": "cancelled"}))
		}));
		server.start().await;
		let front = Fixture::new(&server.url()).await;
		let runner = Runner::at(RunnerHttp {
			endpoint: front.endpoint.clone(),
			tls: front.tls(),
		});
		Self {
			jobs,
			runner,
			_front: front,
			_server: server,
		}
	}

	/// The next job that nobody has seen yet, as its Pod.
	async fn next(&self, store: &Store, seen: &[OperationId]) -> Pod {
		let job = tokio::time::timeout(PATIENCE, async {
			loop {
				let new = self
					.jobs
					.lock()
					.unwrap()
					.values()
					.map(|(job, _)| job.clone())
					.find(|job| !seen.contains(&job.operation_id.into()));
				match new {
					Some(job) => return job,
					None => tokio::time::sleep(Duration::from_millis(50)).await,
				}
			}
		})
		.await
		.expect("a job on the Runner");
		let control = job.control.clone().unwrap();
		let base = control.url.strip_prefix("https://server.test").unwrap();
		Pod {
			store: store.clone(),
			operation: job.operation_id.into(),
			base: base.to_owned(),
			token: control.token,
			job,
		}
	}

	fn end(&self, pod: &Pod) {
		let mut jobs = self.jobs.lock().unwrap();
		jobs.get_mut(&pod.operation.get()).unwrap().1 = "completed";
	}
}

/// What the supervisor inside a Pod can do.
#[derive(Clone)]
struct Pod {
	store: Store,
	operation: OperationId,
	base: String,
	token: String,
	job: JobRequest,
}

impl Pod {
	async fn send(
		&self,
		method: &str,
		route: &str,
		token: &str,
		body: impl Into<Bytes>,
	) -> (StatusCode, Bytes) {
		let request = http::Request::builder()
			.method(method)
			.uri(format!("{}/{route}", self.base))
			.header("authorization", format!("Bearer {token}"))
			.body(())
			.unwrap();
		let (head, ()) = request.into_parts();
		let response = respond(self.store.clone(), &head, Full::new(body.into())).await;
		let status = response.status();
		let body = response.into_body().collect().await.unwrap().to_bytes();
		(status, body)
	}

	async fn get(&self, route: &str) -> (StatusCode, Bytes) {
		self.send("GET", route, &self.token, Bytes::new()).await
	}

	async fn put(&self, route: &str, body: &'static str) {
		let (status, _) = self.send("PUT", route, &self.token, body).await;
		assert_eq!(status, StatusCode::NO_CONTENT, "{route}");
	}

	async fn post(&self, route: &str, body: Value) -> (StatusCode, Value) {
		let (status, body) = self
			.send("POST", route, &self.token, body.to_string())
			.await;
		(status, serde_json::from_slice(&body).unwrap_or_default())
	}

	async fn manifest(&self) -> Value {
		let (status, manifest) = self.get("manifest").await;
		assert_eq!(status, StatusCode::OK);
		serde_json::from_slice(&manifest).unwrap()
	}

	async fn tool(&self, call_id: Uuid, name: &str, arguments: Value) -> Value {
		let call = json!({"call_id": call_id, "name": name, "arguments": arguments});
		let (status, answer) = self.post("tools", call).await;
		assert_eq!(status, StatusCode::OK, "{answer}");
		answer
	}

	async fn observe(&self, records: Value) -> Value {
		let (status, answer) = self.post("events", json!({ "records": records })).await;
		assert_eq!(status, StatusCode::OK, "{answer}");
		answer["interrupt"].clone()
	}

	/// The harness ended its turn in the session `s1`.
	async fn stop(&self) {
		let completion = json!({
			"reply": {
				"status": "stopped", "reason": "end_turn", "session": "s1",
				"model": "claude-opus", "prompt_queued": true, "final_text": "Compared.",
			},
			"write_back_failed": [],
		});
		// The answer to the first one may get lost.
		for _ in 0..2 {
			let (status, _) = self.post("complete", completion.clone()).await;
			assert_eq!(status, StatusCode::NO_CONTENT);
		}
	}
}

/// One Task for `visitor`, which is Claude Code paid by a Connection.
async fn visited(store: &Store, ws: WorkspaceId, person: IdentityId) -> TaskId {
	test_root(async |outside| {
		let connection = Uuid::new_v4().into();
		connect(store, outside, ws, connection, HOST, INFERENCE).await;
		let agent = in_tenant(store, outside, ws, |state, now| {
			let agent = NewSpecialist {
				agent: AgentRef {
					agent_id: "visitor".into(),
					agent_version: "1.0.0".into(),
				},
				name: "Visitor".into(),
				instructions: "Compare the editions.".into(),
				engine: AgentEngine::ExternalAcp {
					harness: Harness::ClaudeCode,
					model: None,
					connection_id: Some(connection),
				},
				uses: Default::default(),
			};
			state.register_agent(person, agent, now)
		})
		.await;
		let new = NewTask {
			id: Uuid::new_v4().into(),
			workspace_id: ws,
			requester: person,
			title: "Compare".into(),
			goal: GoalText::parse("List the differences").unwrap(),
			limits: TaskLimits {
				initial_participants: 1,
				..Default::default()
			},
			duty_event_id: None,
		};
		store
			.transact(outside, ws, move |state, now| {
				state.start_task(new, &[agent], now)
			})
			.await
			.unwrap()
	})
	.await
}

/// Read or change the Workspace between the requests of a Pod.
async fn state<T: Send + 'static>(
	store: &Store,
	ws: WorkspaceId,
	change: impl FnOnce(&mut WorkspaceState, DateTime<Utc>) -> app::Result<T> + Send,
) -> T {
	test_root(async |outside| store.transact(outside, ws, change).await.unwrap()).await
}

type Execution = JoinHandle<app::Result<Option<(RunAuthority, RunPhase)>>>;

/// A Worker takes the next Run of `ws`, as a Pod of its own would.
fn work(store: &Store, ws: WorkspaceId) -> Execution {
	work_until(store, ws, watch::channel(false).1)
}

/// It lets go of its Run between two turns once `drain` says so.
fn work_until(store: &Store, ws: WorkspaceId, drain: watch::Receiver<bool>) -> Execution {
	let store = store.clone();
	tokio::spawn(async move {
		let worker = crate::worker::single(&store, drain)?;
		let (_interrupt, listen) = watch::channel(None);
		test_root(async |outside| worker.execute_next(outside, ws, listen).await).await
	})
}

async fn finished(execution: Execution) -> (RunAuthority, RunPhase) {
	tokio::time::timeout(PATIENCE, execution)
		.await
		.expect("the Worker lets go of the Run")
		.unwrap()
		.unwrap()
		.unwrap()
}

async fn activities(store: &Store, ws: WorkspaceId) -> Vec<RunActivities> {
	let mut rows = test_root(async |outside| {
		store
			.workspace_tx(outside, ws, async |tx| {
				RunActivities::rows(tx, ws.get()).await
			})
			.await
			.unwrap()
	})
	.await;
	rows.sort_by_key(|row| row.sequence);
	rows
}

/// What went into the steps and came out of them.
async fn texts(store: &Store, ws: WorkspaceId) -> Vec<RunActivityContents> {
	test_root(async |outside| {
		store
			.workspace_tx(outside, ws, async |tx| {
				RunActivityContents::rows(tx, ws.get()).await
			})
			.await
			.unwrap()
	})
	.await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_goes_on_in_another_pod_from_the_archives_of_its_last_turn() {
	let (_db, mut store, ws, person) = workspace().await;
	let runner = FakeRunner::start().await;
	store.runner = Some(runner.runner.clone());
	let task = visited(&store, ws, person).await;

	let (drain, drained) = watch::channel(false);
	let first_worker = work_until(&store, ws, drained);
	let first = runner.next(&store, &[]).await;
	let manifest = first.manifest().await;
	assert_eq!(manifest["harness"], "claude_code");
	// Its commands go out through the Egress gateway, wherever the Workspace lets them.
	let proxy = reqwest::Url::parse(manifest["proxy"].as_str().unwrap()).unwrap();
	assert_eq!(
		(proxy.host_str(), proxy.username()),
		(Some("gateway.test"), "aidash")
	);
	let reached = test_root(async |outside| {
		crate::egress::reached(&store, outside, proxy.password().unwrap()).await
	})
	.await;
	assert_eq!(reached.unwrap(), Default::default());
	assert_eq!(manifest["request"]["session"], Value::Null);
	let prompt = manifest["request"]["text"].as_str().unwrap();
	assert!(prompt.contains("List the differences"), "{prompt}");
	assert_eq!(
		first.get("archives/session").await.0,
		StatusCode::NO_CONTENT
	);
	assert_eq!(
		first.get("archives/profile").await.0,
		StatusCode::NO_CONTENT
	);

	// A chunked tool upload holds both shares until it finishes or the client goes away.
	let before = store.admission.memory().snapshot().used_bytes;
	{
		let (head, ()) = http::Request::builder()
			.method("POST")
			.uri(format!("{}/tools", first.base))
			.header("authorization", format!("Bearer {}", first.token))
			.body(())
			.unwrap()
			.into_parts();
		let stalled = StreamBody::new(futures_util::stream::pending::<
			Result<Frame<Bytes>, std::convert::Infallible>,
		>());
		let mut response = Box::pin(respond(store.clone(), &head, stalled));
		assert!(futures_util::poll!(&mut response).is_pending());
		let held = store.admission.http_memory().snapshot().used_bytes;
		assert!(held > 0);
		assert_eq!(
			store.admission.memory().snapshot().used_bytes,
			before + held
		);
	}
	assert_eq!(store.admission.http_memory().snapshot().used_bytes, 0);
	assert_eq!(store.admission.memory().snapshot().used_bytes, before);

	// The same call twice is one Message.
	let call_id = Uuid::new_v4();
	let post = json!({"body": "The second edition has a new chapter.", "board_kind": "finding"});
	let answer = first.tool(call_id, "message_post", post.clone()).await;
	assert_eq!(answer["interrupt"], Value::Null);
	assert_eq!(first.tool(call_id, "message_post", post).await, answer);
	// Somebody asks something after that, so the Run has something left to do when its turn ends.
	state(&store, ws, move |state, now| {
		assert_eq!(state.task(task)?.messages.len(), 1);
		let run_id = *state.task(task)?.runs.keys().next().unwrap();
		let new = NewMessage {
			recipient_run_ids: vec![run_id],
			priority: Default::default(),
			reason: None,
			task_seq: 0,
			id: Uuid::new_v4().into(),
			reply_to: None,
			board_kind: Some(BoardEntryKind::Question),
			body: "Look at the index too.".into(),
			artifact_refs: Vec::new(),
		};
		state.post_person(person, task, new, now)
	})
	.await;
	first.put("archives/session", "what was said").await;
	first.put("archives/work", "a draft").await;
	first.put("archives/work", "the newest files").await;
	state(&store, ws, move |state, _| {
		let task = state.task(task)?;
		let run = *task.runs.keys().next().unwrap();
		assert!(
			aidash_harness::acp::WorkCheckpoints::load(task, run)?
				.latest
				.is_none()
		);
		Ok(())
	})
	.await;
	first.stop().await;
	// This Worker is on its way out, so it does not start the next turn itself.
	drain.send(true).unwrap();
	runner.end(&first);
	let (auth, phase) = finished(first_worker).await;
	assert_eq!(phase, RunPhase::Ready);
	let kept = state(&store, ws, move |state, _| archives::sizes(state, auth)).await;
	assert_eq!(kept.len(), 2);
	let copies = state(&store, ws, move |state, _| {
		aidash_harness::acp::WorkCheckpoints::load(state.task(task)?, auth.run_id)
	})
	.await;
	assert_eq!(copies.latest.unwrap().size, "the newest files".len() as u64);
	assert!(copies.fallback.is_none());

	// Another process with nothing on its own disk takes over.
	let mut other = Store::new(store.pool.clone(), store.blobs.clone());
	other.identity = store.identity.clone();
	other.runner = store.runner.clone();
	let second_worker = work(&other, ws);
	let second = runner.next(&other, &[first.operation]).await;
	let manifest = second.manifest().await;
	assert_eq!(manifest["request"]["session"], "s1");
	let prompt = manifest["request"]["text"].as_str().unwrap();
	assert!(prompt.contains("Look at the index too."), "{prompt}");
	assert!(prompt.contains(".archiveignore"), "{prompt}");
	for (kind, content) in [("session", "what was said"), ("work", "the newest files")] {
		let (status, archive) = second.get(&format!("archives/{kind}")).await;
		assert_eq!((status, archive), (StatusCode::OK, Bytes::from(content)));
	}
	// The Pod of the first turn has nothing to say any more.
	assert_eq!(
		first.get("manifest").await.0,
		StatusCode::UNPROCESSABLE_ENTITY
	);

	let answer = second.tool(Uuid::new_v4(), "retire", json!({})).await;
	assert_eq!(answer["interrupt"], "stop");
	second.put("archives/work", "the last files").await;
	second.stop().await;
	runner.end(&second);
	let (_, phase) = finished(second_worker).await;
	assert_eq!(phase, RunPhase::Retired);

	// Nothing is left of a Run that has ended.
	let kept = state(&store, ws, move |state, _| archives::sizes(state, auth)).await;
	assert!(kept.is_empty(), "{kept:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_the_harness_really_reports_becomes_activity_once_and_without_its_login() {
	let (_db, mut store, ws, person) = workspace().await;
	let runner = FakeRunner::start().await;
	store.runner = Some(runner.runner.clone());
	let task = visited(&store, ws, person).await;
	let worker = work(&store, ws);
	let pod = runner.next(&store, &[]).await;

	// Written by the `ExternalAgentRecord` of `aidash-integrations`.
	let mut records: Vec<Value> = serde_json::from_str(include_str!("tests/records.json")).unwrap();
	records[4]["observed_at_unix_ms"] = Value::Null;
	assert_eq!(pod.observe(json!(records[..6])).await, Value::Null);
	// The answer got lost, and the Pod sends everything it still has.
	assert_eq!(pod.observe(json!(records)).await, Value::Null);
	assert_eq!(pod.observe(json!(records)).await, Value::Null);

	let rows = activities(&store, ws).await;
	let numbers: Vec<_> = rows.iter().map(|row| row.sequence).collect();
	assert!(
		numbers.windows(2).all(|pair| pair[1] == pair[0] + 1),
		"{numbers:?}"
	);
	let seen: Vec<_> = rows
		.iter()
		.map(|row| {
			(
				row.activity_kind.as_str(),
				row.label.as_str(),
				row.status.as_deref(),
			)
		})
		.collect();
	assert_eq!(
		seen,
		[
			("acp_turn_started", "claude_code", None),
			("plan_update", "plan", None),
			// It named a file of the login.
			("tool_call", "/usage reads [REDACTED]", Some("pending")),
			("tool_call", "Export", Some("pending")),
			("tool_update", "Export", Some("rejected")),
			("tool_update", "tool", Some("failed")),
		]
	);
	assert_eq!(
		rows[2].payload,
		json!({"toolCallId": "usage", "kind": "read", "path": "[REDACTED]", "has_content": true})
	);
	let texts = texts(&store, ws).await;
	let texts = texts
		.iter()
		.flat_map(|text| [&text.input_text, &text.diff_text, &text.output_text]);
	let payloads: Vec<_> = rows.iter().map(|row| &row.payload).collect();
	let all = json!([payloads, texts.collect::<Vec<_>>()]).to_string();
	assert!(
		!all.contains("/profile") && !all.contains("internal thought"),
		"{all}"
	);
	// A record without a time gets the time of its arrival.
	assert!(Utc::now() - rows[3].started_at < chrono::Duration::minutes(5));

	// Whoever stops the Task reaches the Agent with its next report.
	state(&store, ws, move |state, now| {
		state.stop_task(task, person, now)
	})
	.await;
	assert_eq!(pod.observe(json!([])).await, "stop");
	let answer = pod.tool(Uuid::new_v4(), "message_read", json!({})).await;
	assert_eq!(answer["interrupt"], "stop");
	pod.stop().await;
	runner.end(&pod);
	tokio::time::timeout(PATIENCE, worker)
		.await
		.expect("the Worker lets go of the Run")
		.unwrap()
		.unwrap();
}

/// A harness tells about a call when it starts and again when it is over. People open one step.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_came_out_of_a_call_later_is_kept_with_the_call() {
	let (_db, mut store, ws, person) = workspace().await;
	let runner = FakeRunner::start().await;
	store.runner = Some(runner.runner.clone());
	let task = visited(&store, ws, person).await;
	let worker = work(&store, ws);
	let pod = runner.next(&store, &[]).await;

	let tell = |sequence: u64, mut update: Value| {
		update["toolCallId"] = json!("tests");
		json!([{
			"actor": "external_agent", "source": "live", "sequence": sequence,
			"observed_at_unix_ms": Utc::now().timestamp_millis(), "session_id": "s1",
			"method": "session/update", "payload": update,
		}])
	};
	let call = json!({
		"sessionUpdate": "tool_call", "title": "cargo test", "kind": "execute",
		"status": "in_progress",
		"rawInput": {"command": "GITHUB_TOKEN=hunter2 cargo test"},
	});
	pod.observe(tell(1, call)).await;
	let output = json!({
		"sessionUpdate": "tool_call_update", "status": "completed",
		"rawOutput": {"stdout": "1 test failed", "exit_code": 101},
	});
	pod.observe(tell(2, output.clone())).await;
	pod.observe(tell(2, output)).await;
	// Aidash's own row tells what its tools were asked.
	let note = json!({"body": "The index is out of date.", "board_kind": "finding"});
	pod.tool(Uuid::new_v4(), "message_post", note).await;
	// Of what it found in memory, only the number of notes.
	let secret = NoteContent {
		title: "Where the vault is".into(),
		body: "Behind the painting.".into(),
		tags: BTreeSet::new(),
	};
	state(&store, ws, move |state, now| {
		state.create_note(Principal::Person(person), secret, None, now)
	})
	.await;
	let query = json!({"query": "vault"});
	let found = pod.tool(Uuid::new_v4(), "memory_lookup", query).await;
	assert!(
		found.to_string().contains("Behind the painting."),
		"{found}"
	);

	let rows = activities(&store, ws).await;
	let texts = texts(&store, ws).await;
	let of = |row: &RunActivities| texts.iter().find(|text| text.activity_id == row.id);
	let [_, call, update, own, lookup] = &rows[..] else {
		panic!(
			"{:?}",
			rows.iter().map(|row| &row.label).collect::<Vec<_>>()
		);
	};
	assert_eq!(
		(
			&*call.activity_kind,
			&*update.activity_kind,
			update.status.as_deref()
		),
		("tool_call", "tool_update", Some("failed"))
	);
	assert_eq!(update.payload["exit_code"], 101);
	assert_eq!(call.payload["has_content"], true);
	let text = of(call).expect("the texts of the call");
	assert_eq!(
		(text.input_text.as_deref(), text.output_text.as_deref()),
		(
			Some("GITHUB_TOKEN=[REDACTED] cargo test"),
			Some("1 test failed")
		)
	);
	assert!(of(update).is_none(), "the output is kept once");
	let asked = of(own).unwrap().input_text.as_deref().unwrap();
	assert!(asked.contains("The index is out of date."), "{asked}");
	assert_eq!(lookup.payload["tool_name"], "memory_lookup");
	assert_eq!(lookup.payload["note_count"], 1);
	assert!(of(lookup).is_none_or(|text| text.output_text.is_none()));
	let kept = format!("{rows:?}{texts:?}");
	for told in ["Where the vault is", "Behind the painting."] {
		assert!(!kept.contains(told), "{kept}");
	}

	state(&store, ws, move |state, now| {
		state.stop_task(task, person, now)
	})
	.await;
	pod.stop().await;
	runner.end(&pod);
	tokio::time::timeout(PATIENCE, worker)
		.await
		.expect("the Worker lets go of the Run")
		.unwrap()
		.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_token_opens_only_its_own_door_and_each_model_request_is_paid_once() {
	let (_db, mut store, ws, person) = workspace().await;
	let runner = FakeRunner::start().await;
	store.runner = Some(runner.runner.clone());
	let task = visited(&store, ws, person).await;
	let worker = work(&store, ws);
	let pod = runner.next(&store, &[]).await;

	let given = pod.job.job.gateway.clone().unwrap();
	let header = aidash_domain::external_agent::GATEWAY_HEADER;
	let model_token = given.headers[header].clone();
	let refused = StatusCode::UNAUTHORIZED;
	// The Agent can read the token of the gateway. It calls no tool with it.
	for token in [model_token.as_str(), "", "acp-run.v1.x.y"] {
		assert_eq!(pod.send("GET", "manifest", token, "").await.0, refused);
	}
	let elsewhere = Pod {
		base: format!("{ROUTES}jobs/{}", Uuid::new_v4()),
		..pod.clone()
	};
	assert_eq!(elsewhere.get("manifest").await.0, refused);

	let attempt = AttemptId::from(Uuid::new_v4());
	let ask = |body: Value| {
		let (store, operation) = (store.clone(), pod.operation);
		async move {
			let path = format!("{ROUTES}gateway/{operation}");
			let body = body.to_string();
			let proof = tokens::service_proof(&store, &path, body.as_bytes()).unwrap();
			let request = http::Request::post(&path)
				.header("x-aidash-gateway-proof", proof)
				.body(())
				.unwrap();
			let (head, ()) = request.into_parts();
			let response = respond(store, &head, Full::new(Bytes::from(body))).await;
			let status = response.status();
			let body = response.into_body().collect().await.unwrap().to_bytes();
			assert_eq!(status, StatusCode::OK, "{body:?}");
			serde_json::from_slice::<Value>(&body).unwrap()
		}
	};
	let admission = |token: &str, attempt: Option<AttemptId>| json!({"ask": "admit", "api": "anthropic", "token": token, "attempt": attempt});
	assert_eq!(
		ask(admission(&pod.token, Some(attempt))).await["answer"],
		"unauthorized"
	);
	let mut other_api = admission(&model_token, Some(attempt));
	other_api["api"] = json!("openai");
	assert_eq!(ask(other_api).await["answer"], "forbidden");

	let spent = async || {
		state(&store, ws, |state, now| {
			let spending = state.spending(now);
			Ok((spending.spent_nanocredits, spending.unknown_cost_calls))
		})
		.await
	};
	let looked_up = ask(admission(&model_token, None)).await;
	assert_eq!(looked_up["answer"], "admitted");
	assert_eq!(looked_up["destination"], HOST);
	assert_eq!(
		spent().await,
		(0, 0),
		"a question about the models costs nothing"
	);
	let admitted = ask(admission(&model_token, Some(attempt))).await;
	assert_eq!(admitted["answer"], "admitted");
	let written = state(&store, ws, move |state, _| {
		let row = &state.reservations[&attempt];
		Ok((row.payment, row.charge()))
	});
	assert_eq!(written.await, (Payment::Metered, Charge::Pending));
	assert_eq!(spent().await, (0, 0), "nobody knows yet what it costs");

	let outcome = UsageOutcome::Completed(ReportedUsage {
		input_tokens: Some(1_200),
		output_tokens: Some(40),
		cost: Some(ProviderCost {
			nanocredits: 4_200_000,
			upstream_nanocredits: None,
		}),
		..Default::default()
	});
	let settle = json!({
		"ask": "settle",
		"authority": admitted["authority"],
		"attempt": attempt,
		"outcome": gateway::settled(&outcome),
	});
	for _ in 0..2 {
		assert_eq!(ask(settle.clone()).await["answer"], "done");
		assert_eq!(spent().await, (4_200_000, 0));
	}
	// Without the key of the Connection nothing leaves, so it costs nothing.
	let unsent = ModelCall::Inference(Uuid::new_v4().into());
	let refusal = gateway::local(store.clone())
		.admit_external_agent_gateway(pod.operation, ModelApi::Anthropic, &model_token, unsent)
		.await;
	assert!(matches!(refusal, Err(app::Error::Invalid(why)) if why == "secret_unavailable"));
	assert_eq!(spent().await, (4_200_000, 0));
	let of_nobody = json!({
		"ask": "settle", "authority": admitted["authority"], "attempt": Uuid::new_v4(),
		"outcome": {"state": "unknown"},
	});
	assert_eq!(ask(of_nobody).await["answer"], "forbidden");
	state(&store, ws, move |state, _| {
		assert_eq!(
			state.reservations[&attempt].charge(),
			Charge::Known {
				nanocredits: 4_200_000
			}
		);
		assert_eq!(state.inference_usage[&attempt].input_tokens, Some(1_200));
		Ok(())
	})
	.await;

	// A proof is for one body and one route.
	let path = format!("{ROUTES}gateway/{}", pod.operation);
	let proof = tokens::service_proof(&store, &path, b"{}").unwrap();
	let request = http::Request::post(&path)
		.header("x-aidash-gateway-proof", proof)
		.body(())
		.unwrap();
	let (head, ()) = request.into_parts();
	let body = Full::new(Bytes::from(settle.to_string()));
	assert_eq!(respond(store.clone(), &head, body).await.status(), refused);

	// Nobody uses the key for a Task that was stopped.
	state(&store, ws, move |state, now| {
		state.stop_task(task, person, now)
	})
	.await;
	let active = json!({"ask": "active", "authority": admitted["authority"]});
	assert_eq!(ask(active).await["answer"], "forbidden");
	assert_eq!(
		ask(admission(&model_token, None)).await["answer"],
		"forbidden"
	);
	runner.end(&pod);
	tokio::time::timeout(PATIENCE, worker)
		.await
		.expect("the Worker lets go of the Run")
		.unwrap()
		.unwrap();
}

#[rstest]
#[case::claude_code(
	"claude_code",
	"https://claude.com/cai/oauth/authorize",
	"http://localhost:35475/callback"
)]
#[case::codex(
	"codex",
	"https://auth.openai.com/oauth/authorize",
	"http://127.0.0.1:1455/auth/callback"
)]
#[case::antigravity(
	"antigravity",
	"https://accounts.google.com/o/oauth2/v2/auth",
	"http://localhost:38331/oauth2callback"
)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_person_signs_in_through_the_pod_and_only_in_their_personal_tenant(
	#[case] harness: &'static str,
	#[case] vendor: &str,
	#[case] listener: &str,
) {
	let (_db, mut store, ws, person) = workspace().await;
	let runner = FakeRunner::start().await;
	store.runner = Some(runner.runner.clone());
	let (tenant, shared) = test_root(async |outside| {
		let first = app::tenants::first_login(outside, &store, person, Utc::now());
		let tenant = first.await.unwrap().0.id;
		(tenant, tenant_of(&store, outside, ws).await)
	})
	.await;
	let ask = |tenant: TenantId, method: &str, tail: Vec<&'static str>, body: Value| {
		let store = store.clone();
		let request = crate::http::Request {
			method: method.into(),
			path: String::new(),
			headers: Default::default(),
			body: body.to_string().into(),
			query: Default::default(),
		};
		tokio::spawn(async move {
			test_root(async |outside| {
				profiles::handle(&store, outside, person, tenant, &tail, &request).await
			})
			.await
		})
	};
	let in_shared = ask(shared, "POST", vec![harness, "sign-in"], json!({})).await;
	assert!(in_shared.unwrap().is_err_and(|error| error.is_forbidden()));
	assert!(runner.jobs.lock().unwrap().is_empty());

	let sign_in = ask(tenant, "POST", vec![harness, "sign-in"], json!({}));
	let pod = runner.next(&store, &[]).await;
	assert_eq!(pod.manifest().await["request"]["operation"], "authenticate");
	let listener = reqwest::Url::parse(listener).unwrap();
	let authorization_url = reqwest::Url::parse_with_params(
		vendor,
		[
			("response_type", "code"),
			("redirect_uri", listener.as_str()),
			("state", "once"),
		],
	)
	.unwrap()
	.to_string();
	let mut challenge = json!({
		"flow": "loopback_redirect", "harness": harness,
		"authorization_url": "https://evil.test/oauth/authorize?state=once",
		"callback_host": listener.host_str(), "callback_port": listener.port(),
		"callback_path": listener.path(),
	});
	let (status, _) = pod.post("auth/challenge", challenge.clone()).await;
	assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
	challenge["authorization_url"] = json!(authorization_url);
	assert_eq!(
		pod.post("auth/challenge", challenge).await.0,
		StatusCode::NO_CONTENT
	);
	let shown = sign_in.await.unwrap().unwrap();
	let shown: Value = serde_json::from_slice(&shown.body).unwrap();
	assert_eq!(shown["authorization_url"], authorization_url);

	let wrong = json!({"callback_url": format!("{listener}?code=c&state=other")});
	assert!(
		ask(tenant, "POST", vec![harness, "callback"], wrong)
			.await
			.unwrap()
			.is_err()
	);
	let address = format!("{listener}?code=c&state=once");
	let callback = ask(
		tenant,
		"POST",
		vec![harness, "callback"],
		json!({"callback_url": address}),
	);
	tokio::time::timeout(PATIENCE, async {
		loop {
			let (_, told) = pod.get("auth/callback").await;
			let told: Value = serde_json::from_slice(&told).unwrap();
			if told["callback_url"] == address {
				break;
			}
			assert_eq!(told["callback_url"], Value::Null);
			tokio::time::sleep(Duration::from_millis(50)).await;
		}
	})
	.await
	.unwrap();
	pod.post("auth/callback/ack", json!({})).await;
	let (_, told) = pod.get("auth/callback").await;
	assert_eq!(
		told,
		Bytes::from(r#"{"callback_url":null}"#),
		"the code is used once"
	);
	pod.put("archives/profile", "the login").await;
	let done = json!({"reply": {"status": "authenticated"}, "write_back_failed": []});
	assert_eq!(pod.post("complete", done).await.0, StatusCode::NO_CONTENT);
	let account = callback.await.unwrap().unwrap();
	let account: Value = serde_json::from_slice(&account.body).unwrap();
	assert_eq!(account["state"], "active");
	assert_eq!(account["harness"], harness);
	assert_eq!(account["credential_generation"], 2);

	// The attempt is over, and so is what its Pod may do.
	assert_eq!(pod.get("manifest").await.0, StatusCode::FORBIDDEN);
	assert!(
		ask(tenant, "DELETE", vec![harness], json!({}))
			.await
			.unwrap()
			.is_ok()
	);
	let left = ask(tenant, "GET", vec![], json!({}))
		.await
		.unwrap()
		.unwrap();
	let left: Value = serde_json::from_slice(&left.body).unwrap();
	assert_eq!(left[0]["state"], "revoked");
}

/// Waiting does not help here, so the answer names what the operator has to change.
#[tokio::test]
async fn a_sign_in_that_the_deployment_cannot_run_says_why() {
	let (_db, mut store, _, person) = workspace().await;
	store.runner = Some(Runner::without_external_agents());
	test_root(async |outside| {
		let first = app::tenants::first_login(outside, &store, person, Utc::now());
		let tenant = first.await.unwrap().0.id;
		let request = crate::http::Request {
			method: "POST".into(),
			path: String::new(),
			headers: Default::default(),
			body: "{}".into(),
			query: Default::default(),
		};
		let tail = ["claude_code", "sign-in"];
		let refused = profiles::handle(&store, outside, person, tenant, &tail, &request).await;
		let response = refused.err().unwrap().http_response();
		assert_eq!(response.status, StatusCode::UNPROCESSABLE_ENTITY);
		let told: Value = serde_json::from_slice(&response.body).unwrap();
		let told = told["error"].as_str().unwrap();
		assert!(told.contains("runner.external_agent_jobs"), "{told}");
	})
	.await;
}
