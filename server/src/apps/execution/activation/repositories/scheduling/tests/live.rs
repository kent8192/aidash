//! Live PostgreSQL verification for PR 5 (ADR 0257):
//! - wake_kind / next_wake_at trigger agreement with domain wake_schedule()
//! - sound-superset contract across every WaitingState variant and producer trigger
//! - Phase 1 READ ONLY discovery (no row locks, no advisory locks, SQLSTATE 25006)
//! - pre-filter-before-row_number() fairness and bounded lookahead
//! - Phase 2 AdvisoryPlacementAdmission fairness between Runs and core_operations
//! - PostgreSQL EXPLAIN (ANALYZE, FORMAT TEXT) index-usage verification
use super::*;
use crate::database::fixture::PoolFixture as _;
use crate::{
	apps::execution::{
		repositories::placement,
		tests::native_database::{DatabaseFixture, database},
	},
	database::{
		lock_order::{self, LockKey, LockMode, LockResource, NonBlocking},
		run_owner, run_root,
	},
	store::Store,
};
use aidash_application::{
	activation::{ClaimAttempt, claim_discovered, discover, due_read_only},
	tenancy::{DeploymentScopeReason, TEST_FIXTURE, TenancyScope},
};
use aidash_domain::{
	ReadyState, ResumeState, RunPhase, RunState, TerminalState, ToolCallState, WaitingState,
	nodes::{DeploymentId, NodeName},
	provider::ToolCall,
	run_state::{
		ApprovalRef, FailureTarget, OutageCadence, PlacementWait, RecoveryState, RetryState,
		WakeKind, decode, encode, wake_schedule,
	},
};
use chrono::Duration;
use rstest::rstest;
use serde_json::{Value, json};

async fn audit_waiting(
	store: &Store,
	seconds: i32,
) -> crate::Result<aidash_application::ports::activation::AuditPass> {
	run_owner(run_root(async |outside| {
		crate::apps::execution::activation::repositories::durable::audit_waiting(
			outside, store, seconds,
		)
		.await
	}))
	.await
}

async fn setup_store(db: &DatabaseFixture) -> (Store, Uuid, Uuid, Uuid, String) {
	db.tenant("acme").await;
	let deployment = DeploymentId::parse("aidash://readonly-scan-test").unwrap();
	let store = Store::from_pool(db.connection.clone().into_postgres().unwrap(), deployment)
		.await
		.unwrap();
	let space = Uuid::new_v4();
	let node = NodeName::derived("acme").to_string();
	let mut tx = store.pool.begin(&TEST_FIXTURE).await.unwrap();
	tx.execute(
		&Query::insert()
			.into_table(Alias::new("scratch_spaces"))
			.columns(
				[
					"id",
					"tenant",
					"node",
					"name",
					"creator",
					"state",
					"is_default",
					"created_at",
					"last_used_at",
				]
				.map(Alias::new),
			)
			.values_panic([
				Expr::value(space),
				Expr::value("acme"),
				Expr::value(node.as_str()),
				Expr::value("space"),
				Expr::value("alice"),
				Expr::value("active"),
				Expr::value(false),
				Expr::value(Utc::now()),
				Expr::value(Utc::now()),
			])
			.to_string(PostgresQueryBuilder),
		vec![],
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	let (thread, task) = add_thread_task(&store, space, &node).await;
	(store, space, thread, task, node)
}

async fn add_thread_task(store: &Store, space: Uuid, node: &str) -> (Uuid, Uuid) {
	add_thread_under(store, space, node, None).await
}

async fn add_thread_under(
	store: &Store,
	space: Uuid,
	node: &str,
	parent: Option<Uuid>,
) -> (Uuid, Uuid) {
	let thread = Uuid::new_v4();
	let mut tx = store.pool.begin(&TEST_FIXTURE).await.unwrap();
	// Only a conducted Thread has Threads under it.
	if let Some(parent) = parent {
		lock_order::execute_update_for_mode(
			tx.as_mut(),
			LockResource::Threads,
			vec![LockKey::Uuid(parent)],
			LockMode::NoKeyUpdate,
			false,
			|update| {
				update
					.value(Alias::new("conducted"), true)
					.and_where(Expr::col("id").eq(Expr::value(parent)));
			},
		)
		.await
		.unwrap();
	}
	lock_order::execute_fresh_row(
		tx.as_mut(),
		LockResource::Threads,
		LockKey::Uuid(thread),
		None,
		|insert| {
			insert
				.columns(
					[
						"id",
						"tenant",
						"node",
						"scratch_space_id",
						"card_thread_id",
						"title",
						"created_by",
					]
					.map(Alias::new),
				)
				.values_panic([
					Expr::value(thread),
					Expr::value("acme"),
					Expr::value(node),
					Expr::value(space),
					Expr::value(parent),
					Expr::value("card"),
					Expr::value("alice"),
				]);
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	(thread, add_task(store, thread, "OPEN").await)
}

/// Name the Tasks this one waits for. Triggers keep `task_dependencies` in step.
async fn set_dependencies(store: &Store, task: Uuid, dependencies: Vec<Uuid>) {
	let mut tx = store.pool.begin(&TEST_FIXTURE).await.unwrap();
	lock_order::execute_update_for_mode(
		tx.as_mut(),
		LockResource::Tasks,
		vec![LockKey::Uuid(task)],
		LockMode::NoKeyUpdate,
		false,
		|update| {
			update
				.value_expr(
					Alias::new("dependencies"),
					crate::database::uuid_array(dependencies),
				)
				.and_where(Expr::col("id").eq(Expr::value(task)));
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
}

/// Any status but `OPEN` needs an owner.
async fn add_task(store: &Store, thread: Uuid, status: &str) -> Uuid {
	let task = Uuid::new_v4();
	let owner = (status != "OPEN").then(|| "alice".to_owned());
	let mut tx = store.pool.begin(&TEST_FIXTURE).await.unwrap();
	lock_order::execute_fresh_row(
		tx.as_mut(),
		LockResource::Tasks,
		LockKey::Uuid(task),
		None,
		|insert| {
			insert
				.columns(
					[
						"id",
						"tenant",
						"thread_id",
						"title",
						"description",
						"status",
						"owner",
						"created_by",
					]
					.map(Alias::new),
				)
				.values_panic([
					Expr::value(task),
					Expr::value("acme"),
					Expr::value(thread),
					Expr::value("task"),
					Expr::value("A task of the wake tests."),
					Expr::value(status),
					Expr::value(owner),
					Expr::value("alice"),
				]);
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	task
}

/// The question a Run waits for: its foreign key needs the row first.
async fn add_question(store: &Store, id: Uuid, thread: Uuid, run: Uuid) {
	sqlx::query(
		"INSERT INTO human_requests (id, tenant, thread_id, run_id, kind, prompt, request_key) VALUES ($1, 'acme', $2, $3, 'QUESTION', 'hi', $1::text)",
	)
	.bind(id)
	.bind(thread)
	.bind(run)
	.execute(store.pool.fixture_driver())
	.await
	.unwrap();
}

#[allow(clippy::too_many_arguments)] // Test fixture writing one row column by column.
async fn insert_run(
	store: &Store,
	thread: Uuid,
	task: Uuid,
	node: &str,
	phase: &str,
	control: &str,
	pending: Value,
	context: Value,
	updated_at: DateTime<Utc>,
) -> Uuid {
	let id = Uuid::new_v4();
	let home = store.deployment.node(node.parse().unwrap()).to_string();
	let mut tx = store.pool.begin(&TEST_FIXTURE).await.unwrap();
	lock_order::execute_fresh_row(
		tx.as_mut(),
		LockResource::TaskExecutions,
		LockKey::Uuid(id),
		None,
		|insert| {
			insert
				.columns(
					[
						"id",
						"tenant",
						"task_id",
						"thread_id",
						"node",
						"home_node",
						"agent_id",
						"agent_version",
						"phase",
						"control",
						"pending",
						"context",
						"updated_at",
					]
					.map(Alias::new),
				)
				.values_panic([
					Expr::value(id),
					Expr::value("acme"),
					Expr::value(task),
					Expr::value(thread),
					Expr::value(node),
					Expr::value(home),
					Expr::value("fixture"),
					Expr::value("1.0.0"),
					Expr::value(phase),
					Expr::value(control),
					Expr::value(pending),
					Expr::value(context),
					Expr::value(updated_at),
				]);
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	id
}

async fn touch_run(store: &Store, run: Uuid) {
	let mut tx = store.pool.begin(&TEST_FIXTURE).await.unwrap();
	lock_order::execute_update_for_mode(
		tx.as_mut(),
		LockResource::TaskExecutions,
		vec![LockKey::Uuid(run)],
		LockMode::NoKeyUpdate,
		false,
		|update| {
			update
				.value_expr(Alias::new("updated_at"), Expr::current_timestamp())
				.and_where(Expr::col("id").eq(Expr::value(run)));
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
}

async fn settle_obligations(store: &Store, run: Uuid) {
	sqlx::query("UPDATE run_activations SET state = 'settled', due_at = NULL WHERE run_id = $1")
		.bind(run)
		.execute(store.pool.fixture_driver())
		.await
		.unwrap();
}

/// Move a Run into `pending`'s wait, firing the schedule trigger.
async fn set_wait(store: &Store, run: Uuid, pending: Value) {
	let mut tx = store.pool.begin(&TEST_FIXTURE).await.unwrap();
	lock_order::execute_update_for_mode(
		tx.as_mut(),
		LockResource::TaskExecutions,
		vec![LockKey::Uuid(run)],
		LockMode::NoKeyUpdate,
		false,
		|update| {
			update
				.value(Alias::new("phase"), "WAITING")
				.value(Alias::new("pending"), pending)
				.and_where(Expr::col("id").eq(Expr::value(run)));
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
}

async fn wake_row(store: &Store, run: Uuid) -> (String, Option<DateTime<Utc>>) {
	sqlx::query_as("SELECT wake_kind, next_wake_at FROM task_executions WHERE id = $1")
		.bind(run)
		.fetch_one(store.pool.fixture_driver())
		.await
		.unwrap()
}

async fn fair_ids(store: &Store) -> Vec<Uuid> {
	let scope = TenancyScope::Deployment(DeploymentScopeReason::ActivationClaim);
	let mut ro = store.pool.begin_read_only(&scope).await.unwrap();
	let (sql, values) =
		fair_page(PersistedCapability::supported(), None).build(PostgresQueryBuilder);
	let rows = ro.fetch_all(&sql, convert_values(values)).await.unwrap();
	ro.rollback().await.unwrap();
	rows.into_iter()
		.map(|row| row.get::<Uuid>("id").unwrap())
		.collect()
}

fn valid_ctx(remote: bool) -> Value {
	let mut ctx = serde_json::to_value(aidash_domain::context::Context::default()).unwrap();
	if remote {
		ctx["binding_snapshot"] = json!({"remote": true});
	}
	ctx
}

#[rstest]
#[tokio::test]
async fn trigger_matches_domain_wake_schedule_and_marks_repair(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let (store, space, _thread, _task, node) = setup_store(&db).await;
	let now = Utc::now();
	let future = now + Duration::hours(1);

	let cases: Vec<(RunState, RecoveryState, Value, &str, &str)> = vec![
		(
			RunState::Ready(ReadyState {}),
			Default::default(),
			valid_ctx(false),
			"READY",
			"ACTIVE",
		),
		(
			RunState::Ready(ReadyState {}),
			RecoveryState {
				retry: Some(RetryState {
					count: 1,
					at: future,
					waits: 0,
				}),
				..Default::default()
			},
			valid_ctx(false),
			"READY",
			"ACTIVE",
		),
		(
			RunState::Waiting(Box::new(WaitingState::Outage {
				service: "svc".into(),
				started_at: now,
				wake_at: future,
				cadence: OutageCadence::Service,
				cause: None,
				asked: None,
				outage_id: None,
				resume: ResumeState::Ready(ReadyState {}),
			})),
			Default::default(),
			valid_ctx(false),
			"WAITING",
			"ACTIVE",
		),
		(
			RunState::Waiting(Box::new(WaitingState::TaskWait {
				wake_at: future,
				cursor: 0,
				resume: ResumeState::Ready(ReadyState {}),
			})),
			Default::default(),
			valid_ctx(false),
			"WAITING",
			"ACTIVE",
		),
		(
			RunState::Waiting(Box::new(WaitingState::TaskWait {
				wake_at: future,
				cursor: 0,
				resume: ResumeState::Ready(ReadyState {}),
			})),
			Default::default(),
			valid_ctx(true),
			"WAITING",
			"ACTIVE",
		),
		(
			RunState::Waiting(Box::new(WaitingState::ExternalAgentAllowance {
				resets_at: None,
				resume: Box::new(ToolCallState::default()),
			})),
			Default::default(),
			valid_ctx(false),
			"WAITING",
			"ACTIVE",
		),
		(
			RunState::Waiting(Box::new(WaitingState::ExternalAgentAllowance {
				resets_at: Some(future),
				resume: Box::new(ToolCallState::default()),
			})),
			Default::default(),
			valid_ctx(false),
			"WAITING",
			"ACTIVE",
		),
		(
			RunState::Waiting(Box::new(WaitingState::Timer {
				wake_at: future,
				resume: ResumeState::Ready(ReadyState {}),
			})),
			Default::default(),
			valid_ctx(false),
			"WAITING",
			"ACTIVE",
		),
		(
			RunState::Waiting(Box::new(WaitingState::Human {
				request_id: Uuid::new_v4(),
				answer_by: None,
				resume: ResumeState::Ready(ReadyState {}),
			})),
			Default::default(),
			valid_ctx(false),
			"WAITING",
			"ACTIVE",
		),
		(
			RunState::Waiting(Box::new(WaitingState::Human {
				request_id: Uuid::new_v4(),
				answer_by: Some(future),
				resume: ResumeState::Ready(ReadyState {}),
			})),
			Default::default(),
			valid_ctx(true),
			"WAITING",
			"ACTIVE",
		),
		(
			RunState::Waiting(Box::new(WaitingState::Reconciliation {
				request_id: Uuid::new_v4(),
				key: "rec".into(),
				resume: Box::new(ToolCallState::default()),
			})),
			Default::default(),
			valid_ctx(false),
			"WAITING",
			"ACTIVE",
		),
		(
			RunState::Waiting(Box::new(WaitingState::Approval {
				approval: ApprovalRef::Home {
					request_id: Uuid::new_v4(),
					key: "ah".into(),
					call: ToolCall {
						id: "c".into(),
						name: "t".into(),
						arguments: json!({}),
					},
					expires_at: future,
				},
				resume: Box::new(ToolCallState::default()),
			})),
			Default::default(),
			valid_ctx(false),
			"WAITING",
			"ACTIVE",
		),
		(
			RunState::Waiting(Box::new(WaitingState::FailureDelivery {
				target: FailureTarget::Failed,
				wake_at: future,
				last_delivery_error: None,
			})),
			Default::default(),
			valid_ctx(false),
			"WAITING",
			"ACTIVE",
		),
		(
			RunState::Waiting(Box::new(WaitingState::FailureDelivery {
				target: FailureTarget::Failed,
				wake_at: future,
				last_delivery_error: None,
			})),
			Default::default(),
			valid_ctx(false),
			"WAITING",
			"CANCELLED",
		),
		(
			RunState::Waiting(Box::new(WaitingState::FailureDelivery {
				target: FailureTarget::Failed,
				wake_at: future,
				last_delivery_error: Some("Home refused authority".into()),
			})),
			Default::default(),
			valid_ctx(false),
			"WAITING",
			"CANCELLED",
		),
		(
			RunState::Waiting(Box::new(WaitingState::FailureDelivery {
				target: FailureTarget::Failed,
				wake_at: now - Duration::seconds(5),
				last_delivery_error: Some("Home unavailable".into()),
			})),
			Default::default(),
			valid_ctx(false),
			"WAITING",
			"CANCELLED",
		),
		(
			RunState::Waiting(Box::new(WaitingState::Settle {
				request_id: Uuid::new_v4(),
				resume: ResumeState::Ready(ReadyState {}),
			})),
			Default::default(),
			valid_ctx(false),
			"WAITING",
			"CANCELLED",
		),
		(
			RunState::Waiting(Box::new(WaitingState::Timer {
				wake_at: future,
				resume: ResumeState::Ready(ReadyState {}),
			})),
			RecoveryState {
				retry: Some(RetryState {
					count: 1,
					at: future,
					waits: 0,
				}),
				..Default::default()
			},
			valid_ctx(false),
			"WAITING",
			"CANCELLED",
		),
		(
			RunState::Completed(TerminalState {}),
			Default::default(),
			valid_ctx(false),
			"COMPLETED",
			"ACTIVE",
		),
		(
			RunState::Ready(ReadyState {}),
			Default::default(),
			valid_ctx(false),
			"READY",
			"PAUSED",
		),
		(
			RunState::Waiting(Box::new(WaitingState::Approval {
				approval: ApprovalRef::Capability {
					approval_id: Uuid::new_v4(),
				},
				resume: Box::new(ToolCallState::default()),
			})),
			Default::default(),
			valid_ctx(false),
			"WAITING",
			"CANCELLED",
		),
	];

	for (state, recovery, ctx, phase, control) in cases {
		let pending = encode(&state, &recovery).unwrap();
		let (thread, t) = add_thread_task(&store, space, &node).await;
		// A Run waits for a question of this deployment only once it exists.
		let question = match &state {
			RunState::Waiting(wait) if ctx["binding_snapshot"]["remote"] != json!(true) => {
				match wait.as_ref() {
					WaitingState::Human { request_id, .. }
					| WaitingState::Reconciliation { request_id, .. }
					| WaitingState::Approval {
						approval: ApprovalRef::Home { request_id, .. },
						..
					} => Some(*request_id),
					_ => None,
				}
			}
			_ => None,
		};
		let ready = encode(&RunState::Ready(ReadyState {}), &Default::default()).unwrap();
		let (first_phase, first_pending) = match question {
			Some(_) => ("READY", ready),
			None => (phase, pending.clone()),
		};
		let run = insert_run(
			&store,
			thread,
			t,
			&node,
			first_phase,
			control,
			first_pending,
			ctx.clone(),
			now,
		)
		.await;
		if let Some(id) = question {
			add_question(&store, id, thread, run).await;
			set_wait(&store, run, pending.clone()).await;
		}
		let (kind, next_at) = wake_row(&store, run).await;
		let meta = RunMetadata {
			id: run,
			task_id: t,
			thread_id: thread,
			node: node.parse().unwrap(),
			home_node: store.deployment.node(node.parse().unwrap()).to_string(),
			agent_id: "fixture".into(),
			agent_version: "1.0.0".into(),
			phase: serde_json::from_value(json!(phase)).unwrap(),
			control: serde_json::from_value(json!(control)).unwrap(),
			control_revision: 0,
			control_source: Default::default(),
			step: 0,
			revision: 0,
			observed_input_seq: 0,
			ledger_worker_ready: true,
			causes: Default::default(),
			lease_owner: None,
			updated_at: now,
		};
		let expected = wake_schedule(&meta, &pending, &ctx);
		assert_eq!(
			kind,
			expected.kind.as_str(),
			"phase={phase} control={control} pending={pending}"
		);
		match (next_at, expected.next_wake_at) {
			(Some(a), Some(b)) => assert!((a - b).num_milliseconds().abs() < 5, "{a} vs {b}"),
			(None, None) => {}
			other => panic!("mismatch next_wake_at: {other:?} for {pending}"),
		}
	}

	// A wait the domain cannot decode must always classify as repair and stay
	// visible in fair_page, however deep the broken part is.
	let delivery = encode(
		&RunState::Waiting(Box::new(WaitingState::FailureDelivery {
			target: FailureTarget::Failed,
			wake_at: future,
			last_delivery_error: None,
		})),
		&Default::default(),
	)
	.unwrap();
	let timer = encode(
		&RunState::Waiting(Box::new(WaitingState::Timer {
			wake_at: future,
			resume: ResumeState::Ready(ReadyState {}),
		})),
		&Default::default(),
	)
	.unwrap();
	let mut numeric_error = delivery.clone();
	numeric_error["data"]["last_delivery_error"] = json!(5);
	let mut no_resume_data = timer.clone();
	assert!(
		no_resume_data["data"]["resume"]
			.as_object_mut()
			.unwrap()
			.remove("data")
			.is_some()
	);
	let mut loose_time = timer;
	loose_time["data"]["wake_at"] = json!("tomorrow");
	// The domain's integer types: sign, whole numbers and range.
	let tool_timer = encode(
		&RunState::Waiting(Box::new(WaitingState::Timer {
			wake_at: future,
			resume: ResumeState::ToolCall(Box::default()),
		})),
		&Default::default(),
	)
	.unwrap();
	let integers = [
		("/data/resume/data", "cursor", json!(-1)),
		("/data/resume/data", "cursor", json!(1.5)),
		("/data/resume/data", "response_epoch", json!(u64::MAX)),
		("/data/resume/data", "batch_end", json!(-1)),
		("/recovery", "home_poll", json!(256)),
		("/recovery", "lease_recoveries", json!(-1)),
		("/recovery", "retry", json!({"count": 0.5, "at": future})),
	]
	.map(|(parent, field, value)| {
		let mut broken = tool_timer.clone();
		broken.pointer_mut(parent).unwrap()[field] = value;
		assert!(
			decode(RunPhase::Waiting, broken.clone()).is_err(),
			"{broken}"
		);
		broken
	});
	for broken in [
		json!({"state_version": 1, "data": {"reason": "unknown_wait"}}),
		numeric_error.clone(),
		no_resume_data,
		loose_time,
	]
	.into_iter()
	.chain(integers)
	{
		let (thread, bad_task) = add_thread_task(&store, space, &node).await;
		let bad_run = insert_run(
			&store,
			thread,
			bad_task,
			&node,
			"WAITING",
			"ACTIVE",
			broken.clone(),
			valid_ctx(false),
			now,
		)
		.await;
		assert_eq!(
			wake_row(&store, bad_run).await,
			(WakeKind::Repair.as_str().into(), None),
			"{broken}"
		);
		assert!(fair_ids(&store).await.contains(&bad_run), "{broken}");
	}

	// A malformed cancelled FailureDelivery must also classify as repair so it
	// stays visible in fair_page instead of being hidden behind the failure_delivery filter (#2268).
	let (thread, bad_cancelled_task) = add_thread_task(&store, space, &node).await;
	let bad_cancelled_run = insert_run(
		&store,
		thread,
		bad_cancelled_task,
		&node,
		"WAITING",
		"CANCELLED",
		numeric_error,
		valid_ctx(false),
		now,
	)
	.await;
	assert_eq!(
		wake_row(&store, bad_cancelled_run).await,
		(WakeKind::Repair.as_str().into(), None)
	);
	assert!(fair_ids(&store).await.contains(&bad_cancelled_run));
}

#[rstest]
#[tokio::test]
async fn cancelled_failure_delivery_claim_schedule_and_sql_projection_agree(
	#[future] database: DatabaseFixture,
) {
	use aidash_domain::run_state::{SchedulingContract, contracts::derive_scheduling};

	let db = database.await;
	let (store, space, _, _, node) = setup_store(&db).await;
	let now = Utc::now();
	let future = now + Duration::hours(1);
	let past = now - Duration::seconds(5);
	let scope = TenancyScope::Deployment(DeploymentScopeReason::ActivationClaim);

	let read_due = async |run_id: Uuid| {
		let mut ro = store.pool.begin_read_only(&scope).await.unwrap();
		let (sql, values) = Query::select()
			.column(ColumnRef::Asterisk)
			.from(Alias::new("task_executions"))
			.and_where(Expr::col("id").eq(Expr::value(run_id)))
			.build(PostgresQueryBuilder);
		let raw_run = raw(ro.fetch_one(&sql, convert_values(values)).await.unwrap()).unwrap();
		let mut discovery = Discovery {
			tx: &mut ro,
			capabilities: PersistedCapability::supported(),
			holds_recoveries: false,
		};
		let t = discovery.now().await.unwrap();
		let due = due_read_only(&mut discovery, &raw_run, t, store.deployment.as_str())
			.await
			.unwrap();
		ro.rollback().await.unwrap();
		(t, due)
	};

	// 1. Stopped retry with future deadline: timed at future, not due, not claimed.
	let future_retry_state = RunState::Waiting(Box::new(WaitingState::FailureDelivery {
		target: FailureTarget::Failed,
		wake_at: future,
		last_delivery_error: Some("Home refused authority".into()),
	}));
	assert_eq!(
		derive_scheduling(
			&future_retry_state,
			&RecoveryState::default(),
			aidash_domain::RunControl::Cancelled,
		),
		SchedulingContract::Deadline { wake_at: future }
	);
	let (t1, task1) = add_thread_task(&store, space, &node).await;
	let future_retry_run = insert_run(
		&store,
		t1,
		task1,
		&node,
		"WAITING",
		"CANCELLED",
		encode(&future_retry_state, &Default::default()).unwrap(),
		valid_ctx(false),
		now - Duration::minutes(10),
	)
	.await;
	let (kind, next_at) = wake_row(&store, future_retry_run).await;
	assert_eq!(kind, WakeKind::Timed.as_str());
	assert!((next_at.unwrap() - future).num_milliseconds().abs() < 5);
	let (t_now, due) = read_due(future_retry_run).await;
	assert!(due.is_some_and(|at| at > t_now));
	assert!(
		store
			.claim_failure_delivery(Uuid::new_v4(), 30)
			.await
			.unwrap()
			.is_none(),
		"future stopped retry must not be claimed"
	);

	// 2. Immediate first cancellation (no delivery error): WorkerNow, immediate, claimed despite future wake_at.
	let first_stop_state = RunState::Waiting(Box::new(WaitingState::FailureDelivery {
		target: FailureTarget::Failed,
		wake_at: future,
		last_delivery_error: None,
	}));
	assert_eq!(
		derive_scheduling(
			&first_stop_state,
			&RecoveryState::default(),
			aidash_domain::RunControl::Cancelled,
		),
		SchedulingContract::WorkerNow
	);
	let (t2, task2) = add_thread_task(&store, space, &node).await;
	let first_stop_run = insert_run(
		&store,
		t2,
		task2,
		&node,
		"WAITING",
		"CANCELLED",
		encode(&first_stop_state, &Default::default()).unwrap(),
		valid_ctx(false),
		now - Duration::minutes(5),
	)
	.await;
	assert_eq!(
		wake_row(&store, first_stop_run).await,
		(WakeKind::Immediate.as_str().into(), None)
	);
	let (t_now, due) = read_due(first_stop_run).await;
	assert!(due.is_some_and(|at| at <= t_now));
	let claimed_first = store
		.claim_failure_delivery(Uuid::new_v4(), 30)
		.await
		.unwrap()
		.expect("first cancelled FailureDelivery must be claimed immediately");
	assert_eq!(claimed_first.metadata.id, first_stop_run);

	// 3. Due retry (past wake_at): Deadline { past }, timed(past), due now, claimed past future retry.
	let due_retry_state = RunState::Waiting(Box::new(WaitingState::FailureDelivery {
		target: FailureTarget::Failed,
		wake_at: past,
		last_delivery_error: Some("Home unavailable".into()),
	}));
	assert_eq!(
		derive_scheduling(
			&due_retry_state,
			&RecoveryState::default(),
			aidash_domain::RunControl::Cancelled,
		),
		SchedulingContract::Deadline { wake_at: past }
	);
	let (t3, task3) = add_thread_task(&store, space, &node).await;
	let due_retry_run = insert_run(
		&store,
		t3,
		task3,
		&node,
		"WAITING",
		"CANCELLED",
		encode(&due_retry_state, &Default::default()).unwrap(),
		valid_ctx(false),
		now - Duration::minutes(2),
	)
	.await;
	let (kind, next_at) = wake_row(&store, due_retry_run).await;
	assert_eq!(kind, WakeKind::Timed.as_str());
	assert!((next_at.unwrap() - past).num_milliseconds().abs() < 5);
	let (t_now, due) = read_due(due_retry_run).await;
	assert!(due.is_some_and(|at| at <= t_now));
	let claimed_due = store
		.claim_failure_delivery(Uuid::new_v4(), 30)
		.await
		.unwrap()
		.expect("due stopped retry must be claimed");
	assert_eq!(claimed_due.metadata.id, due_retry_run);

	// 4. Ordinary cancelled Run: WorkerNow, immediate, due now, visible in fair_ids.
	let ordinary_state = RunState::Waiting(Box::new(WaitingState::Timer {
		wake_at: future,
		resume: ResumeState::Ready(ReadyState {}),
	}));
	assert_eq!(
		derive_scheduling(
			&ordinary_state,
			&RecoveryState::default(),
			aidash_domain::RunControl::Cancelled,
		),
		SchedulingContract::WorkerNow
	);
	let (t4, task4) = add_thread_task(&store, space, &node).await;
	let ordinary_run = insert_run(
		&store,
		t4,
		task4,
		&node,
		"WAITING",
		"CANCELLED",
		encode(&ordinary_state, &Default::default()).unwrap(),
		valid_ctx(false),
		now,
	)
	.await;
	assert_eq!(
		wake_row(&store, ordinary_run).await,
		(WakeKind::Immediate.as_str().into(), None)
	);
	let (t_now, due) = read_due(ordinary_run).await;
	assert!(due.is_some_and(|at| at <= t_now));
	assert!(fair_ids(&store).await.contains(&ordinary_run));

	// 5. Settle / CardWriter even when cancelled: CardWriter, event_only, not due, excluded from fair_ids.
	let req_id = Uuid::new_v4();
	let settle_state = RunState::Waiting(Box::new(WaitingState::Settle {
		request_id: req_id,
		resume: ResumeState::Ready(ReadyState {}),
	}));
	assert_eq!(
		derive_scheduling(
			&settle_state,
			&RecoveryState::default(),
			aidash_domain::RunControl::Cancelled,
		),
		SchedulingContract::CardWriter { request_id: req_id }
	);
	let (t5, task5) = add_thread_task(&store, space, &node).await;
	let settle_run = insert_run(
		&store,
		t5,
		task5,
		&node,
		"WAITING",
		"CANCELLED",
		encode(&settle_state, &Default::default()).unwrap(),
		valid_ctx(false),
		now,
	)
	.await;
	assert_eq!(
		wake_row(&store, settle_run).await,
		(WakeKind::EventOnly.as_str().into(), None)
	);
	assert_eq!(read_due(settle_run).await.1, None);
	assert!(!fair_ids(&store).await.contains(&settle_run));

	// 6. Malformed cancelled FailureDelivery: repair, due now, visible in fair_ids.
	let mut broken = encode(&future_retry_state, &Default::default()).unwrap();
	broken["data"]["last_delivery_error"] = json!(5);
	let (t6, task6) = add_thread_task(&store, space, &node).await;
	let broken_run = insert_run(
		&store,
		t6,
		task6,
		&node,
		"WAITING",
		"CANCELLED",
		broken,
		valid_ctx(false),
		now,
	)
	.await;
	assert_eq!(
		wake_row(&store, broken_run).await,
		(WakeKind::Repair.as_str().into(), None)
	);
	let (t_now, due) = read_due(broken_run).await;
	assert!(due.is_some_and(|at| at <= t_now));
	assert!(fair_ids(&store).await.contains(&broken_run));
}

#[rstest]
#[tokio::test]
async fn sound_superset_producer_contract_and_future_suppression(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let (store, space, thread, _task, node) = setup_store(&db).await;
	let now = Utc::now();
	let future = now + Duration::hours(1);
	let scope = TenancyScope::Deployment(DeploymentScopeReason::ActivationClaim);

	// Helper to assert zero false negatives against domain due_read_only().
	async fn assert_sound_superset(store: &Store, run: Uuid, expect_due: bool) {
		let scope = TenancyScope::Deployment(DeploymentScopeReason::ActivationClaim);
		let mut ro = store.pool.begin_read_only(&scope).await.unwrap();
		let (sql, values) = Query::select()
			.column(ColumnRef::Asterisk)
			.from(Alias::new("task_executions"))
			.and_where(Expr::col("id").eq(Expr::value(run)))
			.build(PostgresQueryBuilder);
		let raw_run = raw(ro.fetch_one(&sql, convert_values(values)).await.unwrap()).unwrap();
		let mut discovery = Discovery {
			tx: &mut ro,
			capabilities: PersistedCapability::supported(),
			holds_recoveries: false,
		};
		let t = discovery.now().await.unwrap();
		let due_at = due_read_only(&mut discovery, &raw_run, t, store.deployment.as_str())
			.await
			.unwrap();
		ro.rollback().await.unwrap();
		let domain_due = due_at.is_some_and(|at| at <= t);
		assert_eq!(
			domain_due, expect_due,
			"unexpected domain due for {run}: {due_at:?}"
		);
		let candidates = fair_ids(store).await;
		if domain_due {
			assert!(
				candidates.contains(&run),
				"false negative: domain due() true but Phase 1 missed {run}"
			);
		} else {
			assert!(
				!candidates.contains(&run),
				"unexpected scan of future/idle run {run}"
			);
		}
	}

	// 1. Future Timer + future deferred run_activation + indefinite defer must NOT be scanned.
	let (th1, tk1) = add_thread_task(&store, space, &node).await;
	let timer_run = insert_run(
		&store,
		th1,
		tk1,
		&node,
		"WAITING",
		"ACTIVE",
		encode(
			&RunState::Waiting(Box::new(WaitingState::Timer {
				wake_at: future,
				resume: ResumeState::Ready(ReadyState {}),
			})),
			&Default::default(),
		)
		.unwrap(),
		valid_ctx(false),
		now,
	)
	.await;
	assert_sound_superset(&store, timer_run, false).await;
	sqlx::query("INSERT INTO run_activations (run_id, tenant, run_revision, reason, state, due_at) VALUES ($1, 'acme', 0, 'defer_indef', 'deferred', NULL)")
		.bind(timer_run)
		.execute(store.pool.fixture_driver())
		.await
		.unwrap();
	assert_sound_superset(&store, timer_run, false).await;

	// 2. TaskWait + team_wait ignores data input, wakes on normal input.
	let (th2, tk2) = add_thread_task(&store, space, &node).await;
	let team_run = insert_run(
		&store,
		th2,
		tk2,
		&node,
		"WAITING",
		"ACTIVE",
		encode(
			&RunState::Waiting(Box::new(WaitingState::TaskWait {
				wake_at: future,
				cursor: 1000,
				resume: ResumeState::ToolCall(Box::new(ToolCallState {
					included_input_seq: 0,
					..Default::default()
				})),
			})),
			&RecoveryState {
				team_wait: true,
				..Default::default()
			},
		)
		.unwrap(),
		valid_ctx(false),
		now,
	)
	.await;
	assert_sound_superset(&store, team_run, false).await;
	sqlx::query("INSERT INTO run_inputs (run_id, tenant, sender, content, idempotency_key) VALUES ($1, 'acme', 'sub', 'data', $2)")
		.bind(team_run)
		.bind(format!("{}1", aidash_domain::run_input::SUBNODE_RESULT_PREFIX))
		.execute(store.pool.fixture_driver())
		.await
		.unwrap();
	assert_sound_superset(&store, team_run, false).await;
	sqlx::query("INSERT INTO run_inputs (run_id, tenant, sender, content, idempotency_key) VALUES ($1, 'acme', 'alice', 'wake up', 'human:wake:1')")
		.bind(team_run)
		.execute(store.pool.fixture_driver())
		.await
		.unwrap();
	assert_sound_superset(&store, team_run, true).await;

	// 3. 2-second coalescing window of Thread events. A Duty event the Run
	// cannot read never moves its wake.
	let (th3, tk3) = add_thread_task(&store, space, &node).await;
	let ev_wait = encode(
		&RunState::Waiting(Box::new(WaitingState::TaskWait {
			wake_at: future,
			cursor: 0,
			resume: ResumeState::Ready(ReadyState {}),
		})),
		&Default::default(),
	)
	.unwrap();
	let ev_run = insert_run(
		&store,
		th3,
		tk3,
		&node,
		"WAITING",
		"ACTIVE",
		ev_wait.clone(),
		valid_ctx(false),
		now,
	)
	.await;
	for reason in [
		"duty_event:evt-1".to_owned(),
		format!("duty_event:{}", Uuid::new_v4()),
	] {
		sqlx::query("SELECT public.aidash_request_activation($1, $2)")
			.bind(ev_run)
			.bind(reason)
			.execute(store.pool.fixture_driver())
			.await
			.unwrap();
	}
	sqlx::query(
		"UPDATE run_activations SET created_at = CURRENT_TIMESTAMP - interval '3 seconds' WHERE run_id = $1",
	)
	.bind(ev_run)
	.execute(store.pool.fixture_driver())
	.await
	.unwrap();
	set_wait(&store, ev_run, ev_wait).await;
	let (kind, next) = wake_row(&store, ev_run).await;
	assert_eq!(kind, "timed");
	assert!(next.unwrap() > now + chrono::Duration::seconds(5));
	settle_obligations(&store, ev_run).await;
	let changed = format!("thread_task:{tk3}:RUNNING");
	sqlx::query("SELECT public.aidash_request_activation($1, $2)")
		.bind(ev_run)
		.bind(&changed)
		.execute(store.pool.fixture_driver())
		.await
		.unwrap();
	assert_sound_superset(&store, ev_run, false).await;
	// Backdate event past the 2-second coalescing window.
	sqlx::query(
		"UPDATE run_activations SET created_at = CURRENT_TIMESTAMP - interval '3 seconds', due_at = CURRENT_TIMESTAMP - interval '1 second' WHERE run_id = $1 AND reason = $2",
	)
	.bind(ev_run)
	.bind(&changed)
	.execute(store.pool.fixture_driver())
	.await
	.unwrap();
	assert_sound_superset(&store, ev_run, true).await;

	// 4. human_requests answer. The Run's foreign key needs the request first.
	let (th4, tk4) = add_thread_task(&store, space, &node).await;
	let req_id = Uuid::new_v4();
	let human_run = insert_run(
		&store,
		th4,
		tk4,
		&node,
		"READY",
		"ACTIVE",
		encode(&RunState::Ready(ReadyState {}), &Default::default()).unwrap(),
		valid_ctx(false),
		now,
	)
	.await;
	add_question(&store, req_id, th4, human_run).await;
	let human_wait = encode(
		&RunState::Waiting(Box::new(WaitingState::Human {
			request_id: req_id,
			answer_by: None,
			resume: ResumeState::Ready(ReadyState {}),
		})),
		&Default::default(),
	)
	.unwrap();
	set_wait(&store, human_run, human_wait.clone()).await;
	settle_obligations(&store, human_run).await;
	assert_eq!(wake_row(&store, human_run).await.0, "event_only");
	// A wait the domain cannot decode is due at once, whatever its schedule.
	let mut broken = human_wait.clone();
	broken["data"].as_object_mut().unwrap().remove("resume");
	set_wait(&store, human_run, broken).await;
	assert_eq!(wake_row(&store, human_run).await.0, "repair");
	set_wait(&store, human_run, human_wait).await;
	settle_obligations(&store, human_run).await;
	assert_sound_superset(&store, human_run, false).await;
	sqlx::query(
		"UPDATE human_requests SET response = '\"yes\"'::jsonb, answered_by = 'alice' WHERE id = $1",
	)
	.bind(req_id)
	.execute(store.pool.fixture_driver())
	.await
	.unwrap();
	assert_sound_superset(&store, human_run, true).await;

	// 5. Approval decision & deletion (including 'sampling').
	for (kind, delete_instead) in [("outbound", false), ("sampling", true)] {
		let (tha, tka) = add_thread_task(&store, space, &node).await;
		let app_id = Uuid::new_v4();
		let app_run = insert_run(
			&store,
			tha,
			tka,
			&node,
			"WAITING",
			"ACTIVE",
			encode(
				&RunState::Waiting(Box::new(WaitingState::Approval {
					approval: ApprovalRef::Capability {
						approval_id: app_id,
					},
					resume: Box::new(ToolCallState::default()),
				})),
				&Default::default(),
			)
			.unwrap(),
			valid_ctx(false),
			now,
		)
		.await;
		sqlx::query(
			"INSERT INTO core_records (id, tenant, owner, kind, state, data, expires_at) VALUES ($1, 'acme', 'alice', $2, 'pending', $3, $4)",
		)
		.bind(app_id)
		.bind(kind)
		.bind(json!({"run_id": app_run}))
		.bind(future)
		.execute(store.pool.fixture_driver())
		.await
		.unwrap();
		// Recompute wake row after approval record creation (normal prod inserts record first).
		touch_run(&store, app_run).await;
		settle_obligations(&store, app_run).await;
		assert_sound_superset(&store, app_run, false).await;
		if delete_instead {
			sqlx::query("DELETE FROM core_records WHERE id = $1")
				.bind(app_id)
				.execute(store.pool.fixture_driver())
				.await
				.unwrap();
		} else {
			sqlx::query("UPDATE core_records SET state = 'approved' WHERE id = $1")
				.bind(app_id)
				.execute(store.pool.fixture_driver())
				.await
				.unwrap();
		}
		assert_sound_superset(&store, app_run, true).await;
	}

	// 6. core_operations completion and deletion.
	for delete_instead in [false, true] {
		let (tho, tko) = add_thread_task(&store, space, &node).await;
		let op_id = Uuid::new_v4();
		let op_run = insert_run(
			&store,
			tho,
			tko,
			&node,
			"WAITING",
			"ACTIVE",
			encode(
				&RunState::Waiting(Box::new(WaitingState::Operation {
					operation_id: op_id,
					wake_at: future,
					resume: Box::new(ToolCallState::default()),
				})),
				&Default::default(),
			)
			.unwrap(),
			valid_ctx(false),
			now,
		)
		.await;
		sqlx::query(
			"INSERT INTO core_operations (id, area_id, run_id, credential_id, tenant, principal, request_key, digest, kind, state, epoch, generation, revision, policy_revision, subjects, input, result) \
			 VALUES ($1, $2, $3, $4, 'acme', 'alice', $5, 'd', 'shell', 'running', 1, 1, 1, 1, '[]'::jsonb, '{}'::jsonb, '{}'::jsonb)",
		)
		.bind(op_id)
		.bind(Uuid::new_v4())
		.bind(op_run)
		.bind(Uuid::new_v4())
		.bind(format!("k-{op_id}"))
		.execute(store.pool.fixture_driver())
		.await
		.unwrap();
		touch_run(&store, op_run).await;
		settle_obligations(&store, op_run).await;
		assert_sound_superset(&store, op_run, false).await;
		if delete_instead {
			sqlx::query("DELETE FROM core_operations WHERE id = $1")
				.bind(op_id)
				.execute(store.pool.fixture_driver())
				.await
				.unwrap();
		} else {
			sqlx::query("UPDATE core_operations SET state = 'completed' WHERE id = $1")
				.bind(op_id)
				.execute(store.pool.fixture_driver())
				.await
				.unwrap();
		}
		assert_sound_superset(&store, op_run, true).await;
	}

	// 7. task_dependencies satisfaction via dependency completion and via deletion.
	// Triggers on `tasks` alone maintain that table from `tasks.dependencies`.
	for delete_instead in [false, true] {
		let dep = add_task(&store, thread, "RUNNING").await;
		let wait_task = add_task(&store, thread, "OPEN").await;
		set_dependencies(&store, wait_task, vec![dep]).await;
		let dep_run = insert_run(
			&store,
			thread,
			wait_task,
			&node,
			"WAITING",
			"ACTIVE",
			encode(
				&RunState::Waiting(Box::new(WaitingState::Dependencies {
					wake_at: future,
					resume: ReadyState {},
				})),
				&Default::default(),
			)
			.unwrap(),
			valid_ctx(false),
			now,
		)
		.await;
		settle_obligations(&store, dep_run).await;
		assert_sound_superset(&store, dep_run, false).await;
		if delete_instead {
			set_dependencies(&store, wait_task, Vec::new()).await;
		} else {
			let mut tx = store.pool.begin(&TEST_FIXTURE).await.unwrap();
			lock_order::execute_update_for_mode(
				tx.as_mut(),
				LockResource::Tasks,
				vec![LockKey::Uuid(dep)],
				LockMode::NoKeyUpdate,
				false,
				|update| {
					update
						.value(Alias::new("status"), "COMPLETED")
						.and_where(Expr::col("id").eq(Expr::value(dep)));
				},
			)
			.await
			.unwrap();
			tx.commit().await.unwrap();
		}
		assert_sound_superset(&store, dep_run, true).await;
	}

	// 8. The Card Writer alone ends a Settle Wait, so no unread input wakes it.
	let ready = encode(&RunState::Ready(ReadyState {}), &Default::default()).unwrap();
	let mut parked = Vec::new();
	for _ in 0..3 {
		let (thread, task) = add_thread_task(&store, space, &node).await;
		let run = insert_run(
			&store,
			thread,
			task,
			&node,
			"READY",
			"ACTIVE",
			ready.clone(),
			valid_ctx(false),
			now,
		)
		.await;
		parked.push(run);
	}
	let [settle_run, held_run, asking_run] = parked[..] else {
		unreachable!("three Runs were inserted");
	};
	let settle = RunState::Waiting(Box::new(WaitingState::Settle {
		request_id: Uuid::new_v4(),
		resume: ResumeState::Ready(ReadyState {}),
	}));
	let input = async |run: Uuid, key: &str| {
		sqlx::query("INSERT INTO run_inputs (run_id, tenant, sender, content, idempotency_key) VALUES ($1, 'acme', 'alice', 'input', $2)")
			.bind(run)
			.bind(key)
			.execute(store.pool.fixture_driver())
			.await
			.unwrap();
	};
	set_wait(
		&store,
		settle_run,
		encode(&settle, &Default::default()).unwrap(),
	)
	.await;
	input(settle_run, "human:late:1").await;
	settle_obligations(&store, settle_run).await;
	assert_eq!(
		wake_row(&store, settle_run).await,
		("event_only".into(), None)
	);
	assert_sound_superset(&store, settle_run, false).await;

	// 9. A profile hold lasts as long as the Run's own subscription to it waits.
	let hold_id = Uuid::new_v4();
	sqlx::query("INSERT INTO external_agent_profiles (id, tenant, scope_key, requester_subject, harness, state, updated_at) VALUES ($1, 'acme', 'scope', 'alice', 'codex', '{}'::jsonb, now())")
		.bind(Uuid::new_v4())
		.execute(store.pool.fixture_driver())
		.await
		.unwrap();
	sqlx::query("INSERT INTO external_agent_profile_waits (id, tenant, scope_key, hold_id, hold_generation, hold_kind, run_id, status, created_at) VALUES ($1, 'acme', 'scope', $2, 1, 'sign_in', $3, 'waiting', now())")
		.bind(Uuid::new_v4())
		.bind(hold_id)
		.bind(held_run)
		.execute(store.pool.fixture_driver())
		.await
		.unwrap();
	let hold = RunState::Waiting(Box::new(WaitingState::ProfileHold {
		hold_id,
		hold_generation: 1,
		hold: aidash_domain::external_agent::ProfileHoldKind::SignIn,
		resume: Box::new(ToolCallState::default()),
	}));
	set_wait(
		&store,
		held_run,
		encode(&hold, &Default::default()).unwrap(),
	)
	.await;
	settle_obligations(&store, held_run).await;
	assert_eq!(
		wake_row(&store, held_run).await,
		("event_only".into(), None)
	);
	assert_sound_superset(&store, held_run, false).await;
	sqlx::query("UPDATE external_agent_profile_waits SET status = 'ready' WHERE run_id = $1")
		.bind(held_run)
		.execute(store.pool.fixture_driver())
		.await
		.unwrap();
	touch_run(&store, held_run).await;
	assert_eq!(wake_row(&store, held_run).await.0, "immediate");
	assert_sound_superset(&store, held_run, true).await;

	// 10. A wait for the Conductor's reply ends with that reply and no other input.
	let asking = RunState::Waiting(Box::new(WaitingState::TaskWait {
		wake_at: future,
		cursor: 1000,
		resume: ResumeState::ToolCall(Box::new(ToolCallState {
			included_input_seq: 0,
			..Default::default()
		})),
	}));
	let gate = RecoveryState {
		conductor_request: Some(
			aidash_domain::conductor_request::ConductorRequestGate::awaiting_decision(
				aidash_domain::conductor_request::ConductorRequestId::mint(space, "asking"),
			),
		),
		..Default::default()
	};
	set_wait(&store, asking_run, encode(&asking, &gate).unwrap()).await;
	settle_obligations(&store, asking_run).await;
	assert_sound_superset(&store, asking_run, false).await;
	input(asking_run, "human:other:1").await;
	assert_sound_superset(&store, asking_run, false).await;
	input(
		asking_run,
		&format!("{}1", aidash_domain::run_input::CONDUCTOR_REPLY_PREFIX),
	)
	.await;
	assert_sound_superset(&store, asking_run, true).await;

	// Verify ReadOnlyTx itself enforces PostgreSQL READ ONLY (25006).
	let mut ro = store.pool.begin_read_only(&scope).await.unwrap();
	let err = ro
		.fetch_all(
			concat!("SELECT id FROM task_executions LIMIT 1 FOR ", "UPDATE"),
			vec![],
		)
		.await
		.unwrap_err();
	assert!(
		err.has_database_code("25006"),
		"expected 25006 READ ONLY error, got {err}"
	);
	ro.rollback().await.unwrap();
}

#[rstest]
#[case::nested_team(true)]
#[case::separate_cards(false)]
#[tokio::test]
async fn recovery_serves_workers_behind_a_future_wait(
	#[future] database: DatabaseFixture,
	#[case] nested: bool,
) {
	let db = database.await;
	let (store, space, root, root_task, node) = setup_store(&db).await;
	let (team, collector_task) = if nested {
		let (planned, _) = add_thread_under(&store, space, &node, Some(root)).await;
		add_thread_under(&store, space, &node, Some(planned)).await
	} else {
		add_thread_task(&store, space, &node).await
	};

	// The collector's pending activation admits it to the SQL page, but its
	// timer is still in the future when discovery checks the Run.
	let now = Utc::now();
	let collector = insert_run(
		&store,
		team,
		collector_task,
		&node,
		"WAITING",
		"ACTIVE",
		encode(
			&RunState::Waiting(Box::new(WaitingState::Timer {
				wake_at: now + Duration::hours(1),
				resume: ResumeState::Ready(ReadyState {}),
			})),
			&Default::default(),
		)
		.unwrap(),
		valid_ctx(false),
		now - Duration::seconds(60),
	)
	.await;
	let mut tx = store.pool.begin(&TEST_FIXTURE).await.unwrap();
	crate::apps::execution::activation::repositories::durable::request_native(
		tx.as_mut(),
		collector,
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();

	let ready = async |thread, task, age| {
		insert_run(
			&store,
			thread,
			task,
			&node,
			"READY",
			"ACTIVE",
			encode(&RunState::Ready(ReadyState {}), &Default::default()).unwrap(),
			valid_ctx(false),
			now - Duration::seconds(age),
		)
		.await
	};
	let first = ready(team, add_task(&store, team, "OPEN").await, 30).await;
	let second = ready(team, add_task(&store, team, "OPEN").await, 20).await;
	let conductor = ready(root, root_task, 10).await;

	// On one Card the older workers lead. On separate Cards the Conductor
	// has rank one, but it must yield to both workers before taking another turn.
	let expected = if nested {
		[first, second, conductor]
	} else {
		[conductor, first, second]
	};
	assert_eq!(
		fair_ids(&store).await,
		[collector, expected[0], expected[1], expected[2]]
	);
	for id in expected {
		let token = Uuid::new_v4();
		let run = store.lease_run(token, 30).await.unwrap().unwrap();
		assert_eq!(run.id, id);
		// Simulate a busy Run that immediately becomes due again.
		store.release_lease(&TEST_FIXTURE, id, token).await.unwrap();
	}
}

#[rstest]
#[case::run(true)]
#[case::obligation(false)]
#[tokio::test]
async fn notification_lock_contention_preserves_the_delivery_without_aborting_sql(
	#[future] database: DatabaseFixture,
	#[case] lock_run: bool,
) {
	use crate::bootstrap::activation_scheduling_scope;
	use aidash_application::{Error, ports::activation::ClaimScope};

	let db = database.await;
	let (store, _, thread, task, node) = setup_store(&db).await;
	let run = insert_run(
		&store,
		thread,
		task,
		&node,
		"READY",
		"ACTIVE",
		encode(&RunState::default(), &Default::default()).unwrap(),
		valid_ctx(false),
		Utc::now(),
	)
	.await;
	let mut tx = db.begin_fixture().await;
	let activation =
		crate::apps::execution::activation::repositories::durable::request_in(&mut tx, run)
			.await
			.unwrap();
	tx.commit().await.unwrap();

	let mut holder = db.begin_fixture().await;
	let mut owner = activation_scheduling_scope(holder.as_mut(), false);
	let mut tx = store.pool.begin_elsewhere(&TEST_FIXTURE).await.unwrap();
	let mut claim = activation_scheduling_scope(tx.as_mut(), false);
	if lock_run {
		owner.lock_run(run).await.unwrap().unwrap();
		assert!(matches!(
			claim.lock_run(run).await,
			Err(Error::RunLockContended)
		));
		assert!(claim.lock_run(Uuid::new_v4()).await.unwrap().is_none());
	} else {
		owner.lock_obligation(activation).await.unwrap().unwrap();
		claim.lock_run(run).await.unwrap().unwrap();
		assert!(matches!(
			claim.lock_obligation(activation).await,
			Err(Error::ActivationObligationBusy)
		));
		assert!(
			claim
				.lock_obligation(Uuid::new_v4())
				.await
				.unwrap()
				.is_none()
		);
	}
	tx.rollback().await.unwrap();
	holder.rollback().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn phase1_readonly_never_blocks_on_locked_rows_and_ranks_after_prefilter(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let (store, space, card_a, _tk, node) = setup_store(&db).await;
	let (card_b, tk_b1) = add_thread_task(&store, space, &node).await;
	let tk_b2 = add_task(&store, card_b, "OPEN").await;
	let now = Utc::now();
	let future = now + Duration::hours(1);

	// Card A has 100 older future-waiting Runs and 1 due Run.
	for i in 0..100 {
		let tk = add_task(&store, card_a, "OPEN").await;
		insert_run(
			&store,
			card_a,
			tk,
			&node,
			"WAITING",
			"ACTIVE",
			encode(
				&RunState::Waiting(Box::new(WaitingState::Timer {
					wake_at: future,
					resume: ResumeState::Ready(ReadyState {}),
				})),
				&Default::default(),
			)
			.unwrap(),
			valid_ctx(false),
			now - Duration::seconds(500 - i),
		)
		.await;
	}
	let tk_a_due = add_task(&store, card_a, "OPEN").await;
	let a_due = insert_run(
		&store,
		card_a,
		tk_a_due,
		&node,
		"READY",
		"ACTIVE",
		encode(&RunState::Ready(ReadyState {}), &Default::default()).unwrap(),
		valid_ctx(false),
		now - Duration::seconds(10),
	)
	.await;
	let b1 = insert_run(
		&store,
		card_b,
		tk_b1,
		&node,
		"READY",
		"ACTIVE",
		encode(&RunState::Ready(ReadyState {}), &Default::default()).unwrap(),
		valid_ctx(false),
		now - Duration::seconds(20),
	)
	.await;
	let b2 = insert_run(
		&store,
		card_b,
		tk_b2,
		&node,
		"READY",
		"ACTIVE",
		encode(&RunState::Ready(ReadyState {}), &Default::default()).unwrap(),
		valid_ctx(false),
		now - Duration::seconds(15),
	)
	.await;

	// Hold an exclusive row lock on a_due from another connection while Phase 1 runs.
	let mut holder = store.pool.begin(&TEST_FIXTURE).await.unwrap();
	lock_order::query_one(
		holder.as_mut(),
		LockResource::TaskExecutions,
		vec![LockKey::Uuid(a_due)],
		LockMode::Update,
		None,
		Query::select()
			.column("id")
			.from("task_executions")
			.and_where(Expr::col("id").eq(Expr::value(a_due)))
			.to_owned(),
	)
	.await
	.unwrap();

	let scope = TenancyScope::Deployment(DeploymentScopeReason::ActivationClaim);
	let mut ro = store.pool.begin_read_only(&scope).await.unwrap();
	let batch = tokio::time::timeout(
		std::time::Duration::from_secs(5),
		discover(
			&mut Discovery {
				tx: &mut ro,
				capabilities: PersistedCapability::supported(),
				holds_recoveries: false,
			},
			store.deployment.as_str(),
			None,
			None,
		),
	)
	.await
	.expect("Phase 1 READ ONLY discovery blocked on a locked row")
	.unwrap();
	ro.rollback().await.unwrap();

	let ids: Vec<Uuid> = batch.candidates.iter().map(|c| c.id).collect();
	// Both Card B's oldest (b1) and Card A's single due Run (a_due) get rn=1 ahead of Card B's 2nd (b2).
	assert_eq!(
		ids,
		vec![b1, a_due, b2],
		"future-waiting Runs polluted Card A's row_number()"
	);
	holder.rollback().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn phase2_placement_admission_shares_lock_between_runs_and_commands_without_holding_unrelated_rows(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let (store, space, th1, tk1, node) = setup_store(&db).await;
	let (th2, tk2) = add_thread_task(&store, space, &node).await;
	let now = Utc::now();
	let earlier = now - Duration::seconds(60);
	let later = now - Duration::seconds(10);

	// Older prepared core_operations command on run1.
	let run1 = insert_run(
		&store,
		th1,
		tk1,
		&node,
		"TOOL_CALL",
		"ACTIVE",
		encode(&RunState::ToolCall(Box::default()), &Default::default()).unwrap(),
		valid_ctx(false),
		earlier,
	)
	.await;
	let op_id = Uuid::new_v4();
	let op_wait = PlacementWait {
		space,
		operation: format!("{op_id}:1"),
		ticket: Uuid::new_v4(),
		since: earlier,
		retry_at: now - Duration::seconds(5),
		collisions: 3,
		warned_at: None,
		released_at: None,
	};
	sqlx::query(
		"INSERT INTO core_operations (id, area_id, run_id, credential_id, tenant, principal, request_key, digest, kind, state, epoch, generation, revision, policy_revision, subjects, input, result) \
		 VALUES ($1, $2, $3, $4, 'acme', 'alice', 'op-fair', 'd', 'shell', 'prepared', 1, 1, 1, 1, '[]'::jsonb, $5, $6)",
	)
	.bind(op_id)
	.bind(Uuid::new_v4())
	.bind(run1)
	.bind(Uuid::new_v4())
	.bind(json!({"runtime": "pod", "scratch_space_id": space}))
	.bind(json!({"placement_wait": op_wait}))
	.execute(store.pool.fixture_driver())
	.await
	.unwrap();

	// Younger Run waiting on the same Scratch Space.
	let run2_wait = PlacementWait {
		space,
		operation: "op2".into(),
		ticket: Uuid::new_v4(),
		since: later,
		retry_at: now - Duration::seconds(1),
		collisions: 3,
		warned_at: None,
		released_at: None,
	};
	let run2 = insert_run(
		&store,
		th2,
		tk2,
		&node,
		"TOOL_CALL",
		"ACTIVE",
		encode(
			&RunState::ToolCall(Box::default()),
			&RecoveryState {
				placement: Some(run2_wait),
				..Default::default()
			},
		)
		.unwrap(),
		valid_ctx(false),
		later,
	)
	.await;

	// Discovery checks only the requested Run. The older command matters at admission.
	let mut ro = store.pool.begin_read_only(&TEST_FIXTURE).await.unwrap();
	let (due, statements) = crate::egress_tests::statements::recorded(placement::unlocked_turn(
		&mut ro, run2, space, now,
	))
	.await;
	assert!(due.unwrap());
	assert_eq!(statements.len(), 1, "{statements:?}");
	for (id, requested_space, at) in [
		(run1, space, now),
		(op_id, space, now),
		(run2, Uuid::new_v4(), now),
		(run2, space, later),
	] {
		assert!(
			!placement::unlocked_turn(&mut ro, id, requested_space, at)
				.await
				.unwrap()
		);
	}
	ro.rollback().await.unwrap();

	// Younger Run must yield to the older unlocked prepared core_operation AND leave it unlocked.
	let mut tx = store.pool.begin(&TEST_FIXTURE).await.unwrap();
	assert!(
		!placement::admit(tx.as_mut(), run2, false, space, now)
			.await
			.unwrap()
	);
	let mut observer = store.pool.begin(&TEST_FIXTURE).await.unwrap();
	let op_unlocked = lock_order::query_optional(
		observer.as_mut(),
		LockResource::CoreOperations,
		vec![LockKey::Uuid(op_id)],
		LockMode::Update,
		Some(NonBlocking::Nowait),
		Query::select()
			.column("id")
			.from("core_operations")
			.and_where(Expr::col("id").eq(Expr::value(op_id)))
			.to_owned(),
		None,
	)
	.await
	.unwrap();
	assert!(
		op_unlocked.is_some(),
		"admit() must not retain a lock on older core_operations row"
	);
	observer.rollback().await.unwrap();
	tx.rollback().await.unwrap();

	// When the older core_operation row IS locked by another tx, younger Run passes over it
	// without changing the older command's `since` timestamp.
	let mut holder = store.pool.begin(&TEST_FIXTURE).await.unwrap();
	lock_order::query_one(
		holder.as_mut(),
		LockResource::CoreOperations,
		vec![LockKey::Uuid(op_id)],
		LockMode::Update,
		None,
		Query::select()
			.column("id")
			.from("core_operations")
			.and_where(Expr::col("id").eq(Expr::value(op_id)))
			.to_owned(),
	)
	.await
	.unwrap();
	let mut tx = store.pool.begin(&TEST_FIXTURE).await.unwrap();
	assert!(
		placement::admit(tx.as_mut(), run2, false, space, now)
			.await
			.unwrap()
	);
	tx.commit().await.unwrap();
	holder.rollback().await.unwrap();
	let saved_since: DateTime<Utc> = sqlx::query_scalar(
		"SELECT (result #>> '{placement_wait,since}')::timestamptz FROM core_operations WHERE id = $1",
	)
	.bind(op_id)
	.fetch_one(store.pool.fixture_driver())
	.await
	.unwrap();
	assert!((saved_since - earlier).num_milliseconds().abs() < 5);

	// Contended AdvisoryPlacementAdmission returns false immediately without blocking.
	let mut adm_holder = store.pool.begin(&TEST_FIXTURE).await.unwrap();
	let key = format!("aidash:placement:acme:{space}");
	assert!(
		lock_order::try_advisory_xact(
			adm_holder.as_mut(),
			LockResource::AdvisoryPlacementAdmission,
			LockKey::Text(key.clone()),
			vec![SimpleExpr::FunctionCall(
				"hashtextextended".into_iden(),
				vec![Expr::value(key).into(), Expr::value(0_i64).into()],
			)],
		)
		.await
		.unwrap()
	);
	let mut contender = store.pool.begin(&TEST_FIXTURE).await.unwrap();
	assert!(
		!placement::admit(contender.as_mut(), op_id, true, space, now)
			.await
			.unwrap()
	);
	contender.rollback().await.unwrap();
	adm_holder.rollback().await.unwrap();

	// The older prepared command still comes first. Once it ends, the younger
	// Run is claimed in Phase 2.
	sqlx::query("UPDATE core_operations SET state = 'cancelled' WHERE id = $1")
		.bind(op_id)
		.execute(store.pool.fixture_driver())
		.await
		.unwrap();
	let mut tx = store.pool.begin(&TEST_FIXTURE).await.unwrap();
	let rev: i64 = sqlx::query_scalar("SELECT revision FROM task_executions WHERE id = $1")
		.bind(run2)
		.fetch_one(store.pool.fixture_driver())
		.await
		.unwrap();
	let res = claim_discovered(
		&mut crate::bootstrap::activation_scheduling_scope(tx.as_mut(), false),
		aidash_application::ports::activation::CandidateRef {
			id: run2,
			revision: rev,
			updated_at: later,
		},
		Uuid::new_v4(),
		30,
		store.deployment.as_str(),
	)
	.await
	.unwrap();
	assert!(matches!(res, ClaimAttempt::Claimed(r) if r.id == run2));
	tx.commit().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn explain_analyze_uses_index_backed_union_branches(#[future] database: DatabaseFixture) {
	let db = database.await;
	let (store, space, thread, _task, node) = setup_store(&db).await;
	let now = Utc::now();
	let future = now + Duration::hours(2);

	// Seed a realistic mix: 500 future-waiting Runs, 2 immediate, 2 due timed, 1 input-waiting with unread input.
	for i in 0..500 {
		let tk = add_task(&store, thread, "OPEN").await;
		insert_run(
			&store,
			thread,
			tk,
			&node,
			"WAITING",
			"ACTIVE",
			encode(
				&RunState::Waiting(Box::new(WaitingState::Timer {
					wake_at: future + Duration::seconds(i),
					resume: ResumeState::Ready(ReadyState {}),
				})),
				&Default::default(),
			)
			.unwrap(),
			valid_ctx(false),
			now - Duration::seconds(i),
		)
		.await;
	}
	for _ in 0..2 {
		let tk = add_task(&store, thread, "OPEN").await;
		insert_run(
			&store,
			thread,
			tk,
			&node,
			"READY",
			"ACTIVE",
			encode(&RunState::Ready(ReadyState {}), &Default::default()).unwrap(),
			valid_ctx(false),
			now,
		)
		.await;
		let tk2 = add_task(&store, thread, "OPEN").await;
		insert_run(
			&store,
			thread,
			tk2,
			&node,
			"WAITING",
			"ACTIVE",
			encode(
				&RunState::Waiting(Box::new(WaitingState::Timer {
					wake_at: now - Duration::seconds(10),
					resume: ResumeState::Ready(ReadyState {}),
				})),
				&Default::default(),
			)
			.unwrap(),
			valid_ctx(false),
			now,
		)
		.await;
	}
	let (th_in, tk_in) = add_thread_task(&store, space, &node).await;
	let in_run = insert_run(
		&store,
		th_in,
		tk_in,
		&node,
		"WAITING",
		"ACTIVE",
		encode(
			&RunState::Waiting(Box::new(WaitingState::TaskWait {
				wake_at: future,
				cursor: 0,
				resume: ResumeState::ToolCall(Box::new(ToolCallState {
					included_input_seq: 0,
					..Default::default()
				})),
			})),
			&Default::default(),
		)
		.unwrap(),
		valid_ctx(false),
		now,
	)
	.await;
	sqlx::query("INSERT INTO run_inputs (run_id, tenant, sender, content, idempotency_key) VALUES ($1, 'acme', 'alice', 'msg', 'human:m:1')")
		.bind(in_run)
		.execute(store.pool.fixture_driver())
		.await
		.unwrap();
	sqlx::query("ANALYZE task_executions, run_activations, run_inputs")
		.execute(store.pool.fixture_driver())
		.await
		.unwrap();

	let sql = format!(
		"EXPLAIN (ANALYZE, FORMAT TEXT) {}",
		fair_page(PersistedCapability::supported(), None).to_string(PostgresQueryBuilder)
	);
	let scope = TenancyScope::Deployment(DeploymentScopeReason::ActivationClaim);
	let mut tx = store.pool.begin(&scope).await.unwrap();
	tx.execute("SET LOCAL enable_seqscan = off", vec![])
		.await
		.unwrap();
	let rows = tx.fetch_all(&sql, vec![]).await.unwrap();
	let plan = rows
		.into_iter()
		.map(|r| r.get::<String>("QUERY PLAN").unwrap())
		.collect::<Vec<_>>()
		.join("\n");
	tx.rollback().await.unwrap();
	eprintln!("=== EXPLAIN fair_page ===\n{plan}");
	for expected_index in [
		"task_executions_wake_immediate_idx",
		"task_executions_wake_timed_idx",
		"run_activations_due_eligible_idx",
		"run_activations_immediate_pending_idx",
		"task_executions_input_wait_idx",
		"run_inputs_run_seq_idx",
	] {
		assert!(
			plan.contains(expected_index),
			"expected index {expected_index} in EXPLAIN plan:\n{plan}"
		);
	}
}

/// Simulate an unforeseen producer omission: a Human wait stored as `event_only`
/// whose answer arrives while its obligation is lost, so `discover()` skips it.
async fn lose_wake(store: &Store, thread: Uuid, run: Uuid) {
	let request = Uuid::new_v4();
	add_question(store, request, thread, run).await;
	let wait = encode(
		&RunState::Waiting(Box::new(WaitingState::Human {
			request_id: request,
			answer_by: None,
			resume: ResumeState::Ready(ReadyState {}),
		})),
		&Default::default(),
	)
	.unwrap();
	set_wait(store, run, wait).await;
	sqlx::query(
		"UPDATE human_requests SET response = '\"yes\"'::jsonb, answered_by = 'alice' WHERE id = $1",
	)
	.bind(request)
	.execute(store.pool.fixture_driver())
	.await
	.unwrap();
	settle_obligations(store, run).await;
	assert_eq!(wake_row(store, run).await.0, "event_only");
}

/// An audit pass ends with the Run it claims, and the next one goes on behind it.
#[rstest]
#[tokio::test]
async fn an_audit_moves_past_the_run_it_claims(#[future] database: DatabaseFixture) {
	let db = database.await;
	let (store, space, _thread, _task, node) = setup_store(&db).await;
	let mut runs = Vec::new();
	for _ in 0..2 {
		let (thread, task) = add_thread_task(&store, space, &node).await;
		let ready = encode(&RunState::Ready(ReadyState {}), &Default::default()).unwrap();
		let run = insert_run(
			&store,
			thread,
			task,
			&node,
			"READY",
			"ACTIVE",
			ready,
			valid_ctx(false),
			Utc::now(),
		)
		.await;
		lose_wake(&store, thread, run).await;
		runs.push(run);
	}
	runs.sort();

	let first = audit_waiting(&store, 30).await.unwrap();
	assert_eq!(first.claimed.map(|(run, _)| run.id), Some(runs[0]));
	assert!(!first.complete, "the second Run was not tried yet");
	assert_eq!(
		*store.recovery_cursors.waiting_audit.lock().await,
		Some(runs[0])
	);

	let second = audit_waiting(&store, 30).await.unwrap();
	assert_eq!(second.claimed.map(|(run, _)| run.id), Some(runs[1]));
	assert!(second.complete);
}

#[rstest]
#[tokio::test]
async fn wake_deadlines_and_independent_waiting_audit_recover_omitted_page_two_run(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let (store, space, thread, _task, node) = setup_store(&db).await;
	let now = Utc::now();

	// Seed 130 WAITING Runs with distinct ascending UUIDs (sorted in Rust to guarantee page 2).
	let mut ids = Vec::new();
	for i in 0..130 {
		let (_, tk) = add_thread_task(&store, space, &node).await;
		let id = insert_run(
			&store,
			thread,
			tk,
			&node,
			"WAITING",
			"ACTIVE",
			encode(
				&RunState::Waiting(Box::new(WaitingState::Timer {
					wake_at: now + Duration::seconds(600 + i),
					resume: ResumeState::Ready(ReadyState {}),
				})),
				&Default::default(),
			)
			.unwrap(),
			valid_ctx(false),
			now,
		)
		.await;
		settle_obligations(&store, id).await;
		ids.push(id);
	}
	ids.sort();
	let missed_id = ids[129];
	lose_wake(&store, thread, missed_id).await;

	// Add a future deferred run_activation and a live run_lease on page 1 rows.
	sqlx::query(
		"INSERT INTO run_activations (run_id, tenant, run_revision, reason, state, due_at) \
		 VALUES ($1, 'acme', 0, 'defer_test', 'deferred', $2)",
	)
	.bind(ids[0])
	.bind(now + Duration::seconds(120))
	.execute(store.pool.fixture_driver())
	.await
	.unwrap();
	sqlx::query(
		"INSERT INTO run_leases (run_id, tenant, owner, until) VALUES ($1, 'acme', $2, $3)",
	)
	.bind(ids[1])
	.bind(Uuid::new_v4())
	.bind(now + Duration::seconds(45))
	.execute(store.pool.fixture_driver())
	.await
	.unwrap();

	// Normal discovery misses the omitted row and reports all three deadline sources.
	let scope = TenancyScope::Deployment(DeploymentScopeReason::ActivationClaim);
	let mut ro = store.pool.begin_read_only(&scope).await.unwrap();
	let mut discovery = Discovery {
		tx: &mut ro,
		capabilities: PersistedCapability::supported(),
		holds_recoveries: false,
	};
	let batch = discover(&mut discovery, store.deployment.as_str(), None, None)
		.await
		.unwrap();
	ro.rollback().await.unwrap();
	assert!(batch.candidates.is_empty());
	assert!(batch.deadlines.next_wake_at.is_some());
	assert!(batch.deadlines.activation_due_at.is_some());
	assert!(batch.deadlines.lease_until.is_some());
	assert_eq!(batch.next_wake_at, batch.deadlines.earliest());

	// First audit pass scans page 1 (128 rows) and advances the independent cursor.
	let first = audit_waiting(&store, 30).await.unwrap();
	assert!(first.claimed.is_none());
	assert!(!first.complete, "a page is left, so the walk goes on");
	assert!(store.recovery_cursors.waiting_audit.lock().await.is_some());

	// Second audit pass reaches page 2, discovers the omitted row, claims it, and wraps cursor.
	let second = audit_waiting(&store, 30).await.unwrap();
	assert!(second.complete);
	let (claimed, _) = second
		.claimed
		.expect("page 2 safety-net audit must recover missed due Run");
	assert_eq!(claimed.id, missed_id);
	assert!(store.recovery_cursors.waiting_audit.lock().await.is_none());
}
