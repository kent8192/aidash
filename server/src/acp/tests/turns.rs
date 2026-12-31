//! A turn against a Runner that refuses, forgets or hands over its job.
use super::*;
use aidash_domain::{
	ExecutionGeneration, RunKind, external_agent::ExternalAgentSnapshot, notice::Interrupt,
	registry::EntityRef,
};
use aidash_harness::acp::Turn as AcpTurn;
use aidash_integrations::runner::RunnerRefusal;
use aidash_runner_protocol::job::{AcpControl, Call};

/// The status and the body for the request of this name, of which there were `usize` before.
type Answer = fn(&str, usize) -> (u16, Value);

/// A Runner that answers as it was told and remembers in which order it was asked: `submit`,
/// `look` or the action on a job.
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
		let submit = respond.clone();
		let route = Regex::new("/v3/external-agent-jobs$").unwrap();
		server.handle(rest::post(route).respond_with(move |_| submit("submit")));
		let look = respond.clone();
		let route = Regex::new("/v3/external-agent-jobs/[0-9a-f-]+$").unwrap();
		server.handle(rest::get(route).respond_with(move |_| look("look")));
		let route = Regex::new("/v3/external-agent-jobs/[0-9a-f-]+/[a-z]+$").unwrap();
		server.handle(
			rest::post(route)
				.respond_with(move |request| respond(request.url.rsplit('/').next().unwrap())),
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

fn unknown_job() -> (u16, Value) {
	(
		404,
		json!({"code": "operation_not_found", "message": "no such job"}),
	)
}

fn job(status: &str) -> (u16, Value) {
	(200, json!({"operation_id": Uuid::nil(), "status": status}))
}

/// The turn of a Run that goes on with its session and is paid by a subscription.
fn subscribed(ws: WorkspaceId) -> AcpTurn {
	AcpTurn {
		operation: Uuid::new_v4().into(),
		authority: RunAuthority {
			workspace_id: ws,
			task_id: Uuid::new_v4().into(),
			run_id: Uuid::new_v4().into(),
			generation: ExecutionGeneration::FIRST.next().unwrap(),
		},
		role: RunKind::Participant,
		agent: ExternalAgentSnapshot {
			entry: EntityRef {
				id: "visitor".into(),
				version: "1.0.0".into(),
			},
			harness: Harness::ClaudeCode,
			model: Some("claude-opus".into()),
			connection_id: None,
			guidance: None,
		},
		auth_mode: ExternalAgentAuthMode::SubscriptionOAuth,
		uses: Default::default(),
		session: Some(("s1".into(), Uuid::new_v4().into())),
		work: None,
		prompt: "Compare the editions.".into(),
		started_at: Utc::now(),
	}
}

async fn take(store: &Store, turn: AcpTurn) -> app::Result<()> {
	test_root(async |outside| jobs::take_turn(store, outside, turn).await).await
}

/// It is busy at first, and another instance of it takes the job over, which has no token.
fn hands_over(step: &str, before: usize) -> (u16, Value) {
	match (step, before) {
		("look", 0 | 1) => unknown_job(),
		("look", 2) => {
			let (status, mut found) = job("accepted");
			found["awaiting_control"] = json!(true);
			(status, found)
		}
		("submit", 0) => (
			503,
			json!({"code": "runner_unavailable", "message": "starting"}),
		),
		("submit", _) => job("accepted"),
		("control", _) => job("running"),
		("ack", _) => (
			500,
			json!({"code": "runner_internal_error", "message": "lost its disk"}),
		),
		_ => job("completed"),
	}
}

#[tokio::test]
async fn a_job_goes_on_when_its_runner_was_busy_and_then_lost_the_token() {
	let (_db, mut store, ws, _) = workspace().await;
	let scripted = Scripted::start(hands_over).await;
	store.runner = Some(scripted.runner.clone());
	let tenant = test_root(async |outside| tenant_of(&store, outside, ws).await).await;
	let turn = subscribed(ws);

	// That the Runner could not take note of the end is no reason to lose the turn.
	take(&store, turn.clone()).await.unwrap();
	assert_eq!(
		scripted.steps(),
		[
			"look", "submit", "look", "submit", "look", "control", "look", "ack"
		]
	);

	let (_, submitted) = scripted.sent("/external-agent-jobs");
	let submitted: JobRequest = serde_json::from_str(&submitted).unwrap();
	assert_eq!(submitted.operation_id, turn.operation.get());
	assert_eq!(submitted.tenant, Some(tenant.to_string()));
	// All jobs of one account share a lock, and none of them gets a key.
	assert_eq!(
		submitted.profile_id,
		jobs::profile_id(&format!("acp:{tenant}:claude_code"))
	);
	assert!(submitted.job.gateway.is_none());
	let Call::Prompt { model, session, .. } = submitted.job.request else {
		panic!("a turn is a prompt");
	};
	assert_eq!(
		(model.as_deref(), session.as_deref()),
		(Some("claude-opus"), Some("s1"))
	);

	let (address, control) = scripted.sent("/control");
	assert!(address.contains(&turn.operation.to_string()), "{address}");
	let control: AcpControl = serde_json::from_str(&control).unwrap();
	assert_eq!(control.url, submitted.control.unwrap().url);
	let claims = tokens::verify_run(
		&store,
		tokens::Purpose::Control,
		&control.token,
		turn.operation,
	);
	assert_eq!(claims.unwrap().authority(), turn.authority);
}

fn refuses(step: &str, _: usize) -> (u16, Value) {
	match step {
		"look" => unknown_job(),
		_ => (
			422,
			json!({"code": "invalid_request", "message": "no such harness"}),
		),
	}
}

fn forgets(step: &str, _: usize) -> (u16, Value) {
	match step {
		"look" => unknown_job(),
		_ => job("accepted"),
	}
}

/// A job that was refused never started, so its turn is not lost and can be taken again. One that
/// the Runner had and forgot is over.
#[rstest]
#[case::refused(refuses, Some(422), &["look", "submit"])]
#[case::forgotten(forgets, None, &["look", "submit", "look", "ack"])]
#[tokio::test]
async fn a_worker_tells_a_job_that_never_started_from_one_that_is_gone(
	#[case] answer: Answer,
	#[case] refusal: Option<u16>,
	#[case] steps: &[&str],
) {
	let (_db, mut store, ws, _) = workspace().await;
	let scripted = Scripted::start(answer).await;
	store.runner = Some(scripted.runner.clone());
	let ended = take(&store, subscribed(ws)).await;
	let refused = ended.map_err(|error| RunnerRefusal::of(&error).map(|refusal| refusal.status));
	assert_eq!(refused, refusal.map_or(Ok(()), |status| Err(Some(status))));
	assert_eq!(scripted.steps(), steps);
}

/// The first request to end the job fails.
fn is_deaf_once(step: &str, before: usize) -> (u16, Value) {
	match (step, before) {
		("look", 0) => unknown_job(),
		("cancel", 0) => (
			503,
			json!({"code": "runner_unavailable", "message": "starting"}),
		),
		("cancel", _) => job("cancelled"),
		_ => job("running"),
	}
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_worker_that_is_interrupted_ends_the_job_even_if_the_runner_fails_once() {
	let (_db, mut store, ws, person) = workspace().await;
	let scripted = Scripted::start(is_deaf_once).await;
	store.runner = Some(scripted.runner.clone());
	visited(&store, ws, person).await;
	let worker = crate::worker::single(&store, watch::channel(false).1).unwrap();
	let (interrupt, listen) = watch::channel(None);
	let execution: Execution = tokio::spawn(async move {
		test_root(async |outside| worker.execute_next(outside, ws, listen).await).await
	});
	scripted.until("submit", 1).await;

	interrupt.send(Some(Interrupt::Stopped)).unwrap();
	let (_, phase) = finished(execution).await;
	assert_eq!(phase, RunPhase::Stopped);
	scripted.until("cancel", 2).await;
	let (_, submitted) = scripted.sent("/external-agent-jobs");
	let submitted: JobRequest = serde_json::from_str(&submitted).unwrap();
	let (address, _) = scripted.sent("/cancel");
	let operation = submitted.operation_id;
	assert_eq!(
		address,
		format!("/v3/external-agent-jobs/{operation}/cancel")
	);
}
