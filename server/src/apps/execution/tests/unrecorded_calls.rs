//! A started call whose Run will never come back to it becomes an Unrecorded Call (#1195):
//! when the Run ends or resumes thinking past a call. A Run that can come back to
//! the call keeps it `STARTED`.
use super::Store;
use super::targeted_leases::run_fixtures::{self, run};
use crate::apps::execution::models::{
	HumanRequest, LostCall, LostOutcome, Run as Record, RunLease,
	states::{RunControl, RunPhase},
};
use crate::apps::execution::tests::native_database::{DatabaseFixture, database};
use crate::database::fixture::PoolFixture as _;
use crate::domain::{
	FailureTarget, RecoveryState, ResumeState, RunState, TerminalState, WaitingState,
};
use aidash_application::tenancy::TEST_FIXTURE;
use aidash_domain::{TaskStatus, lost_call::ConfirmedOutcome};
use chrono::{Duration, Utc};
use reinhardt::db::orm::Model;
use rstest::rstest;
use serde_json::json;
use uuid::Uuid;

fn unrecorded(moved_on: bool) -> Vec<aidash_domain::run_state::UnrecordedCall> {
	vec![aidash_domain::run_state::UnrecordedCall {
		tool: "workspace_write".into(),
		moved_on,
	}]
}

struct World {
	store: Store,
	id: Uuid,
	worker: Uuid,
	_database: DatabaseFixture,
}

/// A Run leased by `worker` with two started calls: `unsafe` of a tool that is not
/// replay-safe and `safe` of one that is.
async fn world(database: DatabaseFixture, run: Record) -> World {
	let store = Store::from_pool(
		database.connection.clone().into_postgres().unwrap(),
		aidash_domain::nodes::DeploymentId::parse("aidash://unrecorded-calls-test").unwrap(),
	)
	.await
	.unwrap();
	database.tenant("acme").await;
	let state = RunState::ToolCall(Box::default());
	let worker = Uuid::new_v4();
	let record = Record {
		phase: serde_json::from_value::<RunPhase>(json!(state.phase())).unwrap(),
		control: RunControl::Active,
		pending: run_fixtures::pending(state, RecoveryState::default()).into(),
		lease_owner: Some(worker),
		..run
	};
	let mut db = database.lease.handle();
	Record::objects()
		.create_with_conn(&mut db, &record)
		.await
		.unwrap();
	RunLease::objects()
		.create_with_conn(
			&mut db,
			&RunLease {
				run_id: record.id,
				tenant: record.tenant.clone(),
				owner: worker,
				until: Utc::now() + Duration::minutes(1),
			},
		)
		.await
		.unwrap();
	let world = World {
		id: record.id,
		store,
		worker,
		_database: database,
	};
	let leased = world.run().await;
	for (key, tool, replay_safe) in [
		("unsafe", "workspace_write", false),
		("safe", "thread_read", true),
	] {
		world
			.store
			.invocation_start(
				&TEST_FIXTURE,
				&leased,
				worker,
				&world.key(key),
				tool,
				&json!({}),
				replay_safe,
			)
			.await
			.unwrap();
	}
	world
}

impl World {
	fn key(&self, name: &str) -> String {
		format!("{}:{name}", self.id)
	}
	async fn run(&self) -> crate::domain::Run {
		crate::database::test_root(async |outside| {
			self.store.run(outside, &TEST_FIXTURE, self.id).await
		})
		.await
		.unwrap()
	}
	async fn save(&self, state: RunState, kind: aidash_domain::run_state::RunEventKind) {
		let mut run = self.run().await;
		run.state = state;
		self.store
			.save_run(&TEST_FIXTURE, &run, self.worker, kind)
			.await
			.unwrap();
	}
	/// A person's request the Run waits on, as recovery opens for a missing connection.
	async fn request(&self) -> Uuid {
		let run = self.run().await;
		self.store
			.human_request(
				&TEST_FIXTURE,
				&run,
				aidash_domain::oauth_connections::CONNECTION_REQUEST_KIND,
				"Connect the account.",
				&format!("{}:failure:connection", self.id),
			)
			.await
			.unwrap()
			.id
	}
	async fn statuses(&self) -> Vec<String> {
		let mut statuses = Vec::new();
		for key in ["unsafe", "safe"] {
			statuses.push(
				sqlx::query_scalar::<_, String>(
					"SELECT status FROM invocations WHERE idempotency_key = $1",
				)
				.bind(self.key(key))
				.fetch_one(self.store.pool.fixture_driver())
				.await
				.unwrap(),
			);
		}
		statuses
	}
	async fn unrecorded(&self) -> Vec<aidash_domain::run_state::UnrecordedCall> {
		self.run().await.causes.unrecorded_calls
	}
}

#[rstest]
#[tokio::test]
async fn a_run_failed_by_an_internal_tool_error_leaves_its_calls_unrecorded(
	#[future] database: DatabaseFixture,
	run: Record,
) {
	// Arrange: an internal error in `tool.invoke` is not retried, so recovery sends the
	// Run to failure delivery. Its calls stay started until the Run actually ends.
	let world = world(database.await, run).await;
	world
		.save(
			RunState::Waiting(Box::new(WaitingState::FailureDelivery {
				target: FailureTarget::Failed,
				wake_at: Utc::now() - Duration::seconds(1),
				last_delivery_error: None,
			})),
			aidash_domain::run_state::RunEventKind::FailurePending,
		)
		.await;
	assert_eq!(world.statuses().await, ["STARTED", "STARTED"]);
	let claim = Uuid::new_v4();
	let delivery = world
		.store
		.claim_failure_delivery(claim, 30)
		.await
		.unwrap()
		.unwrap();

	// Act
	world
		.store
		.finish_failure_delivery(&TEST_FIXTURE, &delivery, claim, Ok(TaskStatus::Failed))
		.await
		.unwrap();

	// Assert: only the call that is not replay-safe is listed on the Run.
	assert_eq!(world.statuses().await, ["UNRECORDED", "UNRECORDED"]);
	assert_eq!(world.unrecorded().await, unrecorded(false));
}

#[rstest]
#[tokio::test]
async fn a_run_that_ends_in_its_own_save_leaves_its_calls_unrecorded(
	#[future] database: DatabaseFixture,
	run: Record,
) {
	// Arrange
	let world = world(database.await, run).await;

	// Act
	world
		.save(
			RunState::Cancelled(TerminalState {}),
			aidash_domain::run_state::RunEventKind::Cancelled,
		)
		.await;

	// Assert
	assert_eq!(world.statuses().await, ["UNRECORDED", "UNRECORDED"]);
	assert_eq!(world.unrecorded().await, unrecorded(false));
}

/// What a Migration reads about an ended Run: every change nobody learned the
/// outcome of, and whether a person still has to say what happened.
#[rstest]
#[case::recorded_nowhere("STARTED", LostOutcome::Unrecorded)]
#[case::left_uncertain("UNCERTAIN", LostOutcome::Uncertain)]
// A refusal on a retry: the result is uncertain under the refusal's own code.
#[case::finished_uncertain("COMPLETED", LostOutcome::Unrecorded)]
#[tokio::test]
async fn an_ended_run_names_the_changes_without_an_outcome(
	#[future] database: DatabaseFixture,
	run: Record,
	#[case] status: &str,
	#[case] outcome: LostOutcome,
) {
	let world = world(database.await, run).await;
	sqlx::query(
		"UPDATE invocations SET status = $2, result = CASE WHEN $2 = 'COMPLETED' \
		 THEN jsonb_build_object('status', 'uncertain', 'error', jsonb_build_object('code', 'refused')) \
		 ELSE result END WHERE run_id = $1",
	)
	.bind(world.id)
	.bind(status)
	.execute(world.store.pool.fixture_driver())
	.await
	.unwrap();
	let named = async || {
		let mut tx = world.store.pool.begin(&TEST_FIXTURE).await.unwrap();
		crate::apps::execution::models::Invocation::without_outcome(&mut *tx, &[world.id])
			.await
			.unwrap()
	};
	world
		.save(
			RunState::Cancelled(TerminalState {}),
			aidash_domain::run_state::RunEventKind::Cancelled,
		)
		.await;
	// The replay-safe call is not listed.
	assert_eq!(
		named().await,
		[LostCall {
			run: world.id,
			key: world.key("unsafe"),
			tool: "workspace_write".into(),
			outcome,
		}]
	);
}

/// A person confirms the outcome of an Uncertain Call only by answering a
/// question the host tied to that very call. What a question or an answer says
/// about another call counts for nothing, and neither does an unknown outcome
/// or the host's own closing of a request.
#[rstest]
#[tokio::test]
async fn only_a_person_confirms_an_uncertain_call_and_only_that_one(
	#[future] database: DatabaseFixture,
	run: Record,
) {
	let world = world(database.await, run).await;
	let run = world.run().await;
	let (first, second) = (world.key("unsafe"), world.key("unsafe-2"));
	let confirmed = async |call: &str| {
		let mut tx = world.store.pool.begin(&TEST_FIXTURE).await.unwrap();
		HumanRequest::confirmed_outcome(&mut *tx, call)
			.await
			.unwrap()
	};
	// Both calls are named in every question, as the prompt of one that asks
	// about them together would.
	let prompt = format!("What became of call {first} and of call {second}?");
	let ask = async |key: String| {
		world
			.store
			.human_request(&TEST_FIXTURE, &run, "CONFIRMATION", &prompt, &key)
			.await
			.unwrap()
			.id
	};
	let answer = async |request: Uuid, response: serde_json::Value| {
		world
			.store
			.answer(&TEST_FIXTURE, request, response)
			.await
			.map(|_| ())
	};

	let untied = ask(world.key("other")).await;
	answer(untied, json!({"outcome":"happened"})).await.unwrap();
	assert_eq!(confirmed(&first).await, None, "no call was asked about");

	let closed = ask(HumanRequest::lost_call_key(&first, "closed")).await;
	assert_eq!(confirmed(&first).await, None, "nobody answered yet");
	world
		.store
		.close_human_request(&TEST_FIXTURE, closed, json!({"answered":false}))
		.await
		.unwrap();
	assert_eq!(confirmed(&first).await, None, "the host closed it");

	let unknown = ask(HumanRequest::lost_call_key(&first, "unknown")).await;
	answer(unknown, json!({"outcome":"unknown"})).await.unwrap();
	assert_eq!(confirmed(&first).await, None, "the person does not know");

	let asked = ask(HumanRequest::lost_call_key(&first, "asked")).await;
	let text = json!("The first happened, the second is unknown.");
	assert!(matches!(
		answer(asked, text).await,
		Err(crate::Error::Invalid(_))
	));
	answer(
		asked,
		json!({"outcome":"happened","note":"The page is online."}),
	)
	.await
	.unwrap();
	let happened = ConfirmedOutcome::Happened {
		note: Some("The page is online.".into()),
	};
	assert_eq!(confirmed(&first).await, Some((world.id, happened)));
	assert_eq!(confirmed(&second).await, None, "the other call stays open");

	// The call's own Run asks for the result while it still waits for it.
	let own = ask(format!("{second}:reconcile")).await;
	answer(own, json!({"result":"online"})).await.unwrap();
	assert_eq!(
		confirmed(&second).await,
		Some((world.id, ConfirmedOutcome::Result(json!("online"))))
	);
}

#[rstest]
#[tokio::test]
async fn a_run_that_thinks_again_past_a_failed_call_leaves_its_calls_unrecorded(
	#[future] database: DatabaseFixture,
	run: Record,
) {
	// Arrange
	let world = world(database.await, run).await;

	// Act: recovery waits for a connection and resumes the Run in Thinking.
	world
		.save(
			RunState::Waiting(Box::new(WaitingState::Human {
				request_id: world.request().await,
				answer_by: None,
				resume: ResumeState::Thinking(Default::default()),
			})),
			aidash_domain::run_state::RunEventKind::FailureDeferredForConnection,
		)
		.await;

	// Assert
	assert_eq!(world.statuses().await, ["UNRECORDED", "UNRECORDED"]);
	assert_eq!(world.unrecorded().await, unrecorded(true));
	// A late completion must not replace the evidence left by moving on.
	let mut tx = world
		.store
		.pool
		.begin(&TEST_FIXTURE)
		.await
		.unwrap()
		.into_executor()
		.await
		.unwrap();
	assert!(
		!crate::apps::execution::models::Invocation::complete(
			tx.as_mut(),
			world.id,
			&world.key("unsafe"),
			&json!("late"),
			false
		)
		.await
		.unwrap()
	);
	tx.commit().await.unwrap();
	assert_eq!(world.statuses().await[0], "UNRECORDED");
}

#[rstest]
#[tokio::test]
async fn a_run_that_can_come_back_to_its_calls_keeps_them_started(
	#[future] database: DatabaseFixture,
	run: Record,
) {
	// Arrange
	let world = world(database.await, run).await;

	// Act: the Run waits and will make the same calls again when it resumes.
	world
		.save(
			RunState::Waiting(Box::new(WaitingState::Human {
				request_id: world.request().await,
				answer_by: None,
				resume: ResumeState::ToolCall(Box::default()),
			})),
			aidash_domain::run_state::RunEventKind::Waiting,
		)
		.await;

	// Assert
	assert_eq!(world.statuses().await, ["STARTED", "STARTED"]);
	assert!(world.unrecorded().await.is_empty());
}

#[rstest]
#[tokio::test]
async fn a_new_input_that_discards_a_response_closes_only_unfinished_calls(
	#[future] database: DatabaseFixture,
	run: Record,
) {
	let world = world(database.await, run).await;
	world
		.store
		.invocation_finish(
			&TEST_FIXTURE,
			&world.run().await,
			world.worker,
			&world.key("safe"),
			&json!({"result":"recorded"}),
		)
		.await
		.unwrap();

	world
		.save(
			RunState::Thinking(Default::default()),
			aidash_domain::run_state::RunEventKind::MessageReceived,
		)
		.await;

	assert_eq!(world.statuses().await, ["UNRECORDED", "COMPLETED"]);
	assert_eq!(world.unrecorded().await, unrecorded(true));
}

#[rstest]
#[case::retry(false)]
#[case::already_completed(true)]
#[tokio::test]
async fn failure_delivery_reconciles_the_authoritative_outcome(
	#[case] completed: bool,
	#[future] database: DatabaseFixture,
	run: Record,
) {
	use aidash_domain::run_state::{TerminalCause, TerminalKind, TransientError, WaitKind};
	let world = world(database.await, run).await;
	let mut saved = world.run().await;
	let cause = TerminalCause::failed(TerminalKind::CouldNot, "unreadable page");
	saved.causes.end(cause.clone());
	saved.causes.wait(
		WaitKind::Delivery,
		"original failure",
		Some(TransientError::Provider),
	);
	saved.state = RunState::Waiting(Box::new(WaitingState::FailureDelivery {
		target: FailureTarget::Failed,
		wake_at: Utc::now() - Duration::seconds(1),
		last_delivery_error: None,
	}));
	world
		.store
		.save_run(
			&TEST_FIXTURE,
			&saved,
			world.worker,
			aidash_domain::run_state::RunEventKind::FailurePending,
		)
		.await
		.unwrap();
	let worker = Uuid::new_v4();
	let delivery = world
		.store
		.claim_failure_delivery(worker, 30)
		.await
		.unwrap()
		.unwrap();
	if completed {
		world
			.store
			.finish_failure_delivery(&TEST_FIXTURE, &delivery, worker, Ok(TaskStatus::Completed))
			.await
			.unwrap();
		let ended = world.run().await;
		assert!(matches!(ended.state, RunState::Completed(_)));
		assert!(ended.causes.current_wait.is_none());
		assert!(ended.causes.terminal_cause.is_none());
		assert_eq!(
			ended.causes.last_transient_error,
			Some(TransientError::Provider)
		);
		assert_eq!(ended.causes.unrecorded_calls, unrecorded(false));
		return;
	}
	// Only a transient failure is the Run's last transient error; a refusal is not.
	let error = crate::Error::Unavailable("delivery target busy".into());
	let detail = error.to_string();
	world
		.store
		.finish_failure_delivery(&TEST_FIXTURE, &delivery, worker, Err(error))
		.await
		.unwrap();
	let retried = world.run().await;
	let wait = retried.causes.current_wait.unwrap();
	assert_eq!(wait.kind, WaitKind::Delivery);
	assert_eq!(wait.detail, detail);
	assert_eq!(
		retried.causes.last_transient_error,
		Some(TransientError::Delivery)
	);
	assert_eq!(retried.causes.terminal_cause, Some(cause));
	let RunState::Waiting(pending) = retried.state else {
		panic!("expected a delivery retry")
	};
	assert!(
		matches!(*pending, WaitingState::FailureDelivery { last_delivery_error: Some(ref message), .. } if message == &detail)
	);
	assert_eq!(world.statuses().await, ["STARTED", "STARTED"]);
}

/// A refusal on a retry may say that nothing ran only when no earlier attempt was sent
/// (ADR 0258).
#[rstest]
#[tokio::test]
async fn the_journal_keeps_that_an_earlier_attempt_was_dispatched(
	#[future] database: DatabaseFixture,
	run: Record,
) {
	// Arrange
	let world = world(database.await, run).await;
	let (store, token) = (&world.store, world.worker);
	let leased = world.run().await;
	let open = async |name: &str| {
		store
			.invocation_open(
				&TEST_FIXTURE,
				&leased,
				token,
				&world.key(name),
				"tool",
				&json!({}),
				true,
			)
			.await
			.unwrap()
			.1
	};
	let dispatched = async |name: &str| {
		store
			.invocation_dispatched(&TEST_FIXTURE, &leased, &world.key(name))
			.await
			.unwrap()
	};
	let not_delivered = async |name: &str| {
		store
			.invocation_not_delivered(&TEST_FIXTURE, &leased, token, &world.key(name))
			.await
			.unwrap();
	};

	// A call whose only attempt was not delivered sent nothing.
	assert!(!dispatched("quiet").await);
	assert!(open("quiet").await);
	not_delivered("quiet").await;
	assert!(!dispatched("quiet").await);
	assert!(open("quiet").await);

	// A row found open was perhaps sent, and no later attempt can take that back.
	assert!(open("sent").await);
	assert!(dispatched("sent").await);
	assert!(!open("sent").await);
	not_delivered("sent").await;
	assert!(dispatched("sent").await);
	assert!(!open("sent").await);
	let refusal = aidash_domain::tool::AuthorityRefusal {
		tool: "task_delegate".into(),
		check: aidash_domain::tool::RefusalCheck::Policy,
		action: Some("task.delegate".into()),
		subject: None,
		call: None,
	};
	store
		.invocation_refused(&TEST_FIXTURE, &leased, token, &world.key("sent"), &refusal)
		.await
		.unwrap();
	assert_eq!(
		sqlx::query_scalar::<_, String>(
			"SELECT status FROM invocations WHERE idempotency_key = $1",
		)
		.bind(world.key("sent"))
		.fetch_one(store.pool.fixture_driver())
		.await
		.unwrap(),
		"STARTED"
	);

	// An MCP round that asked for input reached the server. A round whose result says
	// that nothing ran did not.
	for (call, round) in [
		("asked", json!({"outcome":"input_required","data":{}})),
		(
			"refused",
			json!({"status":"rejected","error":{"code":"refused","may_have_run":false}}),
		),
	] {
		let name = format!("{call}:mcp:round:0");
		open(&name).await;
		store
			.invocation_finish(&TEST_FIXTURE, &leased, token, &world.key(&name), &round)
			.await
			.unwrap();
	}
	assert!(dispatched("asked").await);
	assert!(!dispatched("refused").await);
}
