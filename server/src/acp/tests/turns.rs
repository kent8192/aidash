//! An Execution Pod ACP turn against a Runner that refuses, forgets, or cancels its operation.
use super::*;
use aidash_domain::{
	RunKind, external_agent::ExternalAgentSnapshot, notice::Interrupt, registry::EntityRef,
};
use aidash_harness::{acp::Turn as AcpTurn, recovery::ScratchStorage as _};
use aidash_integrations::runner::RunnerRefusal;
use aidash_runner_protocol::task::TaskRequest;

/// The status and the body for the request of this name, of which there were `usize` before.
type Answer = fn(&str, usize) -> (u16, Value);

/// A Runner that answers as it was told and remembers in which order it was asked:
/// `start`, `status`, `cancel` on `/v2/acp/*` (and `submit`/`look`/`ack` on `/v3/external-agent-jobs`).
pub(super) struct Scripted {
	pub(super) runner: Runner,
	steps: watch::Receiver<Vec<String>>,
	server: MockServiceWorker,
	_front: Fixture,
}

impl Scripted {
	pub(super) async fn start(answer: Answer) -> Self {
		let (log, steps) = watch::channel(Vec::<String>::new());
		let log = Arc::new(log);
		let respond = move |step: &str| {
			let mut before = 0;
			log.send_modify(|seen| {
				before = seen.iter().filter(|other| other.as_str() == step).count();
				seen.push(step.to_owned());
			});
			let (status, body) = answer(step, before);
			MockResponse::json(body).with_status(status)
		};
		let server = MockServiceWorker::new();

		// Auth-job routes (`/v3/external-agent-jobs`) for `accounts.rs`.
		let submit = respond.clone();
		let route = Regex::new("/v3/external-agent-jobs$").unwrap();
		server.handle(rest::post(route).respond_with(move |_| submit("submit")));
		let look = respond.clone();
		let route = Regex::new("/v3/external-agent-jobs/[0-9a-f-]+$").unwrap();
		server.handle(rest::get(route).respond_with(move |_| look("look")));
		let auth_action = respond.clone();
		let route = Regex::new("/v3/external-agent-jobs/[0-9a-f-]+/[a-z]+$").unwrap();
		server.handle(
			rest::post(route)
				.respond_with(move |request| auth_action(request.url.rsplit('/').next().unwrap())),
		);

		// Execution Pod infrastructure routes.
		server.handle(
			rest::post(Regex::new("/pods/ensure$").unwrap()).respond_with(|request| {
				let ask: Value = request.body_json().unwrap();
				let pod_gen = ask["placement"]["pod_generation"].as_u64().unwrap_or(1);
				MockResponse::json(json!({
					"protocol": "aidash-runner/3",
					"pod": "pod",
					"claim": "claim",
					"pod_uid": format!("uid-{pod_gen}"),
					"node": "node-1",
					"reused": false,
				}))
			}),
		);
		server.handle(
			rest::post(Regex::new("/pods/suspend$").unwrap()).respond_with(|_| {
				MockResponse::json(json!({"outcome": "suspended", "terminated": 0, "reason": null}))
			}),
		);
		server.handle(
			rest::post(Regex::new("/pods/renew$").unwrap()).respond_with(|request| {
				let ask: Value = request.body_json().unwrap();
				MockResponse::json(json!({"lease_expires_at": ask["lease_expires_at"]}))
			}),
		);
		server.handle(
			rest::post(Regex::new("/pods/stop$").unwrap()).respond_with(|_| {
				MockResponse::json(json!({"gone": false, "stopped": true, "deleted": false}))
			}),
		);
		server.handle(
			rest::post(Regex::new("/pods/delete$").unwrap()).respond_with(|_| {
				MockResponse::json(json!({"gone": false, "stopped": false, "deleted": true}))
			}),
		);
		server.handle(
			rest::post(Regex::new("/pods/retire$").unwrap())
				.respond_with(|_| MockResponse::json(json!({"stopped": [1]}))),
		);
		server.handle(
			rest::post(Regex::new("/files/manifest$").unwrap()).respond_with(|_| {
				MockResponse::json(json!({
					"files": [],
					"skipped_symlinks": [],
					"truncated": false,
				}))
			}),
		);
		server.handle(
			rest::post(Regex::new("/files/usage$").unwrap())
				.respond_with(|_| MockResponse::json(json!({"bytes": 0, "root_bytes": 0}))),
		);
		for unsupported in [
			"/packages$",
			"/scratch/fingerprint$",
			"/scratch/archive$",
			"/scratch/restore$",
		] {
			server.handle(
				rest::post(Regex::new(unsupported).unwrap()).respond_with(|_| {
					MockResponse::json(json!({
						"code": "route_not_found",
						"message": "not implemented in mock",
					}))
					.with_status(404)
				}),
			);
		}

		// Execution Pod ACP routes (`/v3/tasks/{task}/acp/{start,status,cancel}`).
		let acp_start = respond.clone();
		server.handle(
			rest::post(Regex::new("/acp/start$").unwrap())
				.respond_with(move |_| acp_start("start")),
		);
		let acp_status = respond.clone();
		server.handle(
			rest::post(Regex::new("/acp/status$").unwrap())
				.respond_with(move |_| acp_status("status")),
		);
		let acp_cancel = respond;
		server.handle(
			rest::post(Regex::new("/acp/cancel$").unwrap())
				.respond_with(move |_| acp_cancel("cancel")),
		);

		server.start().await;
		let front = Fixture::new(&server.url()).await;
		let runner = Runner::at(RunnerHttp {
			endpoint: front.endpoint.clone(),
			tls: front.tls(),
		});
		Self {
			runner,
			steps,
			server,
			_front: front,
		}
	}

	pub(super) fn steps(&self) -> Vec<String> {
		self.steps.borrow().to_vec()
	}

	/// Wait until it was asked for `step` so many times.
	async fn until(&self, step: &str, count: usize) {
		let mut steps = self.steps.clone();
		let is_there = |seen: &Vec<String>| seen.iter().filter(|s| s.as_str() == step).count();
		tokio::time::timeout(PATIENCE, steps.wait_for(|seen| is_there(seen) >= count))
			.await
			.expect("a request to the Runner")
			.unwrap();
	}

	/// The address and the body of the last request whose address ends with `end`.
	fn sent(&self, end: &str) -> (String, String) {
		let calls = self.server.all_calls();
		let call = calls.iter().rev().find(|call| call.url.ends_with(end));
		let call = call.expect("a request to the Runner");
		(call.url.clone(), call.body.clone().unwrap_or_default())
	}
}

fn job(status: &str) -> (u16, Value) {
	(200, json!({"operation_id": Uuid::nil(), "status": status}))
}

/// Start a real Run with a held lease and mounted Scratch volume, and build an `AcpTurn` for it.
async fn leased_turn(store: &Store, ws: WorkspaceId, person: IdentityId) -> AcpTurn {
	let task = visited(store, ws, person).await;
	let auth = state(store, ws, move |state, now| {
		let run = *state.task(task)?.runs.keys().next().unwrap();
		state.acquire(task, run, "worker", chrono::Duration::minutes(5), now)
	})
	.await;
	test_root(async |outside| {
		store.mount(outside, auth, None).await.unwrap();
	})
	.await;
	AcpTurn {
		operation: Uuid::new_v4().into(),
		authority: auth,
		role: RunKind::Participant,
		agent: ExternalAgentSnapshot {
			entry: EntityRef {
				id: "visitor".into(),
				version: "1.0.0".into(),
			},
			harness: Harness::ClaudeCode,
			model: Some("claude-opus".into()),
			connection_id: Some(Uuid::new_v4().into()),
			guidance: None,
		},
		auth_mode: ExternalAgentAuthMode::ApiKeyGateway,
		uses: Default::default(),
		session: Some(("s1".into(), Uuid::new_v4().into())),
		work: None,
		prompt: "Compare the editions.".into(),
		started_at: Utc::now(),
		subscription_credential_generation: None,
		rejected_subscription_generation: None,
	}
}

async fn take(store: &Store, turn: AcpTurn) -> app::Result<()> {
	test_root(async |outside| jobs::take_turn(store, outside, turn).await).await
}

/// The Runner is busy once on `acp/start`, then reports `running` and `completed`.
fn retries_start(step: &str, before: usize) -> (u16, Value) {
	match (step, before) {
		("start", 0) => (
			503,
			json!({"code": "runner_unavailable", "message": "starting"}),
		),
		("start", _) => job("running"),
		("status", 0) => job("running"),
		_ => job("completed"),
	}
}

#[tokio::test]
async fn a_turn_retries_start_when_the_runner_is_busy_and_sends_gateway_and_control() {
	let (_db, mut store, ws, person) = workspace().await;
	let scripted = Scripted::start(retries_start).await;
	store.runner = Some(scripted.runner.clone());
	let turn = leased_turn(&store, ws, person).await;

	take(&store, turn.clone()).await.unwrap();
	assert_eq!(scripted.steps(), ["start", "start", "status", "status"]);

	let (_, body) = scripted.sent("/acp/start");
	let envelope: TaskRequest<AcpStart> = serde_json::from_str(&body).unwrap();
	let started = envelope.request;
	assert_eq!(started.operation_id, turn.operation.get());
	assert_eq!(started.harness, "claude_code");
	assert!(started.gateway.is_some());
	let claims = tokens::verify_run(
		&store,
		tokens::Purpose::Control,
		&started.control.token,
		turn.operation,
	);
	assert_eq!(claims.unwrap().authority(), turn.authority);
}

fn refuses(step: &str, _: usize) -> (u16, Value) {
	match step {
		"start" => (
			422,
			json!({"code": "invalid_request", "message": "no such harness"}),
		),
		_ => job("absent"),
	}
}

fn forgets(step: &str, _: usize) -> (u16, Value) {
	match step {
		"start" => job("running"),
		_ => job("absent"),
	}
}

fn interrupted(step: &str, _: usize) -> (u16, Value) {
	match step {
		"start" => job("running"),
		_ => job("interrupted"),
	}
}

/// A turn refused on start never ran (error returned); one that disappears or is interrupted
/// finishes cleanly so harness recovery can inspect it.
#[rstest]
#[case::refused(refuses, Some(422), &["start"])]
#[case::forgotten(forgets, None, &["start", "status"])]
#[case::interrupted(interrupted, None, &["start", "status"])]
#[tokio::test]
async fn a_worker_tells_a_turn_that_never_started_from_one_that_ended(
	#[case] answer: Answer,
	#[case] refusal: Option<u16>,
	#[case] steps: &[&str],
) {
	let (_db, mut store, ws, person) = workspace().await;
	let scripted = Scripted::start(answer).await;
	store.runner = Some(scripted.runner.clone());
	let turn = leased_turn(&store, ws, person).await;
	let ended = take(&store, turn).await;
	let refused = ended.map_err(|error| RunnerRefusal::of(&error).map(|refusal| refusal.status));
	assert_eq!(refused, refusal.map_or(Ok(()), |status| Err(Some(status))));
	assert_eq!(scripted.steps(), steps);
}

/// The first request to cancel the turn fails with 503.
fn is_deaf_once(step: &str, before: usize) -> (u16, Value) {
	match (step, before) {
		("cancel", 0) => (
			503,
			json!({"code": "runner_unavailable", "message": "starting"}),
		),
		("cancel", _) => job("cancelled"),
		_ => job("running"),
	}
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_worker_that_is_interrupted_cancels_the_pod_turn_even_if_the_runner_fails_once() {
	let (_db, mut store, ws, person) = workspace().await;
	let scripted = Scripted::start(is_deaf_once).await;
	store.runner = Some(scripted.runner.clone());
	visited(&store, ws, person).await;
	let worker = crate::worker::single(&store, watch::channel(false).1).unwrap();
	let (interrupt, listen) = watch::channel(None);
	let execution: Execution = tokio::spawn(async move {
		test_root(async |outside| worker.execute_next(outside, ws, listen).await).await
	});
	scripted.until("start", 1).await;

	interrupt.send(Some(Interrupt::Stopped)).unwrap();
	let (_, phase) = finished(execution).await;
	assert_eq!(phase, RunPhase::Stopped);
	scripted.until("cancel", 2).await;
	let (_, start_body) = scripted.sent("/acp/start");
	let envelope: TaskRequest<AcpStart> = serde_json::from_str(&start_body).unwrap();
	let started = envelope.request;
	let (_, cancel_body) = scripted.sent("/acp/cancel");
	let cancel_env: Value = serde_json::from_str(&cancel_body).unwrap();
	assert_eq!(
		cancel_env["operation_id"],
		json!(started.operation_id.to_string())
	);
}

/// H4: Once `acp/start` suffers an ambiguous transient failure (503/timeout), a later
/// `pod_discarded` (pod gone) must NOT return `Err(Refused)` / `ProvenUnqueued`: the turn
/// may already have executed before the Pod died, so `take_turn` returns `Ok(())` (`End::PodLost`).
#[tokio::test]
async fn pod_loss_after_ambiguous_start_failure_counts_as_lost_not_refused() {
	fn ambiguous_then_gone(step: &str, before: usize) -> (u16, Value) {
		match (step, before) {
			("start", 0) => (
				503,
				json!({"code": "runner_unavailable", "message": "response lost"}),
			),
			("start", _) => (409, json!({"code": "pod_discarded", "message": "pod died"})),
			_ => job("absent"),
		}
	}
	let (_db, mut store, ws, person) = workspace().await;
	let scripted = Scripted::start(ambiguous_then_gone).await;
	store.runner = Some(scripted.runner.clone());
	let turn = leased_turn(&store, ws, person).await;
	let result = take(&store, turn).await;
	assert!(
		result.is_ok(),
		"pod loss after ambiguous acp/start must be treated as Lost (Ok), not ProvenUnqueued refusal: {result:?}"
	);
	assert_eq!(scripted.steps(), &["start", "start"]);
}

/// H6: A terminal `acp/status` carrying `stop_reason: "pod_oom"` routes through
/// `finish_pod_lost` (recording mid-lease loss) instead of attempting post-turn mirror sync.
#[tokio::test]
async fn acp_status_with_pod_oom_stop_reason_triggers_pod_loss_path() {
	fn oom_end(step: &str, _: usize) -> (u16, Value) {
		match step {
			"start" => job("running"),
			"status" => (
				200,
				json!({
					"operation_id": Uuid::nil(),
					"status": "failed",
					"exit_code": 137,
					"stop_reason": "pod_oom",
				}),
			),
			_ => job("absent"),
		}
	}
	let (_db, mut store, ws, person) = workspace().await;
	let scripted = Scripted::start(oom_end).await;
	store.runner = Some(scripted.runner.clone());
	let turn = leased_turn(&store, ws, person).await;
	let auth = turn.authority;
	assert!(take(&store, turn).await.is_ok());
	assert_eq!(scripted.steps(), &["start", "status"]);
	// Confirm post-turn mirror sync (`files/manifest` or `scratch/archive`) was NOT called
	// after `pod_oom`; instead `finish_pod_lost` persisted `PodReason::OutOfMemory`.
	let calls = scripted.server.all_calls();
	let start_idx = calls
		.iter()
		.position(|call| call.url.ends_with("/acp/start"))
		.expect("acp/start should have been called");
	assert!(
		calls[start_idx + 1..].iter().all(|call| {
			!call.url.ends_with("/files/manifest") && !call.url.ends_with("/scratch/archive")
		}),
		"post-turn sync should not run after pod_oom: {:?}",
		calls[start_idx + 1..]
			.iter()
			.map(|c| c.url.as_str())
			.collect::<Vec<_>>()
	);
	let pod = test_root(async |outside| {
		store
			.get_execution_pod(outside, auth.workspace_id, auth.run_id)
			.await
			.unwrap()
			.expect("execution pod row should exist")
	})
	.await;
	assert_eq!(pod.state, aidash_domain::RunPodState::Releasing);
	assert_eq!(pod.reason, aidash_domain::PodReason::OutOfMemory);
}

/// M-R2-02: Terminal `acp/status` with `stop_reason: "pod_evicted"` persists `PodReason::Evicted`.
#[tokio::test]
async fn acp_status_with_pod_evicted_stop_reason_persists_evicted_reason() {
	fn evicted_end(step: &str, _: usize) -> (u16, Value) {
		match step {
			"start" => job("running"),
			"status" => (
				200,
				json!({
					"operation_id": Uuid::nil(),
					"status": "interrupted",
					"stop_reason": "pod_evicted",
				}),
			),
			_ => job("absent"),
		}
	}
	let (_db, mut store, ws, person) = workspace().await;
	let scripted = Scripted::start(evicted_end).await;
	store.runner = Some(scripted.runner.clone());
	let turn = leased_turn(&store, ws, person).await;
	let auth = turn.authority;
	assert!(take(&store, turn).await.is_ok());
	assert_eq!(scripted.steps(), &["start", "status"]);
	let pod = test_root(async |outside| {
		store
			.get_execution_pod(outside, auth.workspace_id, auth.run_id)
			.await
			.unwrap()
			.expect("execution pod row should exist")
	})
	.await;
	assert_eq!(pod.state, aidash_domain::RunPodState::Releasing);
	assert_eq!(pod.reason, aidash_domain::PodReason::Evicted);
}

/// M-R2-01: After an ambiguous `acp/start` failure (503) followed by a final refusal (422),
/// the Worker MUST fence with `acp/cancel` (not `acp/status`): ONLY a tombstone (`cancelled` +
/// `unknown: true`) proves unqueued (`Err`), whereas a cancelled-after-start reply (`unknown: null`)
/// counts as lost (`Ok`).
#[tokio::test]
async fn ambiguous_start_then_final_refusal_fences_with_cancel_tombstone() {
	fn tombstone_cancel(step: &str, before: usize) -> (u16, Value) {
		match (step, before) {
			("start", 0) => (
				503,
				json!({"code": "runner_unavailable", "message": "timeout"}),
			),
			("start", _) => (
				422,
				json!({"code": "invalid_request", "message": "refused"}),
			),
			("cancel", _) => (
				200,
				json!({"operation_id": Uuid::nil(), "status": "cancelled", "unknown": true}),
			),
			_ => job("absent"),
		}
	}
	fn already_ran_cancel(step: &str, before: usize) -> (u16, Value) {
		match (step, before) {
			("start", 0) => (
				503,
				json!({"code": "runner_unavailable", "message": "timeout"}),
			),
			("start", _) => (
				422,
				json!({"code": "invalid_request", "message": "refused"}),
			),
			("cancel", _) => (
				200,
				json!({"operation_id": Uuid::nil(), "status": "cancelled"}),
			),
			_ => job("absent"),
		}
	}

	let (_db, mut store, ws, person) = workspace().await;
	let scripted = Scripted::start(tombstone_cancel).await;
	store.runner = Some(scripted.runner.clone());
	let turn = leased_turn(&store, ws, person).await;
	let refused = take(&store, turn).await;
	assert!(
		refused.is_err(),
		"proven tombstone cancel (unknown=true) must return Refused error"
	);
	assert_eq!(scripted.steps(), &["start", "start", "cancel"]);

	let (_db2, mut store2, ws2, person2) = workspace().await;
	let scripted2 = Scripted::start(already_ran_cancel).await;
	store2.runner = Some(scripted2.runner.clone());
	let turn2 = leased_turn(&store2, ws2, person2).await;
	let lost = take(&store2, turn2).await;
	assert!(
		lost.is_ok(),
		"non-tombstone cancel (unknown!=true) means the delayed start ran; must count as Lost (Ok): {lost:?}"
	);
	assert_eq!(scripted2.steps(), &["start", "start", "cancel"]);
}
