//! #1847, ADR 0222: the Card Writer settles a Settle Request that a previous
//! process left behind, and gives up on one that keeps failing.
use super::Store;
use crate::database::test_root;
use aidash_server::database::fixture::AccessFixture as _;
use aidash_server::database::fixture::PoolFixture as _;
// The execution store tests load the same fixtures privately.
#[allow(clippy::duplicate_mod)]
#[path = "run_fixtures.rs"]
mod run_fixtures;
use crate::apps::execution::models::{Run as Record, SettleRequest};
use crate::apps::execution::repositories::settle;
use crate::apps::execution::tests::native_database::{DatabaseFixture, database};
use aidash_application::tenancy::TenancyScope;
use aidash_domain::nodes::DeploymentId;
use aidash_domain::{NewTask, Task, TaskStatus, Thread, deliverable::Completion};
use reinhardt::db::orm::{Json, Model as _};
use reinhardt::query::{Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder};
use run_fixtures::run;
use serde_json::json;
use uuid::Uuid;

/// A Task `alice` runs, under `parent` when given.
async fn running(store: &Store, scope: &TenancyScope, thread: Uuid, parent: Option<Uuid>) -> Task {
	let input = NewTask {
		title: "Settle work".into(),
		description: "Complete work".into(),
		goal: None,
		task_model: None,
		requirements: json!({}),
		dependencies: Vec::new(),
		parent_id: parent,
	};
	let task = store
		.create_task(scope, thread, &input, "alice", None)
		.await
		.unwrap();
	let mut tx = store.control_pool.begin(scope).await.unwrap();
	aidash_server::database::lock_order::execute_update_for_mode(
		&mut *tx,
		aidash_server::database::lock_order::LockResource::Tasks,
		vec![aidash_server::database::lock_order::LockKey::Uuid(task.id)],
		aidash_server::database::lock_order::LockMode::NoKeyUpdate,
		true,
		|update| {
			update
				.value("status", "RUNNING")
				.value("owner", "alice")
				.and_where(Expr::col("id").eq(Expr::value(task.id)));
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	test_root(async |outside| store.task(outside, scope, task.id).await)
		.await
		.unwrap()
}

struct Waiting {
	store: Store,
	scope: TenancyScope,
	thread: Thread,
	task: Task,
	run: Uuid,
	_database: DatabaseFixture,
}

async fn store(database: &DatabaseFixture) -> Store {
	let mut store = Store::from_pool(
		database.connection.clone().into_postgres().unwrap(),
		DeploymentId::parse("aidash://settle-writer").unwrap(),
	)
	.await
	.unwrap();
	let mut profile = (*store.capabilities.0).clone();
	profile.storage = database.recovery_directory.path().join("blobs");
	store.capabilities = crate::capabilities::Runtime::new(profile).unwrap();
	store
}

impl Waiting {
	/// A running Task whose Run waits in Settle Wait with one request, as a
	/// worker leaves it before its process stops.
	async fn new(database: DatabaseFixture) -> Self {
		database.tenant("acme").await;
		let store = store(&database).await;
		let scope = crate::tenant_roots::tenant_scope(&store, "acme").await;
		let thread = store
			.create_thread(&scope, "alice", "Settle Writer")
			.await
			.unwrap();
		let task = running(&store, &scope, thread.id, None).await;
		let request_id = Uuid::new_v4();
		let settle_state =
			aidash_domain::RunState::Waiting(Box::new(aidash_domain::WaitingState::Settle {
				request_id,
				resume: aidash_domain::ResumeState::Ready(Default::default()),
			}));
		let pending = aidash_domain::run_state::encode(&settle_state, &Default::default()).unwrap();
		let record = Record {
			task_id: task.id,
			thread_id: thread.id,
			home_node: "aidash://settle-writer".into(),
			phase: crate::apps::execution::models::states::RunPhase::Waiting,
			pending: pending.into(),
			causes: json!({"current_wait": {"kind": "settle", "detail": "Settling"}}).into(),
			..run()
		};
		let key = format!("complete-{}", task.id);
		let completion = Completion::new(task.id, &key, "done".into(), None);
		let mut db = database.lease.handle();
		Record::objects()
			.create_with_conn(&mut db, &record)
			.await
			.unwrap();
		SettleRequest::objects()
			.create_with_conn(
				&mut db,
				&SettleRequest {
					run_id: record.id,
					request_id,
					tenant: "acme".into(),
					card_id: thread.id,
					task_id: task.id,
					owner: "alice".into(),
					completion_key: key,
					completion: Json(serde_json::to_value(&completion).unwrap()),
					abandon: Json(json!([])),
					tracked: false,
					control_revision: 0,
					attempts: 0,
					failures: 0,
					last_error: None,
					failed_at: None,
					created_at: chrono::Utc::now(),
				},
			)
			.await
			.unwrap();
		Self {
			store,
			scope,
			thread,
			task,
			run: record.id,
			_database: database,
		}
	}

	async fn scalar<T>(&self, sql: &str) -> T
	where
		T: for<'r> sqlx::Decode<'r, sqlx::Postgres> + sqlx::Type<sqlx::Postgres> + Send + Unpin,
	{
		sqlx::query_scalar(sql)
			.bind(self.run)
			.fetch_one(self.store.pool.fixture_driver())
			.await
			.unwrap()
	}
}

#[rstest::rstest]
#[tokio::test]
async fn a_fresh_process_settles_a_request_left_behind(#[future(awt)] database: DatabaseFixture) {
	let waiting = Waiting::new(database).await;
	// A new Store stands for the restarted process; it never saw the worker.
	let restarted = store(&waiting._database).await;
	let threads = test_root(async |outside| {
		settle::drain(outside, &restarted, &waiting.scope, waiting.thread.id).await
	})
	.await;
	assert_eq!(threads, [waiting.thread.id]);
	let task = crate::database::test_root(async |outside| {
		waiting
			.store
			.task(outside, &waiting.scope, waiting.task.id)
			.await
	})
	.await
	.unwrap();
	assert_eq!(task.status, TaskStatus::Completed);
	assert_eq!(
		waiting
			.scalar::<String>("SELECT phase::text FROM task_executions WHERE id = $1")
			.await,
		"COMPLETED"
	);
	assert!(
		!waiting
			.scalar::<bool>(
				"SELECT COALESCE(jsonb_typeof(causes->'current_wait') = 'object', false) FROM task_executions WHERE id = $1"
			)
			.await,
		"the Run no longer waits"
	);
	assert_eq!(
		waiting
			.scalar::<i64>("SELECT count(*) FROM settle_requests WHERE run_id = $1")
			.await,
		0
	);
	assert_eq!(
		waiting
			.scalar::<i64>(
				"SELECT count(*) FROM events WHERE data->>'run_id' = $1::text \
				 AND kind = 'execution.completed' AND data->>'settled_by' = 'card_writer'"
			)
			.await,
		1
	);
}

/// A deleted Card has no head to lock, and its broken stop effect still counts
/// each failure: the writer gives up on it instead of retrying for ever.
#[rstest::rstest]
#[tokio::test]
async fn a_deleted_cards_broken_stop_effect_is_given_up(#[future(awt)] database: DatabaseFixture) {
	database.tenant("acme").await;
	let store = store(&database).await;
	let scope = crate::tenant_roots::tenant_scope(&store, "acme").await;
	let card = store
		.create_thread(&scope, "alice", "Deleted Card")
		.await
		.unwrap()
		.id;
	let effect = Uuid::new_v4();
	let driver = store.pool.fixture_driver();
	sqlx::query(
		"INSERT INTO card_effects (id, tenant, card_id, position, effect) \
		 VALUES ($1, 'acme', $2, 0, '{\"no_such_effect\":{}}')",
	)
	.bind(effect)
	.bind(card)
	.execute(driver)
	.await
	.unwrap();
	sqlx::query("UPDATE threads SET deleted_at = now() WHERE id = $1")
		.bind(card)
		.execute(driver)
		.await
		.unwrap();

	test_root(async |outside| settle::drain(outside, &store, &scope, card).await).await;

	let (failures, given_up): (i32, bool) =
		sqlx::query_as("SELECT failures, failed_at IS NOT NULL FROM card_effects WHERE id = $1")
			.bind(effect)
			.fetch_one(driver)
			.await
			.unwrap();
	assert_eq!((failures, given_up), (3, true));
}

/// Only the request a Run names owns its Settle Wait: neither another
/// generation's row nor one the Card Writer gave up on backs the save.
#[rstest::rstest]
#[tokio::test]
async fn a_settle_wait_is_backed_only_by_its_own_live_request(
	#[future(awt)] database: DatabaseFixture,
) {
	use aidash_domain::{ResumeState, RunState, WaitingState};
	let waiting = Waiting::new(database).await;
	let run = crate::database::test_root(async |outside| {
		waiting
			.store
			.run(outside, &waiting.scope, waiting.run)
			.await
	})
	.await
	.unwrap();
	let backed = async |run: &aidash_domain::Run| {
		let mut tx = waiting.store.pool.begin(&waiting.scope).await.unwrap();
		let verdict = crate::apps::execution::repositories::interventions::verify_wait_resolver(
			&mut *tx,
			run,
			waiting.store.deployment.as_str(),
			false,
		)
		.await;
		tx.rollback().await.unwrap();
		verdict
	};
	backed(&run).await.unwrap();

	let mut other = run.clone();
	other.state = RunState::Waiting(Box::new(WaitingState::Settle {
		request_id: Uuid::new_v4(),
		resume: ResumeState::Ready(Default::default()),
	}));
	let refused = backed(&other).await.unwrap_err().to_string();
	assert!(refused.contains("CardSettle"), "{refused}");

	sqlx::query("UPDATE settle_requests SET failed_at = now() WHERE run_id = $1")
		.bind(waiting.run)
		.execute(waiting.store.pool.fixture_driver())
		.await
		.unwrap();
	backed(&run).await.unwrap_err();
}

/// An open child makes every completion fail with a conflict that retrying
/// cannot fix. After three tries the writer stops blocking the Card: the
/// request is kept, marked, and the Run goes back to a worker, whose own
/// completion meets the conflict.
#[rstest::rstest]
#[tokio::test]
async fn three_failures_retrying_cannot_fix_hand_the_run_back(
	#[future(awt)] database: DatabaseFixture,
) {
	let waiting = Waiting::new(database).await;
	running(
		&waiting.store,
		&waiting.scope,
		waiting.thread.id,
		Some(waiting.task.id),
	)
	.await;
	test_root(async |outside| {
		settle::drain(outside, &waiting.store, &waiting.scope, waiting.thread.id).await
	})
	.await;
	assert_eq!(
		waiting
			.scalar::<i32>("SELECT failures FROM settle_requests WHERE run_id = $1")
			.await,
		3
	);
	assert!(
		waiting
			.scalar::<bool>("SELECT failed_at IS NOT NULL FROM settle_requests WHERE run_id = $1")
			.await
	);
	assert!(
		!waiting
			.scalar::<bool>(
				"SELECT COALESCE(jsonb_typeof(causes->'current_wait') = 'object', false) FROM task_executions WHERE id = $1"
			)
			.await,
		"the Run left Settle Wait"
	);
	assert!(
		waiting
			.scalar::<bool>("SELECT lease_owner IS NULL FROM task_executions WHERE id = $1")
			.await,
		"no worker holds it until one claims it"
	);
	// The kept request no longer counts as waiting for the sweep.
	assert!(
		!test_root(async |outside| settle::waiting(outside, &waiting.store).await)
			.await
			.unwrap()
			.iter()
			.any(|(_, card)| *card == waiting.thread.id)
	);
}

/// What a worker leaves when its process stops in Settle Wait: the Run, with
/// `causes`, and its Settle Request for `completion`.
async fn leave_request(
	database: &DatabaseFixture,
	thread: Uuid,
	task: &Task,
	completion: &Completion,
	causes: serde_json::Value,
) -> Uuid {
	let request_id = Uuid::new_v4();
	let settle_state =
		aidash_domain::RunState::Waiting(Box::new(aidash_domain::WaitingState::Settle {
			request_id,
			resume: aidash_domain::ResumeState::Ready(Default::default()),
		}));
	let pending = aidash_domain::run_state::encode(&settle_state, &Default::default()).unwrap();
	let record = Record {
		task_id: task.id,
		thread_id: thread,
		home_node: "aidash://settle-writer".into(),
		phase: crate::apps::execution::models::states::RunPhase::Waiting,
		pending: pending.into(),
		causes: causes.into(),
		..run()
	};
	let mut db = database.lease.handle();
	Record::objects()
		.create_with_conn(&mut db, &record)
		.await
		.unwrap();
	SettleRequest::objects()
		.create_with_conn(
			&mut db,
			&SettleRequest {
				run_id: record.id,
				request_id,
				tenant: "acme".into(),
				card_id: thread,
				task_id: task.id,
				owner: "alice".into(),
				completion_key: completion.message_id.to_string(),
				completion: Json(serde_json::to_value(completion).unwrap()),
				abandon: Json(json!([])),
				tracked: false,
				control_revision: 0,
				attempts: 0,
				failures: 0,
				last_error: None,
				failed_at: None,
				created_at: chrono::Utc::now(),
			},
		)
		.await
		.unwrap();
	record.id
}

/// #1847, #1848: four Readers of one Card finish while their process stops.
/// One declared `could_not` first, and another transaction holds its Run
/// when the restarted process settles the Card. The writer waits its turn
/// instead of failing the Card, every Reader settles, and the declaration
/// stays the cause of the Reader that made it.
#[rstest::rstest]
#[tokio::test]
async fn four_readers_settle_after_a_could_not_a_conflict_and_a_restart(
	#[future(awt)] database: DatabaseFixture,
) {
	use aidash_domain::goal::TaskOutcome;
	database.tenant("acme").await;
	let first = store(&database).await;
	let scope = crate::tenant_roots::tenant_scope(&first, "acme").await;
	let thread = first
		.create_thread(&scope, "alice", "Four Readers")
		.await
		.unwrap();
	let settling = json!({"current_wait": {"kind": "settle", "detail": "Settling"}});
	let mut readers = Vec::new();
	for page in 0..4 {
		let task = running(&first, &scope, thread.id, None).await;
		let mut completion = Completion::new(task.id, "final", format!("page {page}"), None);
		let mut causes = settling.clone();
		if page == 2 {
			completion.outcome = Some(TaskOutcome::CouldNot);
			completion.outcome_reason = Some("page 2 is unreadable".into());
			// The worker saved the declaration before its completion.
			causes["terminal_cause"] =
				json!({"kind": "could_not", "detail": "page 2 is unreadable"});
		}
		let run = leave_request(&database, thread.id, &task, &completion, causes).await;
		readers.push((task.id, run));
	}
	let (could_not_task, could_not_run) = readers[2];

	// Another transaction holds the could_not Reader's Run, as a slow
	// observer would.
	let pool = first.pool.fixture_driver().clone();
	let mut holder = first
		.pool
		.begin_elsewhere(&aidash_application::tenancy::TEST_FIXTURE)
		.await
		.unwrap();
	aidash_server::database::lock_order::query_one(
		&mut *holder,
		aidash_server::database::lock_order::LockResource::TaskExecutions,
		vec![aidash_server::database::lock_order::LockKey::Uuid(
			could_not_run,
		)],
		aidash_server::database::lock_order::LockMode::NoKeyUpdate,
		None,
		Query::select()
			.column("id")
			.from("task_executions")
			.and_where(Expr::col("id").eq(Expr::value(could_not_run)))
			.to_owned(),
	)
	.await
	.unwrap();

	// The restarted process never saw the workers.
	let restarted = store(&database).await;
	let drain = tokio::spawn({
		let scope = scope.clone();
		async move {
			test_root(async |outside| settle::drain(outside, &restarted, &scope, thread.id).await)
				.await
		}
	});
	tokio::time::sleep(std::time::Duration::from_millis(800)).await;
	assert!(!drain.is_finished(), "the writer waits for the held Run");
	holder.rollback().await.unwrap();
	let threads = tokio::time::timeout(std::time::Duration::from_secs(30), drain)
		.await
		.expect("the writer settles the Card once the Run is free")
		.unwrap();
	assert_eq!(threads, [thread.id; 4], "one settled request per Reader");

	for (task, run) in &readers {
		let status =
			crate::database::test_root(async |outside| first.task(outside, &scope, *task).await)
				.await
				.unwrap()
				.status;
		let (phase, kind, detail): (String, Option<String>, Option<String>) = sqlx::query_as(
			"SELECT phase::text, causes->'terminal_cause'->>'kind', causes->'terminal_cause'->>'detail' \
			 FROM task_executions WHERE id = $1",
		)
		.bind(run)
		.fetch_one(&pool)
		.await
		.unwrap();
		if *task == could_not_task {
			assert_eq!(status, TaskStatus::Failed);
			assert_eq!(phase, "FAILED");
			assert_eq!(kind.as_deref(), Some("could_not"));
			assert_eq!(detail.as_deref(), Some("page 2 is unreadable"));
		} else {
			assert_eq!(status, TaskStatus::Completed, "task {task}");
			assert_eq!(phase, "COMPLETED", "run {run}");
			assert_eq!(kind, None, "run {run}");
		}
	}
	let left: i64 = sqlx::query_scalar("SELECT count(*) FROM settle_requests WHERE card_id = $1")
		.bind(thread.id)
		.fetch_one(&pool)
		.await
		.unwrap();
	assert_eq!(left, 0);
}

struct Readers {
	database: DatabaseFixture,
	store: Store,
	scope: TenancyScope,
	card: Uuid,
	/// The Root Task, which `conductor` works on.
	root: Uuid,
	conductor: Uuid,
	readers: Vec<(crate::domain::Run, Uuid)>,
}

impl Readers {
	async fn new(database: DatabaseFixture, count: usize) -> Self {
		use crate::apps::execution::models::{RunLease, states::RunPhase};
		use crate::domain::{ReadyState, ResumeState, RunState, WaitingState};
		database.tenant("acme").await;
		let store = store(&database).await;
		let scope = crate::tenant_roots::tenant_scope(&store, "acme").await;
		let card = store
			.create_thread(&scope, "alice", "Readers")
			.await
			.unwrap()
			.id;
		let root = running(&store, &scope, card, None).await;
		let mut db = database.lease.handle();
		let mut readers = Vec::new();
		for _ in 0..count {
			let task = running(&store, &scope, card, Some(root.id)).await;
			let owner = Uuid::new_v4();
			let record = Record {
				task_id: task.id,
				thread_id: card,
				home_node: store
					.deployment
					.node(aidash_domain::nodes::NodeName::derived("acme"))
					.to_string(),
				lease_owner: Some(owner),
				..run()
			};
			Record::objects()
				.create_with_conn(&mut db, &record)
				.await
				.unwrap();
			RunLease::objects()
				.create_with_conn(
					&mut db,
					&RunLease {
						run_id: record.id,
						tenant: "acme".into(),
						owner,
						until: chrono::Utc::now() + chrono::Duration::minutes(5),
					},
				)
				.await
				.unwrap();
			readers.push((
				crate::database::test_root(async |outside| {
					store.run(outside, &scope, record.id).await
				})
				.await
				.unwrap(),
				owner,
			));
		}
		let wait = RunState::Waiting(Box::new(WaitingState::TaskWait {
			wake_at: chrono::Utc::now() + chrono::Duration::hours(1),
			cursor: 0,
			resume: ResumeState::Ready(ReadyState {}),
		}));
		let record = Record {
			agent_id: aidash_domain::tool::conductor::ID.into(),
			task_id: root.id,
			thread_id: card,
			home_node: store
				.deployment
				.node(aidash_domain::nodes::NodeName::derived("acme"))
				.to_string(),
			phase: RunPhase::Waiting,
			pending: aidash_domain::run_state::encode(
				&wait,
				&crate::domain::RecoveryState {
					team_wait: true,
					..Default::default()
				},
			)
			.unwrap()
			.into(),
			..run()
		};
		Record::objects()
			.create_with_conn(&mut db, &record)
			.await
			.unwrap();
		{
			let mut tx = store.pool.begin(&scope).await.unwrap();
			crate::database::lock_order::execute_update_for_mode(
				tx.as_mut(),
				crate::database::lock_order::LockResource::Threads,
				vec![crate::database::lock_order::LockKey::Uuid(card)],
				crate::database::lock_order::LockMode::NoKeyUpdate,
				true,
				|update| {
					update
						.value(reinhardt::query::Alias::new("conducted"), true)
						.and_where(
							reinhardt::query::Expr::col(reinhardt::query::Alias::new("id"))
								.eq(reinhardt::query::Expr::value(card)),
						);
				},
			)
			.await
			.unwrap();
			tx.commit().await.unwrap();
		}
		Self {
			database,
			store,
			scope,
			card,
			root: root.id,
			conductor: record.id,
			readers,
		}
	}

	/// Keep the Card's turn, so that only the test itself delivers notices. A
	/// control change otherwise starts a delivery of its own (#2704), which may
	/// run between any two steps of the test.
	fn hold_turn(&self) -> settle::Turn {
		settle::Turn::take(self.card).expect("no other turn runs on this Card yet")
	}

	async fn notices(&self) -> Vec<String> {
		sqlx::query_scalar(
			"SELECT content FROM run_inputs WHERE run_id=$1 AND idempotency_key LIKE 'team-notice:%'",
		)
		.bind(self.conductor)
		.fetch_all(self.store.pool.fixture_driver())
		.await
		.unwrap()
	}
}

#[rstest::rstest]
#[tokio::test]
async fn context_pause_wakes_waiting_conductor_once(#[future(awt)] database: DatabaseFixture) {
	let rig = Readers::new(database, 1).await;
	let (reader, worker) = &rig.readers[0];
	rig.store
		.pause_for_context_execution(
			reader,
			*worker,
			aidash_domain::context::recovery::Failure::ContextUnreducible,
		)
		.await
		.unwrap();
	let restarted = store(&rig.database).await;
	test_root(async |outside| settle::drain(outside, &restarted, &rig.scope, rig.card).await).await;
	let notices = rig.notices().await;
	assert_eq!(
		notices.len(),
		1,
		"a waiting Conductor must learn of the pause"
	);
	assert!(notices[0].contains("context_unreducible"));
	let seq: i64 = sqlx::query_scalar("SELECT max(seq) FROM run_inputs WHERE run_id=$1")
		.bind(rig.conductor)
		.fetch_one(rig.store.pool.fixture_driver())
		.await
		.unwrap();
	for tool in [false, true] {
		assert!(rig.due(0, tool).await);
		assert!(
			!rig.due(seq, tool).await,
			"an observed notice must not wake a new team wait"
		);
	}
	let board = rig.board().await;
	let card = board
		.your_turn
		.cards
		.iter()
		.find(|card| card.thread_id == rig.card)
		.expect("owner can resolve this pause");
	assert_eq!(
		card.interventions[0].kind,
		aidash_domain::intervention::Kind::ContextUnreducible
	);
	assert!(
		serde_json::to_value(&card.interventions[0])
			.unwrap()
			.get("detail")
			.is_none()
	);
	test_root(async |outside| settle::drain(outside, &restarted, &rig.scope, rig.card).await).await;
	assert_eq!(rig.notices().await, notices);
}

impl Readers {
	async fn board(&self) -> aidash_domain::threads::kanban::Board {
		use crate::authorization::{Authorization, access::Access, identity::SubjectIdentity};
		let auth = Authorization {
			pool: self.store.pool.clone(),
		};
		let issued = test_root(async |outside| {
			auth.issue_credential(outside, "acme", "alice", 3600, "fixture")
				.await
		})
		.await
		.unwrap();
		let identity = SubjectIdentity {
			tenant: "acme".into(),
			subject: "alice".into(),
			http_session: None,
			credential_id: issued.credential.id,
		};
		let mut access = Access::begin(&self.store, &identity).await.unwrap();
		let result = crate::apps::workspaces::repositories::kanban::board(
			&mut access,
			aidash_domain::nodes::NodeName::derived("acme"),
			&Default::default(),
		)
		.await;
		access.finish(result).await.unwrap()
	}

	async fn due(&self, observed: i64, tool: bool) -> bool {
		use aidash_domain::run_state::RawRun;
		let mut tx = self.store.pool.begin(&self.scope).await.unwrap();
		let mut raw: RawRun = crate::database::query_as(
			&Query::select()
				.column(reinhardt::query::ColumnRef::Asterisk)
				.from("task_executions")
				.and_where(Expr::col("id").eq(Expr::value(self.conductor)))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_one(&mut *tx)
		.await
		.unwrap();
		raw.metadata.observed_input_seq = observed;
		if tool {
			let (mut state, recovery) =
				aidash_domain::run_state::decode(raw.metadata.phase, raw.pending).unwrap();
			let aidash_domain::RunState::Waiting(w) = &mut state else {
				panic!("expected wait")
			};
			let aidash_domain::WaitingState::TaskWait { resume, .. } = w.as_mut() else {
				panic!("expected TaskWait")
			};
			*resume = aidash_domain::ResumeState::ToolCall(Default::default());
			raw.pending = aidash_domain::run_state::encode(&state, &recovery).unwrap();
		}
		let now = chrono::Utc::now();
		let mut scheduling = crate::bootstrap::activation_scheduling_scope(tx.as_mut(), false);
		let next = aidash_application::activation::due(
			&mut scheduling,
			&raw,
			now,
			self.store.deployment.as_str(),
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
		next.is_some_and(|at| at <= now)
	}
}

#[rstest::rstest]
#[tokio::test]
async fn allowance_without_reset_is_visible_at_entry(#[future(awt)] database: DatabaseFixture) {
	let rig = Readers::new(database, 2).await;
	for (index, (run, owner)) in rig.readers.iter().enumerate() {
		let mut run = run.clone();
		run.state = aidash_domain::RunState::Waiting(Box::new(
			aidash_domain::WaitingState::ExternalAgentAllowance {
				resets_at: (index == 1).then(|| chrono::Utc::now() + chrono::Duration::minutes(10)),
				resume: Default::default(),
			},
		));
		rig.store
			.save_run(
				&rig.scope,
				&run,
				*owner,
				aidash_domain::run_state::RunEventKind::WaitingForExternalAgentAllowance,
			)
			.await
			.unwrap();
	}
	let board = rig.board().await;
	let card = board
		.doing
		.cards
		.iter()
		.find(|card| card.thread_id == rig.card)
		.expect("the bounded wait can still progress");
	assert_eq!(card.interventions.len(), 1);
	assert_eq!(
		card.interventions[0].kind,
		aidash_domain::intervention::Kind::ExternalAgentAllowance
	);
	assert_eq!(
		card.interventions[0].resolvers,
		vec![
			aidash_domain::intervention::Resolver::SendInput,
			aidash_domain::intervention::Resolver::Conductor
		]
	);
	test_root(async |outside| settle::drain(outside, &rig.store, &rig.scope, rig.card).await).await;
	assert_eq!(rig.notices().await.len(), 1);
}

/// The save that starts the wait subscribes the Run to the outage of the account, so
/// the Run waits for the shared release and not only for its own reported reset.
#[rstest::rstest]
#[tokio::test]
async fn a_delegated_allowance_wait_shares_the_outage_of_its_account(
	#[future(awt)] database: DatabaseFixture,
) {
	use crate::apps::execution::models::RunLease;
	use crate::apps::execution::repositories::external_agent_profiles as profiles;
	use aidash_application::external_agent::ALLOWANCE_RESUME_REASON;
	use aidash_application::ports::{
		activation::SchedulingScope as _,
		execution::{ExecutionStore as _, ExternalAgentSeatHoldState},
	};
	use aidash_domain::{RunState, ToolCallState, WaitingState, run_state::RunEventKind};
	use reinhardt::query::Alias;

	let rig = Readers::new(database, 1).await;
	let (run, owner) = &rig.readers[0];
	let operation = Uuid::new_v4();
	let now = chrono::Utc::now();
	let insert = Query::insert()
		.into_table(Alias::new("core_operations"))
		.columns(
			[
				"id",
				"area_id",
				"run_id",
				"credential_id",
				"tenant",
				"principal",
				"request_key",
				"digest",
				"kind",
				"state",
				"epoch",
				"generation",
				"revision",
				"policy_revision",
				"subjects",
				"input",
				"result",
				"created_at",
			]
			.map(Alias::new),
		)
		.values_expr(vec![
			Expr::value(operation).into(),
			Expr::value(Uuid::new_v4()).into(),
			Expr::value(run.id).into(),
			Expr::value(Uuid::new_v4()).into(),
			Expr::value("acme").into(),
			Expr::value("alice").into(),
			Expr::value(operation.to_string()).into(),
			Expr::value("fixture").into(),
			Expr::value(aidash_domain::external_agent::TOOL).into(),
			Expr::value("completed").into(),
			Expr::value(1_i64).into(),
			Expr::value(1_i64).into(),
			Expr::value(1_i64).into(),
			Expr::value(1_i64).into(),
			Expr::value(json!([])).into(),
			Expr::value(json!({"job": {"harness": "claude_code"}})).into(),
			Expr::value(json!({"status": "allowance_exhausted"})).into(),
			Expr::value(now).into(),
		])
		.unwrap()
		.to_string(PostgresQueryBuilder);
	sqlx::query(&insert)
		.execute(rig.store.pool.fixture_driver())
		.await
		.unwrap();

	let mut waiting = run.clone();
	waiting.state = RunState::Waiting(Box::new(WaitingState::ExternalAgentAllowance {
		resets_at: Some(now + chrono::Duration::minutes(10)),
		resume: Box::new(ToolCallState {
			wait_result: Some(json!({"status": "allowance_exhausted", "operation_id": operation})),
			..Default::default()
		}),
	}));
	rig.store
		.save_run(
			&rig.scope,
			&waiting,
			*owner,
			RunEventKind::WaitingForExternalAgentAllowance,
		)
		.await
		.unwrap();

	let released = async || {
		let mut tx = rig.store.pool.begin(&rig.scope).await.unwrap();
		let released = crate::bootstrap::activation_scheduling_scope(tx.as_mut(), false)
			.external_agent_allowance_released(run.id, operation)
			.await
			.unwrap();
		tx.commit().await.unwrap();
		released
	};
	assert_eq!(released().await, Some(false));

	// The reset of the shared outage releases every waiter at once.
	let later = now + chrono::Duration::minutes(11);
	let mut tx = rig.store.pool.begin(&rig.scope).await.unwrap();
	let due = profiles::due_profiles(tx.as_mut(), later, None, 8)
		.await
		.unwrap();
	tx.commit().await.unwrap();
	assert_eq!(due.len(), 1);
	test_root(async |outside| profiles::tick(outside, &rig.store, "acme", due[0].1, later).await)
		.await
		.unwrap();
	assert_eq!(released().await, Some(true));

	// A worker can stop after it read the answer. The Run still waits, so the release
	// has to wake it again, and the next worker reads the same answer.
	let store = rig.store.for_run(rig.scope.clone());
	for _ in 0..2 {
		assert_eq!(
			test_root(async |outside| store
				.external_agent_allowance_end(outside, run, operation)
				.await)
			.await
			.unwrap(),
			Some(ExternalAgentSeatHoldState::Released)
		);
		assert_eq!(released().await, Some(true));
	}

	// The save that goes on ends the wait.
	let owner = Uuid::new_v4();
	let mut db = rig.database.lease.handle();
	RunLease::objects()
		.create_with_conn(
			&mut db,
			&RunLease {
				run_id: run.id,
				tenant: "acme".into(),
				owner,
				until: chrono::Utc::now() + chrono::Duration::minutes(5),
			},
		)
		.await
		.unwrap();
	// A lease change on a Run with inputs is a worker's write.
	let mut tx = rig.store.pool.fixture_driver().begin().await.unwrap();
	sqlx::query("SET LOCAL aidash.input_ledger_worker = 'true'")
		.execute(&mut *tx)
		.await
		.unwrap();
	sqlx::query("UPDATE task_executions SET lease_owner=$2 WHERE id=$1")
		.bind(run.id)
		.bind(owner)
		.execute(&mut *tx)
		.await
		.unwrap();
	tx.commit().await.unwrap();
	let mut resumed = crate::database::test_root(async |outside| {
		rig.store.run(outside, &rig.scope, run.id).await
	})
	.await
	.unwrap();
	resumed.state = RunState::ToolCall(Box::new(ToolCallState {
		wait_result: Some(json!({
			"status": "allowance_exhausted",
			"operation_id": operation,
			ALLOWANCE_RESUME_REASON: "shared_release",
		})),
		..Default::default()
	}));
	rig.store
		.save_run(&rig.scope, &resumed, owner, RunEventKind::Resumed)
		.await
		.unwrap();
	assert_eq!(released().await, None);
}

#[rstest::rstest]
#[tokio::test]
async fn fifty_pauses_commit_under_card_lock_and_restart_batches_one_notice(
	#[future(awt)] database: DatabaseFixture,
) {
	let rig = Readers::new(database, 50).await;
	let mut holder = rig.store.pool.begin_elsewhere(&rig.scope).await.unwrap();
	assert!(
		crate::apps::execution::models::CardHead::lock_ordered(&mut *holder, rig.card)
			.await
			.unwrap()
	);
	let mut pauses = tokio::task::JoinSet::new();
	for (run, owner) in rig.readers.clone() {
		let store = rig.store.clone();
		pauses.spawn(async move {
			store
				.pause_for_context_execution(
					&run,
					owner,
					aidash_domain::context::recovery::Failure::ContextUnreducible,
				)
				.await
		});
	}
	tokio::time::timeout(std::time::Duration::from_secs(30), async {
		while let Some(outcome) = pauses.join_next().await {
			outcome.unwrap().unwrap();
		}
	})
	.await
	.expect("workers must not need the Card head");
	let pool = rig.store.pool.fixture_driver();
	let count:i64=sqlx::query_scalar("SELECT count(*) FROM task_executions r JOIN run_interventions i ON i.run_id=r.id JOIN card_intervention_requests q USING(intervention_id,generation) WHERE r.control='PAUSED' AND i.state='open' AND q.card_id=$1 AND q.delivered_to IS NULL").bind(rig.card).fetch_one(pool).await.unwrap();
	assert_eq!(count, 50);
	assert!(rig.notices().await.is_empty());
	let restarted = store(&rig.database).await;
	assert!(
		test_root(async |outside| settle::waiting(outside, &restarted).await)
			.await
			.unwrap()
			.contains(&("acme".to_string(), rig.card))
	);
	holder.rollback().await.unwrap();
	test_root(async |outside| settle::drain(outside, &restarted, &rig.scope, rig.card).await).await;
	let notices = rig.notices().await;
	assert_eq!(notices.len(), 1);
	assert_eq!(notices[0].matches("context_unreducible").count(), 50);
}

#[rstest::rstest]
#[tokio::test]
async fn late_open_and_resolve_cannot_revive_a_superseded_generation(
	#[future(awt)] database: DatabaseFixture,
) {
	use aidash_domain::{ControlSource, RunControlAction as Action};
	let rig = Readers::new(database, 1).await;
	let run = rig.readers[0].0.id;
	let mut holder = rig.store.pool.begin(&rig.scope).await.unwrap();
	assert!(
		crate::apps::execution::models::CardHead::lock_ordered(&mut *holder, rig.card)
			.await
			.unwrap()
	);
	for action in [Action::Pause, Action::Resume, Action::Pause] {
		rig.store.control(&rig.scope, run, action).await.unwrap();
	}
	let mut tx = rig.store.pool.begin(&rig.scope).await.unwrap();
	rig.store
		.control_one_in_as(
			&mut *tx,
			run,
			Action::Pause,
			ControlSource::DeploymentAdministrator,
		)
		.await
		.unwrap();
	tx.commit().await.unwrap();
	let pool = rig.store.pool.fixture_driver();
	let history: Vec<(i64, String)> = sqlx::query_as(
		"SELECT generation,state FROM run_interventions WHERE run_id=$1 ORDER BY generation",
	)
	.bind(run)
	.fetch_all(pool)
	.await
	.unwrap();
	assert_eq!(
		history,
		vec![
			(1, "resolved".into()),
			(2, "superseded".into()),
			(3, "open".into())
		]
	);
	holder.rollback().await.unwrap();
	test_root(async |outside| settle::drain(outside, &rig.store, &rig.scope, rig.card).await).await;
	let notices = rig.notices().await;
	assert_eq!(notices.len(), 1);
	assert!(notices[0].contains("safety_stop"));
	assert!(!notices[0].contains("manual_pause"));
	// Replay an earlier generation after its terminal receipt and the new open.
	sqlx::query(
		"UPDATE card_intervention_requests SET obsolete=false WHERE run_id=$1 AND generation < 3",
	)
	.bind(run)
	.execute(pool)
	.await
	.unwrap();
	test_root(async |outside| settle::drain(outside, &rig.store, &rig.scope, rig.card).await).await;
	assert_eq!(rig.notices().await, notices);
}

/// The recipient FK must be reserved before the inbox. A refused admission
/// cannot leave a receipt, and an observed Intervention belongs to one Run.
#[rstest::rstest]
#[tokio::test]
async fn intervention_admission_retries_then_hands_over_once(
	#[future(awt)] database: DatabaseFixture,
) {
	let mut rig = Readers::new(database, 2).await;
	let pool = rig.store.pool.fixture_driver();
	let mut claim = rig.store.pool.begin_elsewhere(&rig.scope).await.unwrap();
	crate::database::lock_order::scalar_one::<Uuid>(
		claim.as_mut(),
		crate::database::lock_order::LockResource::TaskExecutions,
		vec![crate::database::lock_order::LockKey::Uuid(rig.conductor)],
		crate::database::lock_order::LockMode::Update,
		None,
		Query::select()
			.column("id")
			.from("task_executions")
			.and_where(Expr::col("id").eq(Expr::value(rig.conductor)))
			.to_owned(),
	)
	.await
	.unwrap();

	for (reader, _) in &rig.readers {
		rig.store
			.control(
				&rig.scope,
				reader.id,
				aidash_domain::RunControlAction::Pause,
			)
			.await
			.unwrap();
	}
	tokio::time::timeout(
		std::time::Duration::from_secs(10),
		test_root(async |outside| settle::drain(outside, &rig.store, &rig.scope, rig.card).await),
	)
	.await
	.expect("the recipient lock must not block Card turns");
	assert!(rig.notices().await.is_empty());
	let pending:i64=sqlx::query_scalar("SELECT count(*) FROM card_intervention_requests WHERE card_id=$1 AND delivered_to IS NULL AND NOT obsolete").bind(rig.card).fetch_one(pool).await.unwrap();
	assert_eq!(pending, 2);
	claim.rollback().await.unwrap();
	test_root(async |outside| settle::drain(outside, &rig.store, &rig.scope, rig.card).await).await;
	assert_eq!(rig.notices().await.len(), 1);
	assert!(
		!test_root(async |outside| settle::waiting(outside, &rig.store).await)
			.await
			.unwrap()
			.contains(&("acme".into(), rig.card))
	);
	let previous = crate::database::test_root(async |outside| {
		rig.store.run(outside, &rig.scope, rig.conductor).await
	})
	.await
	.unwrap();
	rig.store
		.control(
			&rig.scope,
			previous.id,
			aidash_domain::RunControlAction::Cancel,
		)
		.await
		.unwrap();
	let next_task = running(&rig.store, &rig.scope, rig.card, Some(previous.task_id)).await;
	let next = Record {
		task_id: next_task.id,
		thread_id: rig.card,
		home_node: previous.home_node,
		agent_id: previous.agent_id,
		..run()
	};
	Record::objects()
		.create_with_conn(&mut rig.database.lease.handle(), &next)
		.await
		.unwrap();
	rig.conductor = next.id;
	let restarted = store(&rig.database).await;
	assert!(
		test_root(async |outside| settle::waiting(outside, &restarted).await)
			.await
			.unwrap()
			.contains(&("acme".into(), rig.card))
	);
	for _ in 0..2 {
		test_root(async |outside| settle::drain(outside, &restarted, &rig.scope, rig.card).await)
			.await;
	}
	let notices = rig.notices().await;
	assert_eq!(notices.len(), 1);
	assert_eq!(notices[0].matches("manual_pause").count(), 2);
}

/// The task that the pause itself starts tells the Conductor. No other Card turn runs
/// here, so the notice is missing when that task cannot enter its root (#2704).
#[rstest::rstest]
#[tokio::test]
async fn a_pause_reaches_the_conductor_without_another_card_turn(
	#[future(awt)] database: DatabaseFixture,
) {
	let rig = Readers::new(database, 1).await;
	rig.store
		.control(
			&rig.scope,
			rig.readers[0].0.id,
			aidash_domain::RunControlAction::Pause,
		)
		.await
		.unwrap();
	let notices = tokio::time::timeout(std::time::Duration::from_secs(10), async {
		loop {
			let notices = rig.notices().await;
			if !notices.is_empty() {
				return notices;
			}
			tokio::time::sleep(std::time::Duration::from_millis(20)).await;
		}
	})
	.await
	.expect("the pause must tell the Conductor by itself");
	assert_eq!(notices.len(), 1);
	assert!(notices[0].contains("manual_pause"), "{notices:?}");
}

/// ADR 0227 §1: entering `WaitingState::Settle` preserves the pre-settle
/// `ResumeState`, keeps the Stint open without emitting a Task Layer stint-end
/// event, enforces all four Settle gates without reading `causes`, and restores
/// the exact pre-settle state on handback.
#[rstest::rstest]
#[tokio::test]
async fn settle_wait_preserves_resume_state_stint_and_all_four_gates(
	#[future(awt)] database: DatabaseFixture,
) {
	use crate::apps::execution::models::{RunLease, states::RunPhase};
	use crate::apps::execution::repositories::store::RunFence;
	use crate::apps::execution::services::input_ledger;
	use aidash_domain::{ResumeState, RunState, ThinkingState};

	database.tenant("acme").await;
	let first = store(&database).await;
	let scope = crate::tenant_roots::tenant_scope(&first, "acme").await;
	let card = first
		.create_thread(&scope, "alice", "Settle Gates")
		.await
		.unwrap();
	let task = running(&first, &scope, card.id, None).await;
	let owner = Uuid::new_v4();
	let pre_settle = RunState::Thinking(ThinkingState {
		force_thread_read_compaction: true,
		..Default::default()
	});
	let record = Record {
		task_id: task.id,
		thread_id: card.id,
		home_node: "aidash://settle-writer".into(),
		phase: RunPhase::Thinking,
		pending: aidash_domain::run_state::encode(&pre_settle, &Default::default())
			.unwrap()
			.into(),
		lease_owner: Some(owner),
		..run()
	};
	let mut db = database.lease.handle();
	Record::objects()
		.create_with_conn(&mut db, &record)
		.await
		.unwrap();
	let pool = first.pool.fixture_driver().clone();
	let mut tx = first.pool.begin(&scope).await.unwrap();
	RunLease::take(tx.as_mut(), record.id, owner, 60)
		.await
		.unwrap();
	// Mirror worker entry (`worker.rs:124`): Stints open when a worker enters
	// execution (0154_worker_stints.sql), not on row insert.
	crate::database::native::query(
		&Query::insert()
			.into_table(reinhardt::query::Alias::new("stints"))
			.columns(
				[
					"id",
					"tenant",
					"run_id",
					"agent_id",
					"agent_version",
					"node",
					"started_at",
					"lease_owner",
				]
				.map(reinhardt::query::Alias::new),
			)
			.from_subquery(
				Query::select()
					.expr(Expr::value(Uuid::new_v4()))
					.columns(
						["tenant", "id", "agent_id", "agent_version", "node"]
							.map(reinhardt::query::Alias::new),
					)
					.expr(Expr::current_timestamp())
					.column(reinhardt::query::Alias::new("lease_owner"))
					.from(reinhardt::query::Alias::new("task_executions"))
					.and_where(Expr::col("id").eq(Expr::value(record.id)))
					.and_where(Expr::col("lease_owner").eq(Expr::value(owner)))
					.to_owned(),
			)
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await
	.unwrap();
	let completion = Completion::new(task.id, "done-key", "done".into(), None);
	// An Egress budget Pause commits while the worker leaves its request. The
	// request must wait for it and keep the flag it set.
	let mut gateway = pool.begin().await.unwrap();
	sqlx::query(
		"UPDATE task_executions SET pending = jsonb_set(pending, '{recovery,egress_budget_paused}', 'true'::jsonb, true) WHERE id = $1",
	)
	.bind(record.id)
	.execute(&mut *gateway)
	.await
	.unwrap();
	let (entered, ()) = tokio::join!(
		settle::enter(
			&mut tx,
			card.id,
			task.id,
			record.id,
			"alice",
			"done-key",
			&completion,
			crate::apps::execution::repositories::store::Publication::by(record.id, false),
			&[],
		),
		async {
			tokio::time::sleep(std::time::Duration::from_millis(200)).await;
			gateway.commit().await.unwrap();
		}
	);
	entered.unwrap();
	tx.commit().await.unwrap();

	// Strip diagnostic causes completely; all 4 gates must still honor Settle Wait.
	sqlx::query("UPDATE task_executions SET causes = '{}'::jsonb WHERE id = $1")
		.bind(record.id)
		.execute(&pool)
		.await
		.unwrap();
	let request_id: Uuid =
		sqlx::query_scalar("SELECT request_id FROM settle_requests WHERE run_id = $1")
			.bind(record.id)
			.fetch_one(&pool)
			.await
			.unwrap();
	let loaded =
		crate::database::test_root(async |outside| first.run(outside, &scope, record.id).await)
			.await
			.unwrap();
	assert!(matches!(
		loaded.state.settle_wait(),
		Some((id, ResumeState::Thinking(ThinkingState { force_thread_read_compaction: true, .. })))
			if id == request_id
	));
	assert!(
		loaded.recovery.egress_budget_paused,
		"entering Settle Wait must keep a concurrent Egress budget Pause"
	);
	sqlx::query(
		"UPDATE task_executions SET pending = pending #- '{recovery,egress_budget_paused}' WHERE id = $1",
	)
	.bind(record.id)
	.execute(&pool)
	.await
	.unwrap();
	let loaded =
		crate::database::test_root(async |outside| first.run(outside, &scope, record.id).await)
			.await
			.unwrap();

	// Prerequisite 3: entering Settle Wait keeps Stint open and writes no stint-end event.
	let open_stints: i64 =
		sqlx::query_scalar("SELECT count(*) FROM stints WHERE run_id = $1 AND ended_at IS NULL")
			.bind(record.id)
			.fetch_one(&pool)
			.await
			.unwrap();
	assert_eq!(open_stints, 1, "Settle Wait must not end the active Stint");
	let layer_stint_ends: i64 = sqlx::query_scalar(
		"SELECT count(*) FROM execution_layer_stint_ends WHERE id IN (SELECT id FROM stints WHERE run_id = $1)",
	)
	.bind(record.id)
	.fetch_one(&pool)
	.await
	.unwrap();
	assert_eq!(layer_stint_ends, 0);

	// Gate 1 (scheduling.rs): Run is excluded from leasable candidates even with empty causes.
	let sched_tx = first
		.pool
		.begin(&scope)
		.await
		.unwrap()
		.into_executor()
		.await
		.unwrap();
	let mut scope_impl = crate::apps::execution::activation::repositories::scheduling::Scope {
		tx: sched_tx,
		capabilities: aidash_domain::run_state::PersistedCapability::supported(),
		holds_recoveries: false,
		candidate_savepoint: false,
	};
	let candidates = aidash_application::ports::activation::SchedulingScope::candidates(
		&mut scope_impl,
		None,
		None,
	)
	.await
	.unwrap();
	assert!(
		!candidates.iter().any(|cand| cand.metadata.id == record.id),
		"scheduling must exclude WaitingState::Settle without reading causes"
	);
	drop(scope_impl);

	// A WAITING row an older release wrote has no reason. It is not a Settle
	// Wait, so a cancellation of it must still find a worker.
	let legacy_task = running(&first, &scope, card.id, None).await;
	let legacy = Record {
		task_id: legacy_task.id,
		thread_id: card.id,
		home_node: record.home_node.clone(),
		phase: RunPhase::Waiting,
		pending: json!({"state_version": 1, "data": {}, "recovery": {"retry": null}}).into(),
		control: crate::apps::execution::models::states::RunControl::Cancelled,
		..run()
	};
	Record::objects()
		.create_with_conn(&mut db, &legacy)
		.await
		.unwrap();
	let mut scope_impl = crate::apps::execution::activation::repositories::scheduling::Scope {
		tx: first
			.pool
			.begin(&scope)
			.await
			.unwrap()
			.into_executor()
			.await
			.unwrap(),
		capabilities: aidash_domain::run_state::PersistedCapability::supported(),
		holds_recoveries: false,
		candidate_savepoint: false,
	};
	let candidates = aidash_application::ports::activation::SchedulingScope::candidates(
		&mut scope_impl,
		None,
		None,
	)
	.await
	.unwrap();
	assert!(
		candidates.iter().any(|cand| cand.metadata.id == legacy.id),
		"a WAITING Run without a reason stays leasable"
	);
	drop(scope_impl);

	// Gate 2 (input_ledger.rs): input admission refuses Settle Wait without reading causes.
	assert!(input_ledger::closing(&loaded));
	assert!(input_ledger::require_admission(&loaded, false, true, false).is_err());

	// Gate 3 (store.rs::save_run_transition): wrong request_id fails the SQL Settle fence.
	let mut fence_tx = first.pool.begin(&scope).await.unwrap();
	let settle_transition = aidash_domain::run_state::machine::next(
		aidash_domain::run_state::RunSlot::from_run(&loaded),
		aidash_domain::run_state::RunEvent::CompleteSettle {
			request_id,
			failed: false,
			terminal_cause: None,
		},
		chrono::Utc::now(),
	)
	.unwrap();
	let wrong_save = first
		.save_run_transition(
			&mut fence_tx,
			&loaded,
			RunFence::Settle(Uuid::new_v4()),
			settle_transition,
		)
		.await;
	assert!(
		matches!(wrong_save, Err(crate::Error::Conflict(_))),
		"wrong request_id must fail RunFence::Settle: {wrong_save:?}"
	);
	fence_tx.rollback().await.unwrap();

	// Gate 4 (settle.rs): authority change triggers handback restoring exact pre-settle state.
	sqlx::query("UPDATE task_executions SET control_revision = control_revision + 1 WHERE id = $1")
		.bind(record.id)
		.execute(&pool)
		.await
		.unwrap();
	let threads =
		test_root(async |outside| settle::drain(outside, &first, &scope, card.id).await).await;
	assert_eq!(threads, [card.id]);
	let restored =
		crate::database::test_root(async |outside| first.run(outside, &scope, record.id).await)
			.await
			.unwrap();
	assert_eq!(restored.phase(), aidash_domain::RunPhase::Thinking);
	assert!(matches!(
		restored.state,
		RunState::Thinking(ThinkingState {
			force_thread_read_compaction: true,
			..
		})
	));
	assert_eq!(
		sqlx::query_scalar::<_, i64>("SELECT count(*) FROM settle_requests WHERE run_id = $1")
			.bind(record.id)
			.fetch_one(&pool)
			.await
			.unwrap(),
		0
	);
	let raw_pending: serde_json::Value =
		sqlx::query_scalar("SELECT pending FROM task_executions WHERE id = $1")
			.bind(record.id)
			.fetch_one(&pool)
			.await
			.unwrap();
	assert!(
		raw_pending.get("requires").is_none()
			|| !raw_pending["requires"]
				.as_array()
				.is_some_and(|arr| arr.iter().any(|v| v == "settle_wait")),
		"handback must drop settle_wait capability requirement"
	);
}

#[rstest::rstest]
#[tokio::test]
async fn for_update_vs_run_inbox_heads_fk_respects_leaf_rule(
	#[future(awt)] database: DatabaseFixture,
) {
	let rig = Readers::new(database, 1).await;
	let pool = rig.store.pool.fixture_driver();
	let child_id = rig.readers[0].0.id;
	let _turn = rig.hold_turn();
	rig.store
		.control(&rig.scope, child_id, aidash_domain::RunControlAction::Pause)
		.await
		.unwrap();

	// Hold row lock on recipient row (simulating Decline / Activation claim).
	let mut holder = rig.store.pool.begin_elsewhere(&rig.scope).await.unwrap();
	crate::database::lock_order::scalar_one::<Uuid>(
		holder.as_mut(),
		crate::database::lock_order::LockResource::TaskExecutions,
		vec![crate::database::lock_order::LockKey::Uuid(rig.conductor)],
		crate::database::lock_order::LockMode::Update,
		None,
		Query::select()
			.column("id")
			.from("task_executions")
			.and_where(Expr::col("id").eq(Expr::value(rig.conductor)))
			.to_owned(),
	)
	.await
	.unwrap();

	let err = test_root(async |outside| {
		settle::interventions::turn(outside, &rig.store, &rig.scope, rig.card).await
	})
	.await
	.unwrap_err();
	assert!(
		settle::retryable(&err),
		"row-lock contention on recipient FK parent must be retryable (55P03): {err:?}"
	);
	let delivered: i64 = sqlx::query_scalar(
		"SELECT count(*) FROM card_intervention_requests WHERE card_id = $1 AND delivered_to IS NOT NULL",
	)
	.bind(rig.card)
	.fetch_one(pool)
	.await
	.unwrap();
	assert_eq!(delivered, 0, "conflict must leave no provisional receipt");
	assert!(rig.notices().await.is_empty());
	holder.rollback().await.unwrap();

	// Inverse order: holding recipient run_inbox_heads leaf lock must never block
	// updating the source child Run row.
	let mut inbox_tx = rig.store.pool.begin(&rig.scope).await.unwrap();
	assert!(
		crate::apps::execution::models::RunInbox::lock_ordered(&mut *inbox_tx, rig.conductor)
			.await
			.unwrap()
	);
	tokio::time::timeout(
		std::time::Duration::from_secs(5),
		rig.store.control(
			&rig.scope,
			child_id,
			aidash_domain::RunControlAction::Resume,
		),
	)
	.await
	.expect("leaf inbox lock on recipient must not block source Run")
	.unwrap();
	inbox_tx.commit().await.unwrap();

	// Pause again and verify clean delivery once recipient FOR UPDATE is gone.
	rig.store
		.control(&rig.scope, child_id, aidash_domain::RunControlAction::Pause)
		.await
		.unwrap();
	test_root(async |outside| settle::drain(outside, &rig.store, &rig.scope, rig.card).await).await;
	assert_eq!(rig.notices().await.len(), 1);
}

#[rstest::rstest]
#[tokio::test]
async fn reverse_order_open_resume_reopen_delivers_only_latest_generation(
	#[future(awt)] database: DatabaseFixture,
) {
	use aidash_domain::{ControlSource, RunControlAction as Action};
	let rig = Readers::new(database, 1).await;
	let run = rig.readers[0].0.id;
	let pool = rig.store.pool.fixture_driver();
	let _turn = rig.hold_turn();

	// Open gen 1 (manual_pause) -> resolve gen 1 (resume) -> reopen gen 2 (safety_stop).
	rig.store
		.control(&rig.scope, run, Action::Pause)
		.await
		.unwrap();
	rig.store
		.control(&rig.scope, run, Action::Resume)
		.await
		.unwrap();
	let mut tx = rig.store.pool.begin(&rig.scope).await.unwrap();
	rig.store
		.control_one_in_as(
			&mut *tx,
			run,
			Action::Pause,
			ControlSource::DeploymentAdministrator,
		)
		.await
		.unwrap();
	tx.commit().await.unwrap();

	// Every change waits at once: open and resolved of the first generation and
	// open of the second. Only the generation orders them.
	sqlx::query(
		"UPDATE card_intervention_requests SET obsolete = false, delivered_to = NULL \
		 WHERE run_id = $1",
	)
	.bind(run)
	.execute(pool)
	.await
	.unwrap();

	test_root(async |outside| settle::drain(outside, &rig.store, &rig.scope, rig.card).await).await;
	let notices = rig.notices().await;
	assert_eq!(notices.len(), 1);
	assert!(notices[0].contains("safety_stop"), "{}", notices[0]);
	assert!(!notices[0].contains("manual_pause"), "{}", notices[0]);

	// Re-arm resolved(gen 1) after gen 2 delivery and confirm it cannot clear gen 2.
	sqlx::query(
		"UPDATE card_intervention_requests SET obsolete = false \
		 WHERE run_id = $1 AND generation = 1 AND change_kind = 'resolved'",
	)
	.bind(run)
	.execute(pool)
	.await
	.unwrap();
	test_root(async |outside| settle::drain(outside, &rig.store, &rig.scope, rig.card).await).await;
	let gen2_state: String = sqlx::query_scalar(
		"SELECT state FROM run_interventions WHERE run_id = $1 AND generation = 2",
	)
	.bind(run)
	.fetch_one(pool)
	.await
	.unwrap();
	assert_eq!(gen2_state, "open");
}

#[rstest::rstest]
#[tokio::test]
async fn tenant_deletion_sets_explicit_provenance_and_blocks_intervention_delivery(
	#[future(awt)] database: DatabaseFixture,
) {
	use crate::apps::identity::repositories::tenant_deletions::{self, DeletionActor};
	use aidash_domain::identity::tenancy::deletion::Actor;
	let rig = Readers::new(database, 1).await;
	let run = rig.readers[0].0.id;
	let pool = rig.store.pool.fixture_driver();
	let _turn = rig.hold_turn();
	let before_rev: i64 =
		sqlx::query_scalar("SELECT control_revision FROM task_executions WHERE id = $1")
			.bind(run)
			.fetch_one(pool)
			.await
			.unwrap();

	// Open an Intervention before deletion.
	rig.store
		.control(&rig.scope, run, aidash_domain::RunControlAction::Pause)
		.await
		.unwrap();
	let after_pause_rev: i64 =
		sqlx::query_scalar("SELECT control_revision FROM task_executions WHERE id = $1")
			.bind(run)
			.fetch_one(pool)
			.await
			.unwrap();
	assert_eq!(after_pause_rev, before_rev + 1);

	// A deletion stops the Runs that hold an authority, as every admitted Run does.
	let authorization = crate::authorization::Authorization {
		pool: rig.store.pool.clone(),
	};
	let credential = test_root(async |outside| {
		authorization
			.issue_credential(outside, "acme", "alice", 3600, "fixture")
			.await
	})
	.await
	.unwrap()
	.credential
	.id;
	for id in [run, rig.conductor] {
		sqlx::query(
			"INSERT INTO authorization_execution \
			 (run_id, task_id, thread_id, tenant, credential_id, root_subject, subject_chain) \
			 SELECT id, task_id, thread_id, tenant, $2, 'alice', ARRAY['alice', 'fixture'] \
			 FROM task_executions WHERE id = $1",
		)
		.bind(id)
		.bind(credential)
		.execute(pool)
		.await
		.unwrap();
	}

	// Record Tenant Deletion directly in a Tenant-scoped transaction.
	let mut del_tx = rig.store.pool.begin(&rig.scope).await.unwrap();
	let deletion = tenant_deletions::record(
		del_tx.as_mut(),
		"acme",
		DeletionActor {
			kind: Actor::DeploymentAdministrator,
			identity: None,
		},
		7,
	)
	.await
	.unwrap();
	del_tx.commit().await.unwrap();

	// Active conductor Run transitioned to PAUSED with explicit system provenance
	// and typed pending->tenant_deletion marker.
	let (cond_ctrl, cond_src, cond_rev, cond_marker): (String, String, i64, Option<Uuid>) =
		sqlx::query_as(
			"SELECT control::text, control_source::text, control_revision, \
			 (pending->>'tenant_deletion')::uuid FROM task_executions WHERE id = $1",
		)
		.bind(rig.conductor)
		.fetch_one(pool)
		.await
		.unwrap();
	assert_eq!(cond_ctrl, "PAUSED");
	assert_eq!(cond_src, "system");
	assert!(cond_rev >= 1);
	assert_eq!(cond_marker, Some(deletion.id));

	// Deleted-Tenant Interventions must never be delivered.
	test_root(async |outside| settle::drain(outside, &rig.store, &rig.scope, rig.card).await).await;
	assert!(rig.notices().await.is_empty());

	// Wipe diagnostic causes.current_wait to prove restore gates strictly on
	// pending->'tenant_deletion' (ADR 0226 §3, ADR 0227 §3).
	{
		let mut wipe_tx = rig.store.pool.begin(&rig.scope).await.unwrap();
		let wipe_ids = crate::database::lock_order::SortedIds::new([run, rig.conductor]);
		crate::database::lock_order::execute_update_for_mode(
			wipe_tx.as_mut(),
			crate::database::lock_order::LockResource::TaskExecutions,
			wipe_ids
				.iter()
				.copied()
				.map(crate::database::lock_order::LockKey::Uuid)
				.collect(),
			crate::database::lock_order::LockMode::NoKeyUpdate,
			true,
			|update| {
				update
					.value_expr(
						reinhardt::query::Alias::new("causes"),
						reinhardt::query::Expr::cust("causes - 'current_wait'"),
					)
					.and_where(
						reinhardt::query::Expr::col("id")
							.is_in(wipe_ids.iter().copied().map(reinhardt::query::Expr::value)),
					);
			},
		)
		.await
		.unwrap();
		wipe_tx.commit().await.unwrap();
	}

	let mut restore_tx = rig.store.pool.begin(&rig.scope).await.unwrap();
	tenant_deletions::restore(
		restore_tx.as_mut(),
		&deletion,
		DeletionActor {
			kind: Actor::DeploymentAdministrator,
			identity: None,
		},
	)
	.await
	.unwrap();
	restore_tx.commit().await.unwrap();

	let (ctrl, rev, open_interventions): (String, i64, i64) = sqlx::query_as(
		"SELECT te.control::text, te.control_revision, \
		 (SELECT count(*) FROM run_interventions ri WHERE ri.run_id = te.id AND ri.state = 'open') \
		 FROM task_executions te WHERE te.id = $1",
	)
	.bind(run)
	.fetch_one(pool)
	.await
	.unwrap();
	assert_eq!(ctrl, "CANCELLED");
	assert!(rev > after_pause_rev);
	assert_eq!(
		open_interventions, 0,
		"restore must expire open Interventions"
	);
}

#[rstest::rstest]
#[tokio::test]
async fn card_writer_fair_dispatch_settles_request_despite_blocked_intervention(
	#[future(awt)] database: DatabaseFixture,
) {
	let rig = Readers::new(database, 1).await;
	let child_id = rig.readers[0].0.id;

	// Block Intervention delivery by holding an exclusive row lock on the Conductor row.
	// It is held before the pause, whose own task delivers the notice otherwise (#2704).
	let mut blocker = rig.store.pool.begin_elsewhere(&rig.scope).await.unwrap();
	crate::database::lock_order::scalar_one::<Uuid>(
		blocker.as_mut(),
		crate::database::lock_order::LockResource::TaskExecutions,
		vec![crate::database::lock_order::LockKey::Uuid(rig.conductor)],
		crate::database::lock_order::LockMode::Update,
		None,
		Query::select()
			.column("id")
			.from("task_executions")
			.and_where(Expr::col("id").eq(Expr::value(rig.conductor)))
			.to_owned(),
	)
	.await
	.unwrap();
	rig.store
		.control(&rig.scope, child_id, aidash_domain::RunControlAction::Pause)
		.await
		.unwrap();

	// Also queue a valid SettleRequest on the exact same Card.
	let task = running(&rig.store, &rig.scope, rig.card, Some(rig.root)).await;
	let request_id = Uuid::new_v4();
	let settle_state =
		aidash_domain::RunState::Waiting(Box::new(aidash_domain::WaitingState::Settle {
			request_id,
			resume: aidash_domain::ResumeState::Ready(Default::default()),
		}));
	let pending = aidash_domain::run_state::encode(&settle_state, &Default::default()).unwrap();
	let settling = Record {
		task_id: task.id,
		thread_id: rig.card,
		home_node: rig.store.deployment.to_string(),
		phase: crate::apps::execution::models::states::RunPhase::Waiting,
		pending: pending.into(),
		..run()
	};
	let key = format!("fair-complete-{}", task.id);
	let completion = Completion::new(task.id, &key, "done".into(), None);
	let mut db = rig.database.lease.handle();
	Record::objects()
		.create_with_conn(&mut db, &settling)
		.await
		.unwrap();
	SettleRequest::objects()
		.create_with_conn(
			&mut db,
			&SettleRequest {
				run_id: settling.id,
				request_id,
				tenant: "acme".into(),
				card_id: rig.card,
				task_id: task.id,
				owner: "alice".into(),
				completion_key: key,
				completion: Json(serde_json::to_value(&completion).unwrap()),
				abandon: Json(json!([])),
				tracked: false,
				control_revision: 0,
				attempts: 0,
				failures: 0,
				last_error: None,
				failed_at: None,
				created_at: chrono::Utc::now(),
			},
		)
		.await
		.unwrap();

	let threads = tokio::time::timeout(
		std::time::Duration::from_secs(10),
		test_root(async |outside| settle::drain(outside, &rig.store, &rig.scope, rig.card).await),
	)
	.await
	.expect("blocked Intervention must not starve Settle");
	assert_eq!(threads, [rig.card]);
	assert_eq!(
		test_root(async |outside| rig.store.task(outside, &rig.scope, task.id).await)
			.await
			.unwrap()
			.status,
		TaskStatus::Completed
	);
	assert!(rig.notices().await.is_empty());
	blocker.rollback().await.unwrap();

	// Once the lock clears, the pending Intervention still delivers cleanly.
	test_root(async |outside| settle::drain(outside, &rig.store, &rig.scope, rig.card).await).await;
	assert_eq!(rig.notices().await.len(), 1);
}

#[rstest::rstest]
#[tokio::test]
async fn egress_budget_pause_uses_typed_transition_and_run_interventions_gate(
	#[future(awt)] database: DatabaseFixture,
) {
	let rig = Readers::new(database, 1).await;
	let run = rig.readers[0].0.id;
	let pool = rig.store.pool.fixture_driver();

	let mut tx = rig.store.pool.begin(&rig.scope).await.unwrap();
	let paused = rig
		.store
		.pause_for_budget_in(
			tx.as_mut(),
			run,
			"acme",
			"Egress Budget Hard Limit reached; raise the limit, then resume the Run",
			"egress",
		)
		.await
		.unwrap();
	tx.commit().await.unwrap();
	assert!(paused.is_some());

	let (ctrl, src, rev, kind): (String, String, i64, String) = sqlx::query_as(
		"SELECT te.control::text, te.control_source::text, te.control_revision, ri.kind \
		 FROM task_executions te JOIN run_interventions ri ON ri.run_id = te.id \
		 WHERE te.id = $1 AND ri.state = 'open'",
	)
	.bind(run)
	.fetch_one(pool)
	.await
	.unwrap();
	assert_eq!(ctrl, "PAUSED");
	assert_eq!(src, "system");
	assert_eq!(rev, 1);
	assert_eq!(kind, "budget_stop");

	// Clear diagnostic causes.current_wait and verify egress refusal still sees
	// the open budget_stop Intervention.
	{
		let mut wipe_tx = rig.store.pool.begin(&rig.scope).await.unwrap();
		crate::database::lock_order::execute_update_for_mode(
			wipe_tx.as_mut(),
			crate::database::lock_order::LockResource::TaskExecutions,
			vec![crate::database::lock_order::LockKey::Uuid(run)],
			crate::database::lock_order::LockMode::NoKeyUpdate,
			true,
			|update| {
				update
					.value_expr(
						reinhardt::query::Alias::new("causes"),
						reinhardt::query::Expr::cust("causes - 'current_wait'"),
					)
					.and_where(
						reinhardt::query::Expr::col("id").eq(reinhardt::query::Expr::value(run)),
					);
			},
		)
		.await
		.unwrap();
		wipe_tx.commit().await.unwrap();
	}
	let mut tx = rig.store.pool.begin(&rig.scope).await.unwrap();
	let scope_id = aidash_domain::egress::ScopeId {
		tenant: "acme".into(),
		node: rig.readers[0].0.node.to_string(),
		scratch_space: rig.card,
	};
	assert!(
		crate::apps::execution::repositories::scope_egress::accounting::refused(
			&mut tx, &scope_id, run
		)
		.await
		.unwrap()
	);
	tx.commit().await.unwrap();
}

#[rstest::rstest]
#[tokio::test]
async fn non_cyclic_wait_graph_detects_unowned_participant_on_reconcile(
	#[future(awt)] database: DatabaseFixture,
) {
	use aidash_domain::topology::{
		self,
		journal::{AppliedTopology, Change, ParticipantBinding},
	};
	use std::collections::BTreeMap;

	let rig = Readers::new(database, 1).await;
	let raw = json!({
		"participants": [
			{"id": "lead", "agent": "worker@1.0.0", "why": "Leads"},
			{"id": "worker", "agent": "worker@1.0.0", "why": "Works"}
		],
		"threads": [{
			"id": "main",
			"participants": ["lead", "worker"],
			"writers": ["lead", "worker"],
			"ask": [["lead", "worker"]],
			"pass": [],
			"why": "Lead asks worker"
		}],
		"entry_points": ["lead"],
		"exit_points": ["lead"],
		"why_entry_exit": "Lead owns output"
	});
	let doc = topology::parse(&raw.to_string(), &topology::ALL_PARTICIPANTS).unwrap();
	let lead_task = running(&rig.store, &rig.scope, rig.card, Some(rig.root)).await;
	let worker_task = running(&rig.store, &rig.scope, rig.card, Some(rig.root)).await;
	let worker_run_id = rig.readers[0].0.id;
	let node = rig.readers[0].0.node.to_string();
	let binding = ParticipantBinding {
		agent: aidash_domain::registry::EntityRef {
			id: "worker".into(),
			version: "1.0.0".into(),
		},
		model: None,
		allowance: aidash_domain::subnodes::Allowance::default(),
		role_prompt: None,
		external_agent: None,
	};
	let stream = crate::apps::execution::models::subnode_journal::Stream {
		tenant: "acme".into(),
		node,
		card: rig.card,
		subnode: rig.card,
	};
	use crate::authorization::execution::conductor::journal;
	use aidash_domain::topology::journal::Command;
	let now = chrono::Utc::now();
	test_root(async |outside| {
		crate::apps::execution::models::subnode_journal::batch::transaction_with!(
			outside,
			&rig.store.pool,
			&rig.scope,
			async |tx| {
				let apply = Change::TopologyApplied(Box::new(AppliedTopology {
					document: doc.clone(),
					conductor: rig.conductor,
					links: BTreeMap::from([
						("lead".into(), lead_task.id),
						("worker".into(), worker_task.id),
					]),
					limits: BTreeMap::new(),
					bindings: BTreeMap::from([
						("lead".into(), binding.clone()),
						("worker".into(), binding.clone()),
					]),
					confirmed_inputs: Default::default(),
				}));
				stream
					.append(
						&mut **tx,
						Command {
							expected_sequence: 0,
							sender_task: None,
							trace_id: rig.card,
							cause: None,
							at: now,
							dedup_key: "apply-1".into(),
							change: apply,
						},
						Some(rig.card),
					)
					.await?;
				let mut saved = journal::read(&mut **tx, rig.card)
					.await?
					.expect("applied topology");
				for (name, task) in [("lead", lead_task.id), ("worker", worker_task.id)] {
					saved
						.append_in(
							&rig.store,
							&mut **tx,
							Change::ParticipantJoined {
								participant: name.into(),
								task,
							},
							format!("join-{name}"),
							None,
							now,
						)
						.await?;
				}
				for (name, run_id) in [("lead", rig.conductor), ("worker", worker_run_id)] {
					saved
						.append_in(
							&rig.store,
							&mut **tx,
							Change::RunBound {
								participant: name.into(),
								run: run_id,
							},
							format!("bind-{name}"),
							None,
							now,
						)
						.await?;
				}
				// Restore the actual members from the transaction-local Journal.
				let mut saved = journal::read(&mut **tx, rig.card)
					.await?
					.expect("bound participants");
				assert_eq!(saved.runtime.members["worker"].run, Some(worker_run_id));
				saved
					.runtime
					.work
					.start_item(
						&doc,
						&std::collections::BTreeSet::from(["lead".into()]),
						"work",
					)
					.unwrap();
				saved
					.runtime
					.work
					.ask_request(&doc, "lead", "main", "worker", "Need result", "req-1")
					.unwrap();
				saved.persist_in(&mut **tx, rig.card).await
			},
		)
		.await
	})
	.await
	.unwrap();

	// End worker's Run directly while lead still waits on worker (non-cyclic unowned wait).
	{
		let mut fail_tx = rig.store.pool.begin(&rig.scope).await.unwrap();
		crate::database::lock_order::execute_update_for_mode(
			fail_tx.as_mut(),
			crate::database::lock_order::LockResource::TaskExecutions,
			vec![crate::database::lock_order::LockKey::Uuid(worker_run_id)],
			crate::database::lock_order::LockMode::NoKeyUpdate,
			true,
			|update| {
				update
					.value(reinhardt::query::Alias::new("phase"), "FAILED")
					.and_where(
						reinhardt::query::Expr::col("id")
							.eq(reinhardt::query::Expr::value(worker_run_id)),
					);
			},
		)
		.await
		.unwrap();
		fail_tx.commit().await.unwrap();
	}

	let mut check_tx = rig.store.pool.begin(&rig.scope).await.unwrap();
	let unowned =
		crate::authorization::execution::conductor::work_queues::deadlock::detect_card_unowned_waits(
			&mut *check_tx,
			rig.card,
			"test",
		)
		.await
		.unwrap();
	check_tx.commit().await.unwrap();
	assert!(!unowned.is_empty());
	let expected_worker = aidash_domain::topology::team::deadlock::WaitNode::TeamParticipant {
		subnode: Some(rig.card),
		participant: "worker".into(),
	};
	let expected_lead = aidash_domain::topology::team::deadlock::WaitNode::TeamParticipant {
		subnode: Some(rig.card),
		participant: "lead".into(),
	};
	assert!(
		unowned
			.iter()
			.all(|wait| wait.terminal_blocker == expected_worker)
	);
	assert!(unowned.iter().any(|wait| wait.node == expected_lead));

	// Verify 30-second reconcile sweep evaluates cleanly on the same Card.
	let fed = crate::federation::Federation::fixture(rig.store.clone());
	let dep_scope = TenancyScope::Deployment(
		aidash_application::tenancy::DeploymentScopeReason::GenerationReconcile,
	);
	test_root(async |outside| {
		crate::authorization::execution::conductor::journal::reconcile::reconcile_subnode(
			outside, &fed, &dep_scope, rig.card,
		)
		.await
	})
	.await
	.unwrap();
}

impl Readers {
	async fn persisted_run(&self, id: Uuid) -> serde_json::Value {
		sqlx::query_scalar("SELECT to_jsonb(r) FROM task_executions r WHERE id=$1")
			.bind(id)
			.fetch_one(self.store.pool.fixture_driver())
			.await
			.unwrap()
	}

	async fn rejected_wait(
		&self,
		run: &crate::domain::Run,
		worker: Uuid,
		event: aidash_domain::run_state::RunEventKind,
		expected: &str,
	) {
		let before = self.persisted_run(run.id).await;
		let result = self.store.save_run(&self.scope, run, worker, event).await;
		// The Run row references its human request, so the database refuses a
		// missing one before the resolver check reads it.
		assert!(
			match &result {
				Err(crate::Error::Conflict(message)) => message.contains(expected),
				Err(error) => expected == "HumanRequest" && error.has_database_code("23503"),
				Ok(_) => false,
			},
			"expected {expected} conflict, got {result:?}"
		);
		assert_eq!(self.persisted_run(run.id).await, before);
	}
}

#[rstest::rstest]
#[tokio::test]
async fn worker_finishes_after_human_pause_and_resolves_intervention(
	#[future(awt)] database: DatabaseFixture,
) {
	use aidash_domain::run_state::{RunState, TerminalState};
	let rig = Readers::new(database, 1).await;
	let (mut run, worker) = rig.readers[0].clone();
	// The worker holds its pre-Pause snapshot and lease while human control commits.
	rig.store
		.control(&rig.scope, run.id, aidash_domain::RunControlAction::Pause)
		.await
		.unwrap();
	assert_eq!(rig.persisted_run(run.id).await["control"], "PAUSED");
	run.state = RunState::Completed(TerminalState {});
	rig.store
		.save_run(
			&rig.scope,
			&run,
			worker,
			aidash_domain::run_state::RunEventKind::Completed,
		)
		.await
		.unwrap();
	assert_eq!(rig.persisted_run(run.id).await["phase"], "COMPLETED");
	let states: Vec<String> =
		sqlx::query_scalar("SELECT state FROM run_interventions WHERE run_id=$1")
			.bind(run.id)
			.fetch_all(rig.store.pool.fixture_driver())
			.await
			.unwrap();
	assert_eq!(states, vec!["resolved"]);
}

#[rstest::rstest]
#[tokio::test]
async fn pause_cannot_hide_a_missing_human_request(#[future(awt)] database: DatabaseFixture) {
	use aidash_domain::run_state::{ResumeState, RunState, WaitingState};
	let rig = Readers::new(database, 1).await;
	let (mut run, worker) = rig.readers[0].clone();
	rig.store
		.control(&rig.scope, run.id, aidash_domain::RunControlAction::Pause)
		.await
		.unwrap();
	assert_eq!(rig.persisted_run(run.id).await["control"], "PAUSED");
	run.state = RunState::Waiting(Box::new(WaitingState::Human {
		request_id: Uuid::new_v4(),
		answer_by: None,
		resume: ResumeState::Ready(Default::default()),
	}));
	rig.rejected_wait(
		&run,
		worker,
		aidash_domain::run_state::RunEventKind::Waiting,
		"HumanRequest",
	)
	.await;
}

#[rstest::rstest]
#[tokio::test]
async fn capability_approval_must_belong_to_the_waiting_run(
	#[future(awt)] database: DatabaseFixture,
) {
	use aidash_domain::run_state::{ApprovalRef, RunState, ToolCallState, WaitingState};
	let rig = Readers::new(database, 2).await;
	let (mut run, worker) = rig.readers[0].clone();
	let approval_id = Uuid::new_v4();
	let pool = rig.store.pool.fixture_driver();
	sqlx::query("INSERT INTO core_records (id,tenant,owner,kind,state,revision,data) VALUES ($1,'acme','alice',$2,'approved',1,$3)").bind(approval_id).bind(aidash_application::capabilities::approvals::KINDS[0]).bind(json!({"run_id":rig.readers[1].0.id})).execute(pool).await.unwrap();
	run.state = RunState::Waiting(Box::new(WaitingState::Approval {
		approval: ApprovalRef::Capability { approval_id },
		resume: Box::new(ToolCallState::default()),
	}));
	rig.rejected_wait(
		&run,
		worker,
		aidash_domain::run_state::RunEventKind::WaitingForApproval,
		"CapabilityApproval",
	)
	.await;
	sqlx::query("UPDATE core_records SET data=$2 WHERE id=$1")
		.bind(approval_id)
		.bind(json!({"run_id":run.id}))
		.execute(pool)
		.await
		.unwrap();
	rig.store
		.save_run(
			&rig.scope,
			&run,
			worker,
			aidash_domain::run_state::RunEventKind::WaitingForApproval,
		)
		.await
		.expect("matching decided approval");
}

#[rstest::rstest]
#[tokio::test]
async fn save_run_enforces_atomic_wait_resolver_backing_rows(
	#[future(awt)] database: DatabaseFixture,
) {
	use aidash_domain::run_state::{
		ApprovalRef, ResumeState, RunState, ToolCallState, WaitingState,
	};

	let rig = Readers::new(database, 2).await;
	let (reader, worker) = &rig.readers[0];
	let mut missing_human = reader.clone();
	missing_human.state = RunState::Waiting(Box::new(WaitingState::Human {
		request_id: Uuid::new_v4(),
		answer_by: None,
		resume: ResumeState::Ready(Default::default()),
	}));
	rig.rejected_wait(
		&missing_human,
		*worker,
		aidash_domain::run_state::RunEventKind::Waiting,
		"HumanRequest",
	)
	.await;

	let mut missing_approval = reader.clone();
	missing_approval.state = RunState::Waiting(Box::new(WaitingState::Approval {
		approval: ApprovalRef::Capability {
			approval_id: Uuid::new_v4(),
		},
		resume: Box::new(ToolCallState::default()),
	}));
	rig.rejected_wait(
		&missing_approval,
		*worker,
		aidash_domain::run_state::RunEventKind::WaitingForApproval,
		"CapabilityApproval",
	)
	.await;

	let mut missing_operation = reader.clone();
	missing_operation.state = RunState::Waiting(Box::new(WaitingState::Operation {
		operation_id: Uuid::new_v4(),
		wake_at: chrono::Utc::now() + chrono::Duration::minutes(5),
		resume: Box::new(ToolCallState::default()),
	}));
	rig.rejected_wait(
		&missing_operation,
		*worker,
		aidash_domain::run_state::RunEventKind::WaitingForOperation,
		"Operation",
	)
	.await;

	let (reader2, worker2) = &rig.readers[1];
	let mut allowance = reader2.clone();
	allowance.state = RunState::Waiting(Box::new(WaitingState::ExternalAgentAllowance {
		resets_at: None,
		resume: Box::new(ToolCallState::default()),
	}));
	rig.store
		.save_run(
			&rig.scope,
			&allowance,
			*worker2,
			aidash_domain::run_state::RunEventKind::WaitingForExternalAgentAllowance,
		)
		.await
		.expect("ExternalAgentAllowance(None) opens its Intervention atomically");
	let restarted = store(&rig.database).await;
	test_root(async |outside| settle::drain(outside, &restarted, &rig.scope, rig.card).await).await;
	let notices = rig.notices().await;
	assert_eq!(notices.len(), 1);
	assert!(notices[0].contains("external_agent_allowance"));
}

#[rstest::rstest]
#[tokio::test]
async fn a_delayed_failure_cannot_charge_the_next_reader(#[future(awt)] database: DatabaseFixture) {
	let waiting = Waiting::new(database).await;
	let card = waiting.thread.id;
	let first = &waiting.store;
	let scope = &waiting.scope;
	let pool = first.pool.fixture_driver();
	let mut holder = first.pool.begin_elsewhere(scope).await.unwrap();
	crate::database::lock_order::scalar_one::<Uuid>(
		holder.as_mut(),
		crate::database::lock_order::LockResource::TaskExecutions,
		vec![crate::database::lock_order::LockKey::Uuid(waiting.run)],
		crate::database::lock_order::LockMode::NoKeyUpdate,
		None,
		Query::select()
			.column("id")
			.from("task_executions")
			.and_where(Expr::col("id").eq(Expr::value(waiting.run)))
			.to_owned(),
	)
	.await
	.unwrap();

	let mut selected = None;
	let result = test_root(async |outside| {
		crate::database::sweep::bounded(
			crate::apps::execution::models::subnode_journal::batch::transaction_with!(
				outside,
				&first.pool,
				scope,
				async |tx| settle::step(first, tx, card, &mut selected).await,
			),
		)
		.await
	})
	.await;
	let error = result
		.err()
		.expect("the recovery pass yields the locked Run");
	assert!(settle::retryable(&error));
	let attempt = selected.unwrap();
	assert_eq!(attempt.run, waiting.run);
	holder.rollback().await.unwrap();

	let peer = store(&waiting._database).await;
	assert_eq!(
		test_root(async |outside| settle::drain(outside, &peer, scope, card).await).await,
		[card]
	);
	let task = running(first, scope, card, None).await;
	let completion = Completion::new(task.id, "next", "next reader".into(), None);
	let next = leave_request(
		&waiting._database,
		card,
		&task,
		&completion,
		json!({"current_wait":{"kind":"settle","detail":"Settling"}}),
	)
	.await;
	for transient in [true, false] {
		assert!(
			!test_root(async |outside| settle::failed(
				outside, first, scope, card, attempt, &error, transient
			)
			.await)
			.await
			.unwrap()
		);
	}
	let untouched: bool = sqlx::query_scalar("SELECT attempts = 0 AND failures = 0 AND failed_at IS NULL AND last_error IS NULL FROM settle_requests WHERE run_id = $1")
		.bind(next).fetch_one(pool).await.unwrap();
	assert!(untouched);
	assert_eq!(
		test_root(async |outside| settle::drain(outside, first, scope, card).await).await,
		[card]
	);
	assert!(
		test_root(async |outside| settle::drain(outside, &peer, scope, card).await)
			.await
			.is_empty()
	);
	let count: i64 = sqlx::query_scalar(
		"SELECT count(*) FROM events WHERE data->>'run_id' = $1::text AND kind = 'execution.completed'",
	)
	.bind(next)
	.fetch_one(pool)
	.await
	.unwrap();
	assert_eq!(count, 1);
}

#[rstest::rstest]
#[tokio::test]
async fn a_pause_before_give_up_withdraws_authority(#[future(awt)] database: DatabaseFixture) {
	let waiting = Waiting::new(database).await;
	let card = waiting.thread.id;
	let pool = waiting.store.pool.fixture_driver();
	let created_at = sqlx::query_scalar(
		"UPDATE settle_requests SET failures = 3 WHERE run_id = $1 RETURNING created_at",
	)
	.bind(waiting.run)
	.fetch_one(pool)
	.await
	.unwrap();
	{
		let mut tx = waiting.store.pool.begin(&waiting.scope).await.unwrap();
		crate::database::lock_order::execute_update_for_mode(
			tx.as_mut(),
			crate::database::lock_order::LockResource::TaskExecutions,
			vec![crate::database::lock_order::LockKey::Uuid(waiting.run)],
			crate::database::lock_order::LockMode::NoKeyUpdate,
			true,
			|update| {
				update
					.value(reinhardt::query::Alias::new("control"), "PAUSED")
					.value_expr(
						reinhardt::query::Alias::new("control_source"),
						reinhardt::query::Expr::cust("CASE WHEN control IS DISTINCT FROM 'PAUSED' THEN 'system' ELSE control_source END"),
					)
					.value_expr(
						reinhardt::query::Alias::new("control_revision"),
						reinhardt::query::Expr::cust("CASE WHEN control IS DISTINCT FROM 'PAUSED' THEN control_revision + 1 ELSE control_revision END"),
					)
					.and_where(
						reinhardt::query::Expr::col(reinhardt::query::Alias::new("id"))
							.eq(reinhardt::query::Expr::value(waiting.run)),
					);
			},
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
	}
	test_root(async |outside| {
		settle::give_up(
			outside,
			&waiting.store,
			&waiting.scope,
			card,
			settle::Attempt {
				run: waiting.run,
				created_at,
			},
		)
		.await
	})
	.await
	.unwrap();
	assert_eq!(
		crate::database::test_root(async |outside| waiting
			.store
			.task(outside, &waiting.scope, waiting.task.id)
			.await)
		.await
		.unwrap()
		.status,
		TaskStatus::Running
	);
	assert!(waiting.scalar::<bool>("SELECT control = 'PAUSED' AND causes->>'current_wait' IS NULL AND phase NOT IN ('FAILED','CANCELLED','COMPLETED') FROM task_executions WHERE id = $1").await);
	assert_eq!(
		waiting
			.scalar::<i64>("SELECT count(*) FROM settle_requests WHERE run_id = $1")
			.await,
		0
	);
}

#[rstest::rstest]
#[tokio::test]
async fn a_busy_card_yields_to_an_independent_card(#[future(awt)] database: DatabaseFixture) {
	let waiting = Waiting::new(database).await;
	let store = &waiting.store;
	let scope = &waiting.scope;
	let busy = waiting.thread.id;
	let other = store
		.create_thread(scope, "alice", "Independent Card")
		.await
		.unwrap();
	let task = running(store, scope, other.id, None).await;
	leave_request(
		&waiting._database,
		other.id,
		&task,
		&Completion::new(task.id, "other", "done".into(), None),
		json!({"current_wait":{"kind":"settle","detail":"Settling"}}),
	)
	.await;
	let mut holder = store.pool.begin_elsewhere(scope).await.unwrap();
	assert!(
		settle::CardHead::lock_ordered(&mut *holder, busy)
			.await
			.unwrap()
	);
	for _ in 0..2 {
		let pass = crate::database::sweep::bounded(test_root(async |outside| {
			settle::drain(outside, store, scope, busy).await
		}));
		assert!(
			tokio::time::timeout(std::time::Duration::from_secs(5), pass)
				.await
				.unwrap()
				.is_empty()
		);
	}
	assert!(waiting.scalar::<bool>("SELECT attempts = 0 AND failures = 0 AND last_error IS NULL FROM settle_requests WHERE run_id = $1").await);
	assert_eq!(
		crate::database::sweep::bounded(test_root(async |outside| settle::drain(
			outside, store, scope, other.id
		)
		.await))
		.await,
		[other.id]
	);
	holder.rollback().await.unwrap();
	assert_eq!(
		crate::database::sweep::bounded(test_root(async |outside| settle::drain(
			outside, store, scope, busy
		)
		.await))
		.await,
		[busy]
	);
}

/// A Run that its worker still holds in `state`, so that the test can leave the
/// Settle Request the way the worker's completion does.
struct Held {
	store: Store,
	scope: TenancyScope,
	card: Uuid,
	task: Task,
	run: Uuid,
	database: DatabaseFixture,
}

impl Held {
	async fn new(
		database: DatabaseFixture,
		context: aidash_domain::context::Context,
		state: aidash_domain::RunState,
	) -> Self {
		database.tenant("acme").await;
		let store = store(&database).await;
		let scope = crate::tenant_roots::tenant_scope(&store, "acme").await;
		let card = store
			.create_thread(&scope, "alice", "Held Run")
			.await
			.unwrap()
			.id;
		let task = running(&store, &scope, card, None).await;
		let owner = Uuid::new_v4();
		let record = Record {
			task_id: task.id,
			thread_id: card,
			home_node: "aidash://settle-writer".into(),
			context: json!(context).into(),
			lease_owner: Some(owner),
			..run()
		};
		let mut db = database.lease.handle();
		Record::objects()
			.create_with_conn(&mut db, &record)
			.await
			.unwrap();
		let mut tx = store.pool.begin(&scope).await.unwrap();
		crate::apps::execution::models::RunLease::take(tx.as_mut(), record.id, owner, 60)
			.await
			.unwrap();
		tx.commit().await.unwrap();
		let held = Self {
			store,
			scope,
			card,
			task,
			run: record.id,
			database,
		};
		held.save(state).await;
		held
	}

	async fn save(&self, state: aidash_domain::RunState) {
		sqlx::query("UPDATE task_executions SET phase = $2, pending = $3 WHERE id = $1")
			.bind(self.run)
			.bind(state.phase().as_str())
			.bind(aidash_domain::run_state::encode(&state, &Default::default()).unwrap())
			.execute(self.store.pool.fixture_driver())
			.await
			.unwrap();
	}

	/// The worker's completion leaves the end of the Run to the Card Writer.
	async fn leave(&self, completion: &Completion) {
		let mut tx = self.store.pool.begin(&self.scope).await.unwrap();
		settle::enter(
			&mut tx,
			self.card,
			self.task.id,
			self.run,
			"alice",
			&completion.message_id.to_string(),
			completion,
			crate::apps::execution::repositories::store::Publication::by(self.run, false),
			&[],
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
	}

	async fn requests(&self) -> i64 {
		sqlx::query_scalar(
			"SELECT count(*) FROM settle_requests WHERE run_id = $1 AND failed_at IS NULL",
		)
		.bind(self.run)
		.fetch_one(self.store.pool.fixture_driver())
		.await
		.unwrap()
	}
}

/// The worker saves the final response, then leaves before it can save the
/// history. The Card Writer puts the reply there, once, however the Run ends.
#[rstest::rstest]
#[case::settled(false)]
#[case::given_up(true)]
#[tokio::test]
async fn the_card_writer_stores_the_final_reply_once(
	#[future(awt)] database: DatabaseFixture,
	#[case] gives_up: bool,
) {
	use aidash_domain::context::ContextEvent;
	use aidash_domain::{RunState, ToolCallState};
	const REPLY: &str = "The report is checked.";
	let held = Held::new(
		database,
		Default::default(),
		RunState::ToolCall(Box::new(ToolCallState {
			response: aidash_domain::provider::ModelResponse {
				text: REPLY.into(),
				usage_complete: true,
				..Default::default()
			},
			response_epoch: 5,
			finalizing: true,
			..Default::default()
		})),
	)
	.await;
	let completion = Completion::new(held.task.id, "final", REPLY.into(), None);
	held.leave(&completion).await;

	// A new Store stands for the restarted process; it never saw the worker.
	let restarted = store(&held.database).await;
	if gives_up {
		let created_at = sqlx::query_scalar(
			"UPDATE settle_requests SET failures = 3, last_error = 'no route' WHERE run_id = $1 RETURNING created_at",
		)
		.bind(held.run)
		.fetch_one(restarted.pool.fixture_driver())
		.await
		.unwrap();
		test_root(async |outside| {
			settle::give_up(
				outside,
				&restarted,
				&held.scope,
				held.card,
				settle::Attempt {
					run: held.run,
					created_at,
				},
			)
			.await
		})
		.await
		.unwrap();
	}
	test_root(async |outside| settle::drain(outside, &restarted, &held.scope, held.card).await)
		.await;

	let ended = crate::database::test_root(async |outside| {
		restarted.run(outside, &held.scope, held.run).await
	})
	.await
	.unwrap();
	assert_eq!(
		ended.phase(),
		if gives_up {
			aidash_domain::RunPhase::Failed
		} else {
			aidash_domain::RunPhase::Completed
		}
	);
	let replies: Vec<(i64, &str)> = ended
		.context
		.events()
		.filter_map(|event| match event {
			ContextEvent::Assistant { epoch, text, .. } => Some((*epoch, text.as_str())),
			_ => None,
		})
		.collect();
	assert_eq!(replies, [(5, REPLY)]);
	assert_eq!(held.requests().await, 0);
}

/// What an External Agent seat that holds team work waits for when a person ends
/// it: a declined sign-in, or an uncertain turn the person gives up.
#[derive(Clone, Copy, Debug)]
enum SeatWait {
	SignIn,
	Reconciliation,
}

/// The Card Writer ends such a seat from its wait as `could_not`. When the
/// authority changed meanwhile, a worker gets the seat's own turn back and
/// reads the person's answer again.
#[rstest::rstest]
#[tokio::test]
async fn a_seat_that_a_person_ended_settles_from_its_wait(
	#[future(awt)] database: DatabaseFixture,
	#[values(SeatWait::SignIn, SeatWait::Reconciliation)] wait: SeatWait,
	#[values(false, true)] handed_back: bool,
) {
	use aidash_domain::external_agent::{
		ExternalAgentAuthMode, ExternalAgentAuthorizationBasis, ExternalAgentSnapshot, Harness,
		ProfileHoldKind,
	};
	use aidash_domain::run_state::TerminalKind;
	use aidash_domain::{RunPhase, RunState, ToolCallState, WaitingState};
	let turn = ToolCallState {
		response: aidash_domain::provider::ModelResponse {
			tool_calls: vec![aidash_domain::provider::ToolCall {
				id: "external_agent_seat:2".into(),
				name: "external_agent_seat".into(),
				arguments: json!({"turn": 2}),
			}],
			usage_complete: true,
			..Default::default()
		},
		response_epoch: 9,
		..Default::default()
	};
	let seat = ExternalAgentSnapshot {
		entry: aidash_domain::registry::EntityRef {
			id: "claude-ext".into(),
			version: "1.0.0".into(),
		},
		harness: Harness::ClaudeCode,
		model: None,
		guidance: None,
		auth_mode: ExternalAgentAuthMode::SubscriptionOAuth,
		authorization: ExternalAgentAuthorizationBasis::DirectSeat {
			seat_id: "worker".into(),
			topology_revision: 1,
		},
	};
	let held = Held::new(
		database,
		aidash_domain::context::Context::admitted_external_agent(seat, Default::default()),
		RunState::ToolCall(Box::new(turn.clone())),
	)
	.await;
	let waiting = match wait {
		SeatWait::SignIn => WaitingState::ProfileHold {
			hold_id: Uuid::new_v4(),
			hold_generation: 1,
			hold: ProfileHoldKind::SignIn,
			resume: Box::new(turn.clone()),
		},
		SeatWait::Reconciliation => {
			let run = crate::database::test_root(async |outside| {
				held.store.run(outside, &held.scope, held.run).await
			})
			.await
			.unwrap();
			let request = held
				.store
				.human_request(
					&held.scope,
					&run,
					"CONFIRMATION",
					"What happened to this turn?",
					"reconcile",
				)
				.await
				.unwrap();
			WaitingState::Reconciliation {
				request_id: request.id,
				key: "operation".into(),
				resume: Box::new(turn.clone()),
			}
		}
	};
	held.save(RunState::Waiting(Box::new(waiting))).await;

	let reason = "A person ended this External Agent turn.";
	let mut completion = Completion::new(held.task.id, "refused", reason.into(), None);
	completion.outcome = Some(aidash_domain::goal::TaskOutcome::CouldNot);
	completion.outcome_reason = Some(reason.into());
	held.leave(&completion).await;
	if handed_back {
		sqlx::query(
			"UPDATE task_executions SET control_revision = control_revision + 1 WHERE id = $1",
		)
		.bind(held.run)
		.execute(held.store.pool.fixture_driver())
		.await
		.unwrap();
	}
	test_root(async |outside| settle::drain(outside, &held.store, &held.scope, held.card).await)
		.await;

	let run = crate::database::test_root(async |outside| {
		held.store.run(outside, &held.scope, held.run).await
	})
	.await
	.unwrap();
	let task = crate::database::test_root(async |outside| {
		held.store.task(outside, &held.scope, held.task.id).await
	})
	.await
	.unwrap();
	assert_eq!(held.requests().await, 0);
	if handed_back {
		assert_eq!(json!(run.state.tool().unwrap()), json!(turn));
		assert_eq!(task.status, TaskStatus::Running);
	} else {
		assert_eq!(run.phase(), RunPhase::Failed);
		assert_eq!(run.causes.ended_by(), Some(TerminalKind::CouldNot));
		assert_eq!(task.status, TaskStatus::Failed);
		assert_eq!(run.context.events().len(), 0, "no model wrote a reply");
	}
}
