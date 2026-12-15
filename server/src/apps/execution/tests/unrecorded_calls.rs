//! A started call whose Run will never come back to it becomes an Unrecorded Call (#1195):
//! when the Run ends or resumes thinking past a call. A Run that can come back to
//! the call keeps it `STARTED`.
use super::Store;
use super::targeted_leases::run_fixtures::{self, run};
use crate::apps::execution::models::{
	Run as Record,
	states::{RunControl, RunPhase},
};
use crate::apps::execution::tests::native_database::{DatabaseFixture, database};
use crate::domain::{
	FailureTarget, RecoveryState, ResumeState, RunState, TerminalState, WaitingState,
};
use aidash_application::tenancy::TEST_FIXTURE;
use aidash_domain::TaskStatus;
use chrono::{Duration, Utc};
use reinhardt::db::orm::Model;
use rstest::rstest;
use serde_json::json;
use uuid::Uuid;

const STOPPED: &str = "Tool workspace_write did not record its outcome before the Run stopped and may have partly happened.";
const MOVED_ON: &str = "Tool workspace_write did not record its outcome before the Run moved on and may have partly happened.";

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
		lease_until: Some(Utc::now() + Duration::minutes(1)),
		..run
	};
	let mut db = database.lease.handle();
	Record::objects()
		.create_with_conn(&mut db, &record)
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
		self.store.run(&TEST_FIXTURE, self.id).await.unwrap()
	}
	async fn save(&self, state: RunState, error: Option<&str>, kind: &str) {
		let mut run = self.run().await;
		run.state = state;
		run.error = error.map(str::to_owned);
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
	async fn error(&self) -> Option<String> {
		self.run().await.error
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
			Some("boom"),
			"execution.failure_pending",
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

	// Assert: only the call that is not replay-safe is named in the Run's error.
	assert_eq!(world.statuses().await, ["UNRECORDED", "UNRECORDED"]);
	assert_eq!(
		world.error().await.as_deref(),
		Some(&*format!("boom {STOPPED}"))
	);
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
			None,
			"execution.cancelled",
		)
		.await;

	// Assert
	assert_eq!(world.statuses().await, ["UNRECORDED", "UNRECORDED"]);
	assert_eq!(world.error().await.as_deref(), Some(STOPPED));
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
			None,
			"execution.failure_deferred_for_connection",
		)
		.await;

	// Assert
	assert_eq!(world.statuses().await, ["UNRECORDED", "UNRECORDED"]);
	assert_eq!(world.error().await.as_deref(), Some(MOVED_ON));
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
			None,
			"execution.waiting",
		)
		.await;

	// Assert
	assert_eq!(world.statuses().await, ["STARTED", "STARTED"]);
	assert_eq!(world.error().await, None);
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
			None,
			"execution.message_received",
		)
		.await;

	assert_eq!(world.statuses().await, ["UNRECORDED", "COMPLETED"]);
	assert_eq!(world.error().await.as_deref(), Some(MOVED_ON));
}
