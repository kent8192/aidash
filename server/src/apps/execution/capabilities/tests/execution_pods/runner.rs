//! A fake Runner for the `/v2` Execution Pod protocol, plus a scripted model
//! provider, served by one `reinhardt_test::msw` worker. Tests change the
//! shared [`State`] between steps to make the Runner refuse, lose a reply,
//! restart or finish a command, and read the recorded requests afterwards.
use base64::{Engine as _, engine::general_purpose::STANDARD};
use reinhardt_test::msw::{InterceptedRequest, MockResponse, MockServiceWorker, rest};
use serde_json::{Value, json};
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};

/// A Runner error response with a protocol code.
pub fn refusal(status: u16, code: &str) -> (u16, Value) {
	(
		status,
		json!({"code": code, "message": format!("fake Runner: {code}")}),
	)
}

#[derive(Clone, Debug)]
pub struct Command {
	pub request: Value,
	pub result: Value,
}

#[derive(Default)]
pub struct State {
	pub uploads: BTreeMap<String, Vec<u8>>,
	/// The Scratch Space as the Pod sees it.
	pub files: BTreeMap<String, Vec<u8>>,
	pub applied_patches: usize,
	/// Commands the Runner accepted, by operation id.
	pub commands: BTreeMap<String, Command>,
	/// When true, `documents.py` submissions start in `running` until completed via `complete_command`.
	pub async_documents: bool,
	/// Task Pods accepted by ensure, keyed by Pod id. The observation poll
	/// lists each one as started (#1731 contract).
	pub pods: BTreeMap<String, Value>,
	/// Accept ensure but withhold Running until the test releases startup.
	pub delay_pod_start: bool,
	/// The volume claim of each Task Layer, keyed by Layer id. The poll lists
	/// them; `/v2/layer/release` deletes one.
	pub claims: BTreeMap<String, String>,
	/// Makes each new claim uid unique, as Kubernetes does.
	pub claim_serial: u64,
	/// Pod IDs that currently host an uninterruptible live process for `/v2/layer/quiesce`.
	pub live_processes: std::collections::BTreeSet<String>,
	/// Upper-layer files the `/v2/layer/checkpoint` archive holds.
	pub layer_entries: BTreeMap<String, Vec<u8>>,
	/// An error `/v2/pods/ensure` answers instead of a receipt.
	pub ensure_error: Option<(u16, Value)>,
	/// An error `/v2/commands/submit` answers instead of accepting.
	pub submit_error: Option<(u16, Value)>,
	/// The submit reply is lost: the request never reaches the journal and
	/// the caller sees a broken response.
	pub submit_lost: bool,
	/// The next submit reaches the journal, but its reply is lost (#1822).
	pub submit_reply_lost: bool,
	/// The journal holds the submit under this Run credential instead of the
	/// one sent, as a Runner holding an earlier request for the id does.
	pub journaled_credential: Option<String>,
	/// The answer to `/v2/commands/refuse`; `None` answers a broken response.
	pub refuse: Option<bool>,
	/// The Runner restarted and lost its journal: every lookup is unknown.
	pub forgot: bool,
	/// A one-shot refusal of a chunk after a successful manifest.
	pub read_error: Option<(u16, Value)>,
	pub next_manifest_error: Option<(u16, Value)>,
	/// Signal a read after the worker has obtained its placement lease.
	pub read_started: Option<tokio::sync::oneshot::Sender<()>>,
	/// Keep back the reply to the next read until this fires. Only
	/// [`FakeRunner::with_staging`] honours it.
	pub read_held: Option<tokio::sync::oneshot::Receiver<()>>,
	/// The manifest says more files exist than it lists.
	pub manifest_truncated: bool,
	/// Entries the manifest lists after the real ones; a later entry for a
	/// path replaces the earlier one.
	pub manifest_extra: Vec<Value>,
	/// An error `/v2/files/write` answers.
	pub write_error: Option<(u16, Value)>,
	/// An error `/v2/runs/stop` answers.
	pub run_stop_error: Option<(u16, Value)>,
	/// The Runner's journal identity on `/v1/health`; `None` is unhealthy.
	pub instance: Option<uuid::Uuid>,
	/// The journal identity an allocation page names; the health one if unset.
	pub page_instance: Option<uuid::Uuid>,
	/// Deployment probe fields `/v1/health` reports beside the identity.
	pub probe: Value,
	/// Pod-time allocation receipts the Runner has not had acknowledged.
	pub allocations: Vec<Value>,
	/// Model replies, oldest first. An empty script answers "Done.".
	pub script: VecDeque<Value>,
	participant_scripts: BTreeMap<String, VecDeque<Value>>,
	/// Model requests, in order.
	pub model_requests: Vec<Value>,
	/// The Scratch Space of each `/v2/pods/delete` the Runner accepted.
	pub deleted_pods: Vec<Value>,
	pub missing_layer: Option<String>,
	/// An error `/v2/layer/checkpoint` answers instead of the archive.
	pub checkpoint_error: Option<(u16, Value)>,
	/// Patch receipts by claim id, as the helper keeps them; null until the
	/// patch has finished.
	pub patch_receipts: BTreeMap<String, Value>,
	/// The next patch is applied, but its reply is lost (#2188).
	pub patch_reply_lost: bool,
	/// The helper stops after saving the next patch's null receipt.
	pub patch_stops_midway: bool,
	/// The next patch is lost before it reaches the helper.
	pub patch_request_lost: bool,
	/// Thread wipes of the volume, which keep its claim and its receipts.
	pub clears: u64,
}

impl State {
	fn command_result(&self, request: &Value) -> Value {
		let id = request["operation_id"].clone();
		let code = request["code"].as_str().unwrap_or_default();
		let base = json!({
			"operation_id": id, "scratch_space_id": request["scratch_space_id"],
			"run_id": request["run_id"], "background": request["background"],
			"pod_uid": "pod-uid-1",
		});
		let mut result = base;
		let object = result.as_object_mut().unwrap();
		if request["background"] == true
			|| code.starts_with("sleep")
			|| (self.async_documents && code.starts_with("python -I /opt/aidash/documents.py "))
		{
			object.insert("status".into(), json!("running"));
			object.insert("stdout".into(), json!(STANDARD.encode("started\n")));
		} else if let Some(text) = code.strip_prefix("echo ") {
			object.insert("status".into(), json!("completed"));
			object.insert("outcome".into(), json!("exited"));
			object.insert("exit_code".into(), json!(0));
			object.insert("stdout".into(), json!(STANDARD.encode(format!("{text}\n"))));
			object.insert("stderr".into(), json!(STANDARD.encode("")));
		} else if code.contains("quick_validate.py") {
			object.insert("status".into(), json!("completed"));
			object.insert("outcome".into(), json!("exited"));
			object.insert("exit_code".into(), json!(0));
			object.insert("stdout".into(), json!(STANDARD.encode("Skill is valid!\n")));
			object.insert("stderr".into(), json!(STANDARD.encode("")));
		} else if code.starts_with("rm -rf -- '.aidash/") {
			object.insert("status".into(), json!("completed"));
			object.insert("outcome".into(), json!("exited"));
			object.insert("exit_code".into(), json!(0));
		} else if code.starts_with("exceed") {
			object.insert("status".into(), json!("timed_out"));
			object.insert("stop_reason".into(), json!("deadline"));
			object.insert("exit_code".into(), json!(-9));
			object.insert("stdout".into(), json!(STANDARD.encode("partial")));
		} else if code.starts_with("lost") {
			object.insert("status".into(), json!("interrupted"));
		} else {
			object.insert("status".into(), json!("failed"));
			object.insert("error_code".into(), json!("command_failed"));
			object.insert("message".into(), json!("the helper could not start it"));
			object.insert("outcome".into(), json!("not_started"));
		}
		result
	}
}

pub struct FakeRunner {
	staging: Option<Mutex<Option<tokio::task::JoinHandle<()>>>>,
	pub worker: MockServiceWorker,
	pub state: Arc<Mutex<State>>,
}

fn reply(value: Value) -> MockResponse {
	MockResponse::json(value)
}

fn error((status, body): (u16, Value)) -> MockResponse {
	MockResponse::json(body).with_status(status)
}

fn unknown(id: &Value) -> MockResponse {
	error(refusal(404, "command_not_found")).with_header("x-operation", id.to_string())
}

/// A reply whose body is not JSON: the caller cannot tell what happened.
fn broken() -> MockResponse {
	MockResponse::text("upstream connection reset").with_status(502)
}

/// A ustar archive of `entries`, as a Runner snapshot streams it.
pub(super) fn tar(entries: &BTreeMap<String, Vec<u8>>) -> Vec<u8> {
	let mut out = Vec::new();
	for (path, data) in entries {
		let mut header = [0u8; 512];
		header[..path.len()].copy_from_slice(path.as_bytes());
		header[100..108].copy_from_slice(b"0000644\0");
		header[108..116].copy_from_slice(b"0000000\0");
		header[116..124].copy_from_slice(b"0000000\0");
		header[124..136].copy_from_slice(format!("{:011o}\0", data.len()).as_bytes());
		header[136..148].copy_from_slice(b"00000000000\0");
		header[148..156].fill(b' ');
		header[156] = b'0';
		header[257..263].copy_from_slice(b"ustar\0");
		header[263..265].copy_from_slice(b"00");
		let sum: u32 = header.iter().map(|b| u32::from(*b)).sum();
		header[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
		out.extend_from_slice(&header);
		out.extend_from_slice(data);
		out.resize(out.len().next_multiple_of(512), 0);
	}
	out.resize(out.len() + 1024, 0);
	out
}

fn task_route(path: &str) -> String {
	match path.strip_prefix("/v2/") {
		Some(route) => format!("/v3/tasks/:task/{route}"),
		None => path.to_owned(),
	}
}

/// As in conductor_e2e, the participant's own id precedes any quoted ones.
pub(super) fn participant_id(body: &Value) -> Option<String> {
	// A request body may nest the text in several layers of JSON strings.
	let mut messages = body["messages"].to_string();
	while messages.contains("\\\"") {
		messages = messages.replace("\\\"", "\"");
	}
	let (_, tail) = [r#"{"participant_id":""#, "Participant ID: "]
		.into_iter()
		.filter_map(|marker| messages.split_once(marker))
		.min_by_key(|(prefix, _)| prefix.len())?;
	tail.split(|ch: char| !ch.is_ascii_alphanumeric() && !matches!(ch, '_' | '-'))
		.next()
		.map(str::to_owned)
}

impl FakeRunner {
	pub fn new() -> Self {
		let runner = Self {
			staging: None,
			worker: MockServiceWorker::new(),
			state: Arc::default(),
		};
		runner.install();
		runner
	}

	pub fn with_staging() -> Arc<Self> {
		super::runner_profile();
		let mut runner = Self::new();
		runner.staging = Some(Mutex::new(None));
		Arc::new(runner)
	}

	pub async fn start(&self) -> String {
		self.worker.start().await;
		let Some(staging) = &self.staging else {
			return self.worker.url();
		};
		let (endpoint, task) = staging_endpoint(self.worker.url(), self.state.clone()).await;
		*staging.lock().unwrap() = Some(task);
		endpoint
	}

	pub fn lock(&self) -> std::sync::MutexGuard<'_, State> {
		self.state.lock().unwrap()
	}

	pub fn remaining_replies(&self, seat: &str) -> usize {
		self.lock()
			.participant_scripts
			.get(seat)
			.map_or(0, VecDeque::len)
	}

	/// A busy spoke must not consume the hub's next tool call.
	pub fn script_for(&self, seat: &str, replies: impl IntoIterator<Item = Value>) {
		self.lock()
			.participant_scripts
			.entry(seat.to_owned())
			.or_default()
			.extend(replies);
	}

	/// Queue model replies: each element is an assistant message.
	pub fn script(&self, replies: impl IntoIterator<Item = Value>) {
		self.lock().script.extend(replies);
	}

	/// Transition a running command to completed so operation-wait polls finish it.
	pub fn complete_command(&self, operation_id: &str, stdout: &str) {
		let mut state = self.lock();
		let command = state
			.commands
			.get_mut(operation_id)
			.expect("command submitted to runner");
		command.result["status"] = json!("completed");
		command.result["outcome"] = json!("exited");
		command.result["exit_code"] = json!(0);
		command.result["stdout"] = json!(STANDARD.encode(stdout));
		command.result["stderr"] = json!(STANDARD.encode(""));
	}

	/// Recorded bodies sent to `path`, oldest first.
	pub fn bodies(&self, path: &str) -> Vec<Value> {
		self.worker
			.calls_to(task_route(path))
			.all()
			.into_iter()
			.map(|call| call.body_json::<Value>().unwrap_or(Value::Null))
			.collect()
	}

	pub fn calls(&self, path: &str) -> usize {
		self.bodies(path).len()
	}

	pub(super) fn route(
		&self,
		path: &'static str,
		answer: impl Fn(&mut State, &Value) -> MockResponse + Send + Sync + 'static,
	) {
		let state = self.state.clone();
		self.worker
			.handle(rest::post(task_route(path)).respond_with(
				move |request: &InterceptedRequest| {
					let mut body = request.body_json::<Value>().unwrap_or(Value::Null);
					if path.starts_with("/v2/")
						&& let Some(fields) = body.as_object_mut()
					{
						fields.remove("lease_expires_at");
					}
					let mut state = state.lock().unwrap();
					// A scripted refusal belongs to the first attempt, even if this
					// generation would also be refused before ensure.
					if path == "/v2/files/manifest"
						&& let Some(answer) = state.next_manifest_error.take()
					{
						return error(answer);
					}
					// Like TaskPods.request, refuse file access before ensure has
					// adopted this generation. Only adopted Pods can renew a lease.
					if path.starts_with("/v2/files/") {
						let placement = &body["placement"];
						let pod = placement["pod_id"]
							.as_str()
							.and_then(|id| state.pods.get(id));
						if pod.is_none_or(|row| {
							row["generation"] != placement["pod_generation"] || row["ready"] != true
						}) {
							return error(refusal(409, "stale_generation"));
						}
					}
					answer(&mut state, &body)
				},
			));
	}

	fn get_route(
		&self,
		path: &'static str,
		answer: impl Fn(&mut State) -> MockResponse + Send + Sync + 'static,
	) {
		let state = self.state.clone();
		self.worker.handle(
			rest::get(path)
				.respond_with(move |_: &InterceptedRequest| answer(&mut state.lock().unwrap())),
		);
	}

	fn install(&self) {
		self.get_route("/v1/health", |state| match state.instance {
			Some(instance) => {
				let mut health = state.probe.clone();
				if !health.is_object() {
					health = json!({});
				}
				health["instance"] = json!(instance);
				reply(health)
			}
			None => error(refusal(503, "runner_unavailable")),
		});
		self.get_route("/v1/allocations/receipts", |state| {
			let Some(instance) = state.page_instance.or(state.instance) else {
				return error(refusal(503, "runner_unavailable"));
			};
			reply(json!({"instance": instance, "receipts": state.allocations,
				"next_after": "", "pending_evidence": 0}))
		});
		let state = self.state.clone();
		self.worker.handle(
			rest::post(reinhardt_test::msw::UrlMatcher::regex(
				r"^/v1/allocations/[0-9a-f-]+/ack$",
			))
			.respond_with(move |request: &InterceptedRequest| {
				let body = request.body_json::<Value>().unwrap_or(Value::Null);
				let id = request
					.url
					.trim_start_matches("/v1/allocations/")
					.trim_end_matches("/ack")
					.to_owned();
				state
					.lock()
					.unwrap()
					.allocations
					.retain(|receipt| receipt["allocation_id"] != id.as_str());
				reply(json!({"allocation_id": id, "instance": body["instance"],
					"digest": body["digest"], "acknowledged": true}))
			}),
		);
		self.route("/v1/chat/completions", |state, body| {
			state.model_requests.push(body.clone());
			let is_judge = body["messages"][0]["content"]
				.to_string()
				.contains("You judge whether a task's Goal has been met");
			let message = if state.participant_scripts.is_empty()
				|| is_judge || body["tools"].as_array().is_none_or(Vec::is_empty)
				|| body["tools"].to_string().contains("goal_propose")
			{
				state.script.pop_front()
			} else {
				let participant = participant_id(body);
				let seat = participant.as_deref();
				match seat.and_then(|id| state.participant_scripts.get_mut(id)) {
					Some(queue) => queue.pop_front().or_else(|| {
						// Let the spoke run. Delivery wakes the hub to import the file.
						(seat == Some("hub"))
							.then(|| super::call("task_wait", json!({"seconds":30})))
					}),
					None => state.script.pop_front(),
				}
			}
			.unwrap_or_else(|| json!({"role":"assistant","content":"Done."}));
			let reason = if message["tool_calls"].is_array() {
				"tool_calls"
			} else {
				"stop"
			};
			reply(json!({
				"choices":[{"index":0,"finish_reason":reason,"message":message}],
				"usage":{"prompt_tokens":1,"completion_tokens":1},
			}))
		});
		self.get_route("/v3/task-pods/observations", |state| {
			let pods: Vec<_> = state
				.pods
				.values()
				.map(|row| {
					json!({
						"pod_id": row["pod_id"], "task_layer_id": row["task_layer_id"],
						"pod_generation": row["generation"], "task_generation": row["task_generation"],
						"uid": format!("uid-{}", row["pod_id"].as_str().unwrap_or_default()),
						"node": "node-1", "ready": !state.delay_pod_start && row["ready"] == true,
						"claim_uid": row["claim_uid"],
						"reservation": null, "capacity": null,
					})
				})
				.collect();
			let volumes: Vec<_> = state
				.claims
				.iter()
				.filter(|(layer, _)| state.missing_layer.as_ref() != Some(*layer))
				.map(
					|(layer, claim)| json!({"task_layer_id": layer, "claim_uid": claim, "bytes": null}),
				)
				.collect();
			reply(json!({
				"boot": uuid::Uuid::from_u128(1), "next": 0,
				"observed_at": chrono::Utc::now().timestamp(),
				"settled_at": chrono::Utc::now().timestamp(), "complete": true,
				"snapshot": {"pods": pods, "volumes": volumes,
					"nodes": [{"name": "node-1", "uid": "node-uid", "boot_id": "boot-1"}]},
				"observations": [],
			}))
		});
		self.route("/v2/pods/ensure", |state, body| {
			if let Some(answer) = &state.ensure_error {
				return error(answer.clone());
			}
			let placement = &body["placement"];
			let id = placement["pod_id"].as_str().unwrap().to_owned();
			let layer = placement["layer_id"]
				.as_str()
				.unwrap_or_default()
				.to_owned();
			// A named claim must exist: the Runner never mounts a blank volume
			// in its place (#1731 contract).
			if let Some(claim) = body["claim_uid"].as_str()
				&& (state.missing_layer.as_ref() == Some(&layer)
					|| state.claims.get(&layer).is_some_and(|known| known != claim))
			{
				return error(refusal(409, "layer_gone"));
			}
			let claim = match state.claims.get(&layer) {
				Some(claim) => claim.clone(),
				None => {
					state.claim_serial += 1;
					let claim = format!("claim-{layer}-{}", state.claim_serial);
					state.claims.insert(layer.clone(), claim.clone());
					claim
				}
			};
			// Like the Runner, take the generations from the placement: the
			// worker's own ensure names them only there.
			state.pods.insert(
				id,
				json!({
					"pod_id": placement["pod_id"], "generation": placement["pod_generation"],
					"task_layer_id": layer, "task_generation": placement["task_generation"],
					"claim_uid": claim, "ready": true,
				}),
			);
			reply(
				json!({"protocol":"aidash-runner/3","pod":"pod-1","claim":claim,"claim_uid":claim,
					"clears": state.clears}),
			)
		});
		self.route("/v2/layer/quiesce", |state, body| {
			let pod_id = body["placement"]["pod_id"].as_str().unwrap_or_default();
			let running_command = state.commands.values().any(|c| {
				c.result["status"] == "running"
					&& c.request["placement"]["pod_id"]
						.as_str()
						.is_none_or(|p| p == pod_id)
			});
			if state.live_processes.contains(pod_id) || running_command {
				return reply(json!({"quiescent": false}));
			}
			reply(json!({"quiescent": true}))
		});
		// The response body is the archive (#1731 contract).
		self.route("/v2/layer/checkpoint", |state, body| {
			let missing = state
				.missing_layer
				.as_ref()
				.is_some_and(|id| body["placement"]["layer_id"].as_str() == Some(id.as_str()));
			if missing {
				return error(refusal(409, "layer_gone"));
			}
			if let Some(answer) = &state.checkpoint_error {
				return error(answer.clone());
			}
			let archive = tar(&state.layer_entries);
			MockResponse {
				status: 200,
				headers: [("content-type".to_owned(), "application/x-tar".to_owned())].into(),
				body: String::from_utf8(archive).expect("fake Runner archives hold ASCII files"),
			}
		});
		self.route("/v2/layer/prune", |state, body| {
			if body["confirm_missing"] == true
				&& state
					.missing_layer
					.as_ref()
					.is_some_and(|id| body["placement"]["layer_id"].as_str() == Some(id.as_str()))
			{
				return error(refusal(409, "layer_gone"));
			}
			error(refusal(409, "layer_present"))
		});
		self.route("/v2/layer/release", |state, body| {
			if let Some(layer) = body["placement"]["layer_id"].as_str() {
				state.claims.remove(layer);
			}
			reply(json!({"released":true}))
		});
		// The Pod is gone at once, so the answer says so (#1731 contract).
		self.route("/v2/pods/stop", |state, body| {
			if let Some(pod_id) = body["placement"]["pod_id"].as_str() {
				state.pods.remove(pod_id);
			}
			reply(json!({"gone":true}))
		});
		self.route("/v2/pods/delete", |state, body| {
			if let Some(pod_id) = body["placement"]["pod_id"].as_str() {
				state.pods.remove(pod_id);
			}
			state.deleted_pods.push(body["scratch_space_id"].clone());
			reply(json!({"gone":true}))
		});
		self.route("/v2/commands/submit", |state, body| {
			if let Some(answer) = &state.submit_error {
				return error(answer.clone());
			}
			if state.submit_lost {
				return broken();
			}
			let id = body["operation_id"].as_str().unwrap_or_default().to_owned();
			// Stricter than the Runner, which leaves the Run credential out of a
			// command's identity (#1822): a resend must repeat the whole body.
			if let Some(existing) = state.commands.get(&id) {
				if existing.request != *body {
					return error(refusal(409, "command_conflict"));
				}
				return reply(existing.result.clone());
			}
			let result = state.command_result(body);
			let mut request = body.clone();
			if let Some(credential) = &state.journaled_credential {
				request["proxy_credential"] = json!(credential);
			}
			state.commands.insert(
				id,
				Command {
					request,
					result: result.clone(),
				},
			);
			if std::mem::take(&mut state.submit_reply_lost) {
				return broken();
			}
			reply(result)
		});
		self.route("/v2/commands/result", |state, body| {
			match state
				.commands
				.get(body["operation_id"].as_str().unwrap_or_default())
			{
				Some(command) if !state.forgot => reply(command.result.clone()),
				_ => unknown(&body["operation_id"]),
			}
		});
		self.route("/v2/commands/stop", |state, body| {
			let forgot = state.forgot;
			match state
				.commands
				.get_mut(body["operation_id"].as_str().unwrap_or_default())
			{
				Some(command) if !forgot => {
					command.result["status"] = json!("stopped");
					command.result["stop_reason"] = json!("cancelled");
					command.result["exit_code"] = json!(-15);
					reply(command.result.clone())
				}
				_ => unknown(&body["operation_id"]),
			}
		});
		self.route("/v2/commands/refuse", |state, body| match state.refuse {
			Some(refused) => {
				if refused {
					state
						.commands
						.remove(body["operation_id"].as_str().unwrap_or_default());
				}
				let status = if refused { "refused" } else { "running" };
				reply(json!({"refused": refused, "status": status}))
			}
			None => broken(),
		});
		self.route("/v2/runs/cancel", |state, body| {
			for command in state.commands.values_mut() {
				if command.request["run_id"] == body["run_id"]
					&& command.request["background"] != true
					&& command.result["status"] == "running"
				{
					command.result["status"] = json!("cancelled");
					command.result["stop_reason"] = json!("run_ended");
				}
			}
			reply(json!({"cancelled_waiting": true}))
		});
		self.route("/v2/runs/stop", |state, body| {
			if let Some(answer) = &state.run_stop_error {
				return error(answer.clone());
			}
			let mut stopped = vec![];
			for (id, command) in &mut state.commands {
				if command.request["run_id"] == body["run_id"]
					&& command.result["status"] == "running"
				{
					command.result["status"] = json!("stopped");
					command.result["stop_reason"] = body["reason"].clone();
					stopped.push(id.clone());
				}
			}
			reply(json!({"stopped": stopped}))
		});
		self.route("/v2/runs/stop_sessions", |_, _| {
			reply(json!({"stopped": []}))
		});
		self.route("/v2/python/stop", |_, _| reply(json!({})));
		self.route("/v2/background/list", |state, _| {
			let processes: Vec<Value> = state
				.commands
				.values()
				.filter(|command| command.request["background"] == true)
				.map(|command| command.result.clone())
				.collect();
			reply(json!({"processes": processes}))
		});
		self.route("/v2/background/log", |state, body| {
			if !state
				.commands
				.contains_key(body["operation_id"].as_str().unwrap_or_default())
			{
				return unknown(&body["operation_id"]);
			}
			let log = b"line one\nline two\n";
			reply(
				json!({"data": STANDARD.encode(log), "next_offset": log.len(), "eof": true, "size": log.len()}),
			)
		});
		self.route("/v2/background/stop", |state, body| {
			match state
				.commands
				.get_mut(body["operation_id"].as_str().unwrap_or_default())
			{
				Some(command) => {
					command.result["status"] = json!("stopped");
					command.result["stop_reason"] = json!("stopped");
					command.result["exit_code"] = json!(-15);
					reply(command.result.clone())
				}
				None => unknown(&body["operation_id"]),
			}
		});
		self.route("/v2/background/ended", |state, body| {
			let ended = state
				.commands
				.get(body["operation_id"].as_str().unwrap_or_default())
				.is_none_or(|command| command.result["status"] != "running");
			reply(json!({"ended": ended}))
		});
		self.route("/v2/files/manifest", |state, body| {
			let root = body["root"].as_str().unwrap_or(".");
			let files: Vec<Value> = state
				.files
				.iter()
				.filter(|(path, _)| {
					root == "." || *path == root || path.starts_with(&format!("{root}/"))
				})
				.map(|(path, bytes)| {
					json!({"path": path, "size": bytes.len(),
						"sha256": aidash_server::capabilities::objects::digest(bytes)})
				})
				.collect();
			if files.is_empty() && body["missing_ok"] != true {
				return error(refusal(409, "file_error"));
			}
			let mut files = files;
			files.extend(state.manifest_extra.iter().cloned());
			reply(json!({"files": files, "skipped_symlinks": [],
				"truncated": state.manifest_truncated}))
		});
		self.route("/v2/files/read", |state, body| {
			if let Some(answer) = state.read_error.take() {
				return error(answer);
			}
			let Some(bytes) = state.files.get(body["path"].as_str().unwrap_or_default()) else {
				return error(refusal(409, "file_error"));
			};
			if let Some(started) = state.read_started.take() {
				let _ = started.send(());
			}
			let offset = body["offset"].as_u64().unwrap_or(0) as usize;
			let limit = body["limit"].as_u64().unwrap_or(0) as usize;
			let end = bytes.len().min(offset + limit);
			let chunk = &bytes[offset.min(end)..end];
			reply(json!({"data": STANDARD.encode(chunk), "size": bytes.len(),
				"next_offset": end, "eof": end == bytes.len()}))
		});
		self.route("/v2/files/search", |state, body| {
			let pattern = body["pattern"].as_str().unwrap_or_default();
			let mut matches = vec![];
			for (path, bytes) in &state.files {
				for (index, line) in String::from_utf8_lossy(bytes).lines().enumerate() {
					if line.contains(pattern) {
						matches.push(json!({"path": path, "line": index + 1, "text": line}));
					}
				}
			}
			reply(json!({"matches": matches, "truncated": false}))
		});
		self.route("/v2/files/write", |state, body| {
			if let Some(answer) = &state.write_error {
				return error(answer.clone());
			}
			let path = body["path"].as_str().unwrap_or_default().to_owned();
			let data = STANDARD
				.decode(body["data"].as_str().unwrap_or_default())
				.unwrap();
			let file = state.files.entry(path).or_default();
			if body["offset"] == 0 {
				file.clear();
			}
			file.extend_from_slice(&data);
			let size = file.len();
			reply(json!({"size": size}))
		});
		self.route("/v2/files/patch", |state, body| {
			// The Runner answers `layer_gone` for a patch claimed on another volume.
			let layer = body["placement"]["layer_id"].as_str().unwrap_or_default();
			if state.claims.get(layer).map(String::as_str) != body["claim_uid"].as_str()
				|| body["clears"].as_u64().unwrap_or(0) != state.clears
			{
				return error(refusal(409, "layer_gone"));
			}
			let claim = body["claim_id"].as_str().unwrap_or_default().to_owned();
			match state.patch_receipts.get(&claim) {
				Some(Value::Null) => return error(refusal(409, "patch_receipt_incomplete")),
				Some(result) => return reply(result.clone()),
				None if body["apply"] != true => {
					return error(refusal(409, "patch_receipt_unavailable"));
				}
				None => {}
			}
			if std::mem::take(&mut state.patch_request_lost) {
				return error(refusal(409, "file_helper_failed"));
			}
			if std::mem::take(&mut state.patch_stops_midway) {
				state.patch_receipts.insert(claim, Value::Null);
				return error(refusal(409, "file_helper_failed"));
			}
			state.applied_patches += 1;
			let patch = body["patch"].as_str().unwrap_or_default();
			let mut changed = vec![];
			let mut current: Option<String> = None;
			for line in patch.lines() {
				if let Some(path) = line.strip_prefix("*** Add File: ") {
					current = Some(path.to_owned());
					changed.push(path.to_owned());
					state.files.insert(path.to_owned(), vec![]);
				} else if let Some(path) = line.strip_prefix("*** Delete File: ") {
					current = None;
					changed.push(path.to_owned());
					state.files.remove(path);
				} else if let (Some(path), Some(text)) = (&current, line.strip_prefix('+')) {
					let file = state.files.get_mut(path).unwrap();
					file.extend_from_slice(text.as_bytes());
					file.push(b'\n');
				}
			}
			let result = json!({"changed": changed});
			state.patch_receipts.insert(claim, result.clone());
			if std::mem::take(&mut state.patch_reply_lost) {
				return error(refusal(409, "file_helper_failed"));
			}
			reply(result)
		});
	}
}

impl Drop for FakeRunner {
	fn drop(&mut self) {
		if let Some(staging) = &self.staging
			&& let Some(task) = staging.lock().unwrap().take()
		{
			task.abort();
		}
	}
}

/// MSW has no HEAD handler. Serve the small, single-segment Space Base
/// uploads here and forward the rest of this fixture's traffic to MSW. A read
/// reply is held here because MSW answers under a lock all requests share.
async fn staging_endpoint(
	upstream: String,
	state: Arc<Mutex<State>>,
) -> (String, tokio::task::JoinHandle<()>) {
	use http_body_util::{BodyExt as _, Full};
	use hyper::{
		Method, Request, Response,
		body::{Bytes, Incoming},
		server::conn::http1,
		service::service_fn,
	};
	use hyper_util::rt::TokioIo;
	use sha2::{Digest as _, Sha256};

	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let url = format!("http://{}", listener.local_addr().unwrap());
	let client = reqwest::Client::new();
	let task = tokio::spawn(async move {
		while let Ok((stream, _)) = listener.accept().await {
			let client = client.clone();
			let upstream = upstream.clone();
			let state = state.clone();
			let service = service_fn(move |request: Request<Incoming>| {
				let client = client.clone();
				let upstream = upstream.clone();
				let state = state.clone();
				async move {
					let (parts, body) = request.into_parts();
					let bytes = body.collect().await.unwrap().to_bytes();
					if let Some((_, digest)) = parts.uri.path().split_once("/base/blobs/") {
						let mut state = state.lock().unwrap();
						let mut response = Response::builder();
						match parts.method {
							Method::HEAD => {
								let size = state.uploads.get(digest).map(Vec::len);
								response = response.header("Upload-Offset", size.unwrap_or(0));
								if let Some(size) = size {
									response = response.header("Upload-Length", size);
								}
							}
							Method::PATCH => {
								assert_eq!(parts.headers["Upload-Offset"], "0");
								assert_eq!(parts.headers["Upload-Length"], bytes.len().to_string());
								assert_eq!(format!("{:x}", Sha256::digest(&bytes)), digest);
								state.uploads.insert(digest.to_owned(), bytes.to_vec());
								response =
									response.status(204).header("Upload-Offset", bytes.len());
							}
							method => panic!("unexpected staging method {method}"),
						}
						return Ok::<_, reqwest::Error>(
							response.body(Full::new(Bytes::new())).unwrap(),
						);
					}
					let read = parts.uri.path().ends_with("/files/read");
					let reply = client
						.request(parts.method, format!("{upstream}{}", parts.uri))
						.headers(parts.headers)
						.body(bytes)
						.send()
						.await?;
					let mut response = Response::builder().status(reply.status());
					*response.headers_mut().unwrap() = reply.headers().clone();
					let bytes = reply.bytes().await?;
					let held = if read {
						state.lock().unwrap().read_held.take()
					} else {
						None
					};
					if let Some(held) = held {
						// A test that ends early drops the sender, which ends the hold.
						let _ = held.await;
					}
					Ok(response.body(Full::new(bytes)).unwrap())
				}
			});
			tokio::spawn(http1::Builder::new().serve_connection(TokioIo::new(stream), service));
		}
	});
	(url, task)
}
