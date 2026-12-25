//! #1847, ADR 0222: the Card Writer settles a Settle Request that a previous
//! process left behind, and gives up on one that keeps failing.
use super::Store;
use super::targeted_leases::run_fixtures::run;
use crate::apps::execution::models::{Run as Record, SettleRequest};
use crate::apps::execution::repositories::settle;
use crate::apps::execution::tests::native_database::{DatabaseFixture, database};
use aidash_application::tenancy::TenancyScope;
use aidash_domain::nodes::DeploymentId;
use aidash_domain::{NewTask, Task, TaskStatus, Thread, deliverable::Completion};
use reinhardt::db::orm::{Json, Model as _};
use reinhardt::query::{Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder};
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
	crate::database::native::query(
		&Query::update()
			.table("tasks")
			.value("status", "RUNNING")
			.value("owner", "alice")
			.and_where(Expr::col("id").eq(Expr::value(task.id)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	store.task(scope, task.id).await.unwrap()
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
	let threads = settle::drain(&restarted, &waiting.scope, waiting.thread.id).await;
	assert_eq!(threads, [waiting.thread.id]);
	let task = waiting
		.store
		.task(&waiting.scope, waiting.task.id)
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
	settle::drain(&waiting.store, &waiting.scope, waiting.thread.id).await;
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
		!settle::waiting(&waiting.store)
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
	let mut holder = pool.begin().await.unwrap();
	sqlx::query("SELECT id FROM task_executions WHERE id = $1 FOR NO KEY UPDATE")
		.bind(could_not_run)
		.fetch_one(&mut *holder)
		.await
		.unwrap();

	// The restarted process never saw the workers.
	let restarted = store(&database).await;
	let drain = tokio::spawn({
		let scope = scope.clone();
		async move { settle::drain(&restarted, &scope, thread.id).await }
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
		let status = first.task(&scope, *task).await.unwrap().status;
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
			readers.push((store.run(&scope, record.id).await.unwrap(), owner));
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
		sqlx::query("UPDATE threads SET conducted=true WHERE id=$1")
			.bind(card)
			.execute(store.pool.fixture_driver())
			.await
			.unwrap();
		Self {
			database,
			store,
			scope,
			card,
			conductor: record.id,
			readers,
		}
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
	settle::drain(&restarted, &rig.scope, rig.card).await;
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
	settle::drain(&restarted, &rig.scope, rig.card).await;
	assert_eq!(rig.notices().await, notices);
}

impl Readers {
	async fn board(&self) -> aidash_domain::threads::kanban::Board {
		use crate::authorization::{Authorization, access::Access, identity::SubjectIdentity};
		let auth = Authorization {
			pool: self.store.pool.clone(),
		};
		let issued = auth
			.issue_credential("acme", "alice", 3600, "fixture")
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
	settle::drain(&rig.store, &rig.scope, rig.card).await;
	assert_eq!(rig.notices().await.len(), 1);
}

#[rstest::rstest]
#[tokio::test]
async fn fifty_pauses_commit_under_card_lock_and_restart_batches_one_notice(
	#[future(awt)] database: DatabaseFixture,
) {
	let rig = Readers::new(database, 50).await;
	let mut holder = rig.store.pool.begin(&rig.scope).await.unwrap();
	assert!(
		crate::apps::execution::models::CardHead::lock(&mut *holder, rig.card)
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
		settle::waiting(&restarted)
			.await
			.unwrap()
			.contains(&("acme".to_string(), rig.card))
	);
	holder.rollback().await.unwrap();
	settle::drain(&restarted, &rig.scope, rig.card).await;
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
		crate::apps::execution::models::CardHead::lock(&mut *holder, rig.card)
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
	settle::drain(&rig.store, &rig.scope, rig.card).await;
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
	settle::drain(&rig.store, &rig.scope, rig.card).await;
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
	let mut claim = pool.begin().await.unwrap();
	sqlx::query("SELECT id FROM task_executions WHERE id=$1 FOR UPDATE")
		.bind(rig.conductor)
		.fetch_one(&mut *claim)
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
		settle::drain(&rig.store, &rig.scope, rig.card),
	)
	.await
	.expect("the recipient lock must not block Card turns");
	assert!(rig.notices().await.is_empty());
	let pending:i64=sqlx::query_scalar("SELECT count(*) FROM card_intervention_requests WHERE card_id=$1 AND delivered_to IS NULL AND NOT obsolete").bind(rig.card).fetch_one(pool).await.unwrap();
	assert_eq!(pending, 2);
	claim.rollback().await.unwrap();
	settle::drain(&rig.store, &rig.scope, rig.card).await;
	assert_eq!(rig.notices().await.len(), 1);
	assert!(
		!settle::waiting(&rig.store)
			.await
			.unwrap()
			.contains(&("acme".into(), rig.card))
	);
	let previous = rig.store.run(&rig.scope, rig.conductor).await.unwrap();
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
		settle::waiting(&restarted)
			.await
			.unwrap()
			.contains(&("acme".into(), rig.card))
	);
	for _ in 0..2 {
		settle::drain(&restarted, &rig.scope, rig.card).await;
	}
	let notices = rig.notices().await;
	assert_eq!(notices.len(), 1);
	assert_eq!(notices[0].matches("manual_pause").count(), 2);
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
	let deferred = settle::defer(
		&mut tx,
		task.id,
		record.id,
		"alice",
		"done-key",
		&completion,
		crate::apps::execution::repositories::store::Publication::by(record.id, false),
		&[],
	)
	.await
	.unwrap();
	// A non-conducted single Task may stay synchronous unless held work exists;
	// verify Settle transition directly via `machine::next` + SQL contract when
	// not deferred by `settling_card`.
	if deferred.is_none() {
		let request_id = Uuid::new_v4();
		let current = first.run(&scope, record.id).await.unwrap();
		let transition = aidash_domain::run_state::machine::next(
			aidash_domain::run_state::RunSlot::from_run(&current),
			aidash_domain::run_state::RunEvent::EnterSettle {
				request_id,
				task_id: task.id,
				card_id: card.id,
			},
			chrono::Utc::now(),
		)
		.unwrap();
		let pending =
			aidash_domain::run_state::encode(&transition.slot.state, &transition.slot.recovery)
				.unwrap();
		let causes = serde_json::to_value(&transition.slot.causes).unwrap();
		crate::database::native::query(
			&Query::insert()
				.into_table(reinhardt::query::Alias::new("settle_requests"))
				.columns(
					[
						"run_id",
						"request_id",
						"tenant",
						"card_id",
						"task_id",
						"owner",
						"completion_key",
						"completion",
						"abandon",
						"tracked",
						"control_revision",
					]
					.map(reinhardt::query::Alias::new),
				)
				.values_panic([
					Expr::value(record.id),
					Expr::value(request_id),
					Expr::value("acme"),
					Expr::value(card.id),
					Expr::value(task.id),
					Expr::value("alice"),
					Expr::value("done-key"),
					Expr::value(serde_json::to_value(&completion).unwrap()),
					Expr::value(json!([])),
					Expr::value(false),
					Expr::value(0_i64),
				])
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut *tx)
		.await
		.unwrap();
		crate::database::native::query(
			&Query::update()
				.table(reinhardt::query::Alias::new("task_executions"))
				.value(reinhardt::query::Alias::new("phase"), "WAITING")
				.value(reinhardt::query::Alias::new("pending"), pending)
				.value(reinhardt::query::Alias::new("causes"), causes)
				.value_expr(
					reinhardt::query::Alias::new("lease_owner"),
					Expr::cust("NULL"),
				)
				.value_expr(
					reinhardt::query::Alias::new("revision"),
					Expr::cust("revision + 1"),
				)
				.and_where(Expr::col("id").eq(Expr::value(record.id)))
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut *tx)
		.await
		.unwrap();
		RunLease::clear(tx.as_mut(), record.id).await.unwrap();
	}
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
	let loaded = first.run(&scope, record.id).await.unwrap();
	assert!(matches!(
		loaded.state.settle_wait(),
		Some((id, ResumeState::Thinking(ThinkingState { force_thread_read_compaction: true, .. })))
			if id == request_id
	));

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
	let threads = settle::drain(&first, &scope, card.id).await;
	assert_eq!(threads, [card.id]);
	let restored = first.run(&scope, record.id).await.unwrap();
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
	rig.store
		.control(&rig.scope, child_id, aidash_domain::RunControlAction::Pause)
		.await
		.unwrap();

	// Hold FOR UPDATE on recipient row (simulating Decline / Activation claim).
	let mut holder = pool.begin().await.unwrap();
	sqlx::query("SELECT id FROM task_executions WHERE id = $1 FOR UPDATE")
		.bind(rig.conductor)
		.fetch_one(&mut *holder)
		.await
		.unwrap();

	let err = settle::interventions::turn(&rig.store, &rig.scope, rig.card)
		.await
		.unwrap_err();
	assert!(
		settle::retryable(&err),
		"FOR UPDATE contention on recipient FK parent must be retryable (55P03): {err:?}"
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
		crate::apps::execution::models::RunInbox::lock(&mut *inbox_tx, rig.conductor)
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
	settle::drain(&rig.store, &rig.scope, rig.card).await;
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

	// Invert timestamps and ensure all rows look active/unprocessed to simulate
	// reverse-order arrival: open(gen 2) arrives earliest, resolved(gen 1) next,
	// open(gen 1) last.
	let now = chrono::Utc::now();
	sqlx::query(
		"UPDATE card_intervention_requests SET obsolete = false, delivered_to = NULL, \
		 created_at = CASE \
		   WHEN generation = 2 THEN $2 - interval '30 seconds' \
		   WHEN generation = 1 AND change_kind = 'resolved' THEN $2 - interval '20 seconds' \
		   ELSE $2 - interval '10 seconds' \
		 END \
		 WHERE run_id = $1",
	)
	.bind(run)
	.bind(now)
	.execute(pool)
	.await
	.unwrap();

	settle::drain(&rig.store, &rig.scope, rig.card).await;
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
	settle::drain(&rig.store, &rig.scope, rig.card).await;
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

	// Record Tenant Deletion directly in a Deployment Admin transaction.
	let mut del_tx = rig
		.store
		.pool
		.begin(&TenancyScope::Deployment(
			aidash_application::tenancy::DeploymentScopeReason::TenantAdministration,
		))
		.await
		.unwrap();
	let deletion = tenant_deletions::record(
		del_tx.as_mut(),
		"acme",
		DeletionActor {
			kind: Actor::TenantAdministrator,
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
	settle::drain(&rig.store, &rig.scope, rig.card).await;
	assert!(rig.notices().await.is_empty());

	// Wipe diagnostic causes.current_wait to prove restore gates strictly on
	// pending->'tenant_deletion' (ADR 0226 §3, ADR 0227 §3).
	sqlx::query("UPDATE task_executions SET causes = causes - 'current_wait' WHERE id IN ($1, $2)")
		.bind(run)
		.bind(rig.conductor)
		.execute(pool)
		.await
		.unwrap();

	let mut restore_tx = rig
		.store
		.pool
		.begin(&TenancyScope::Deployment(
			aidash_application::tenancy::DeploymentScopeReason::TenantAdministration,
		))
		.await
		.unwrap();
	tenant_deletions::restore(
		restore_tx.as_mut(),
		&deletion,
		DeletionActor {
			kind: Actor::TenantAdministrator,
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
	let pool = rig.store.pool.fixture_driver();
	let child_id = rig.readers[0].0.id;
	rig.store
		.control(&rig.scope, child_id, aidash_domain::RunControlAction::Pause)
		.await
		.unwrap();

	// Also queue a valid SettleRequest on the exact same Card.
	let task = running(&rig.store, &rig.scope, rig.card, None).await;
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
	drop(db);

	// Block Intervention delivery by holding FOR UPDATE on the Conductor row.
	let mut blocker = pool.begin().await.unwrap();
	sqlx::query("SELECT id FROM task_executions WHERE id = $1 FOR UPDATE")
		.bind(rig.conductor)
		.fetch_one(&mut *blocker)
		.await
		.unwrap();

	let threads = tokio::time::timeout(
		std::time::Duration::from_secs(10),
		settle::drain(&rig.store, &rig.scope, rig.card),
	)
	.await
	.expect("blocked Intervention must not starve Settle");
	assert_eq!(threads, [rig.card]);
	assert_eq!(
		rig.store.task(&rig.scope, task.id).await.unwrap().status,
		TaskStatus::Completed
	);
	assert!(rig.notices().await.is_empty());
	blocker.rollback().await.unwrap();

	// Once the lock clears, the pending Intervention still delivers cleanly.
	settle::drain(&rig.store, &rig.scope, rig.card).await;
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
	sqlx::query("UPDATE task_executions SET causes = causes - 'current_wait' WHERE id = $1")
		.bind(run)
		.execute(pool)
		.await
		.unwrap();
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
	let pool = rig.store.pool.fixture_driver();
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
	let lead_task = running(&rig.store, &rig.scope, rig.card, None).await;
	let worker_task = running(&rig.store, &rig.scope, rig.card, None).await;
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
	};
	let stream = crate::apps::execution::models::subnode_journal::Stream {
		tenant: "acme".into(),
		node,
		card: rig.card,
		subnode: rig.card,
	};
	let mut saved = crate::authorization::execution::conductor::Saved {
		document: doc.clone(),
		revision: 1,
		subnode: Some(aidash_domain::subnodes::SubnodeId(rig.card)),
		stream: Some(stream),
		state: Default::default(),
		runtime: Default::default(),
	};
	let now = chrono::Utc::now();
	crate::apps::execution::models::subnode_journal::batch::transaction!(
		&rig.store.pool,
		&rig.scope,
		async |tx| {
			saved
				.append_in(
					&rig.store,
					&mut **tx,
					Change::TopologyApplied(Box::new(AppliedTopology {
						document: doc.clone(),
						conductor: rig.conductor,
						links: BTreeMap::from([
							("lead".into(), lead_task.id),
							("worker".into(), worker_task.id),
						]),
						limits: BTreeMap::new(),
						bindings: BTreeMap::from([
							("lead".into(), binding.clone()),
							("worker".into(), binding),
						]),
					})),
					"apply-1".into(),
					None,
					now,
				)
				.await?;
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
			saved.runtime.members.insert(
				"lead".into(),
				crate::authorization::execution::conductor::teams::Member {
					task: lead_task.id,
					run: Some(rig.conductor),
					pending: vec![],
					allowance: aidash_domain::subnodes::Allowance::default(),
					agent: aidash_domain::registry::EntityRef {
						id: "worker".into(),
						version: "1.0.0".into(),
					},
					receives_node_inputs: false,
					model: None,
					role_prompt: None,
					returned: false,
				},
			);
			saved.runtime.members.insert(
				"worker".into(),
				crate::authorization::execution::conductor::teams::Member {
					task: worker_task.id,
					run: Some(worker_run_id),
					pending: vec![],
					allowance: aidash_domain::subnodes::Allowance::default(),
					agent: aidash_domain::registry::EntityRef {
						id: "worker".into(),
						version: "1.0.0".into(),
					},
					receives_node_inputs: false,
					model: None,
					role_prompt: None,
					returned: false,
				},
			);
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
	.unwrap();

	// End worker's Run directly while lead still waits on worker (non-cyclic unowned wait).
	sqlx::query("UPDATE task_executions SET phase = 'FAILED' WHERE id = $1")
		.bind(worker_run_id)
		.execute(pool)
		.await
		.unwrap();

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
	assert_eq!(unowned.len(), 1);
	assert_eq!(
		unowned[0].terminal,
		aidash_domain::topology::team::deadlock::WaitNode::TeamParticipant {
			participant: "worker".into()
		}
	);
	assert!(unowned[0].waiters.contains(
		&aidash_domain::topology::team::deadlock::WaitNode::TeamParticipant {
			participant: "lead".into()
		}
	));

	// Verify 30-second reconcile sweep evaluates cleanly on the same Card.
	let fed = rig.database.federation(rig.store.clone());
	let dep_scope = TenancyScope::Deployment(
		aidash_application::tenancy::DeploymentScopeReason::GenerationReconcile,
	);
	crate::authorization::execution::conductor::journal::reconcile::reconcile_subnode(
		&fed, &dep_scope, rig.card,
	)
	.await
	.unwrap();
}
