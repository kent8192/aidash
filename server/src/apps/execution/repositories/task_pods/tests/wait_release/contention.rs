//! Replay the original combined Apply and dispatch to expose both wait edges.
//! Production settlement and admission have separate owners.
//! The tests exercise those primitives without a model response or a live queue.
use super::{Completion, DatabaseFixture, Rig, StubState, database, running};
use crate::database::fixture::AccessFixture as _;
use crate::database::fixture::PoolFixture as _;
use crate::{
	Error, Result,
	apps::{
		execution::repositories::{operations::pods, subnodes::require_writable, task_pods},
		identity::repositories::subnodes::{Creation, Management},
	},
	authorization::{access::Access, identity::SubjectIdentity},
	database::native::{self, Pool, Transaction},
	federation::Federation,
};
use aidash_application::{
	OutsideTx,
	ports::subnodes::{CreateScope, ManageScope},
	subnodes::Create,
	tenancy::TEST_FIXTURE,
};
use aidash_domain::{
	RunMetadata, TaskStatus,
	capabilities::faults::PodFault,
	registry::EntityRef,
	subnodes::{Allowance, SubnodeId},
};
use reinhardt::query::{
	Expr, ExprTrait, IntoIden, PostgresQueryBuilder, Query, QueryStatementBuilder, SimpleExpr,
};
use tokio::time::{Duration, timeout};
use uuid::Uuid;

const WATCHDOG: Duration = Duration::from_secs(8);

/// Poll the cluster on a task of its own, as another worker would.
async fn refresh_capacity(store: &crate::store::Store) -> Option<u64> {
	let store = store.clone();
	tokio::spawn(async move {
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| task_pods::cluster::refresh(outside, &store).await,
		))
		.await
	})
	.await
	.unwrap()
}

/// [`refresh_capacity`] that may use a cached reading.
async fn read_capacity(store: &crate::store::Store) -> Option<u64> {
	let store = store.clone();
	tokio::spawn(async move {
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| task_pods::cluster::largest_free_bytes(outside, &store).await,
		))
		.await
	})
	.await
	.unwrap()
}

async fn pid(access: &mut Access) -> i32 {
	native::query_scalar(
		&Query::select()
			.expr(SimpleExpr::FunctionCall(
				"pg_backend_pid".into_iden(),
				vec![],
			))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut **access.tx)
	.await
	.unwrap()
}

// Use a separate pool and a fresh transaction per snapshot. Never join a
// contested business lock, inspect another database or log statement text.
async fn wait_for_pid(observer: &Pool, sql: String) -> i32 {
	loop {
		if let Some(pid) = native::query_scalar(&sql)
			.scalar_optional(observer.in_scope(&TEST_FIXTURE))
			.await
			.unwrap()
		{
			return pid;
		}
		// Avoid a busy loop on the shared database while a participant starts.
		tokio::time::sleep(Duration::from_millis(10)).await;
	}
}

fn blocked_by(holder: i32) -> SimpleExpr {
	let blockers = SimpleExpr::FunctionCall(
		"pg_blocking_pids".into_iden(),
		vec![Expr::col("pid").into()],
	);
	SimpleExpr::FunctionCall(
		"array_position".into_iden(),
		vec![blockers, Expr::value(holder).into()],
	)
	.is_not_null()
}

fn in_this_database() -> SimpleExpr {
	Expr::col("datname").eq(SimpleExpr::FunctionCall(
		"current_database".into_iden(),
		vec![],
	))
}

async fn row_wait(observer: &Pool, waiter: i32, holder: i32, table: &str) {
	let sql = Query::select()
		.column("pid")
		.from("pg_stat_activity")
		.and_where(in_this_database())
		.and_where(Expr::col("pid").eq(waiter))
		.and_where(Expr::col("wait_event_type").eq("Lock"))
		.and_where(Expr::col("query").like(format!("%{table}%FOR%UPDATE%")))
		.and_where(blocked_by(holder))
		.to_string(PostgresQueryBuilder);
	wait_for_pid(observer, sql).await;
	eprintln!("row wait: {table} backend={waiter} blocker={holder}");
}

struct Queue {
	root_task: Uuid,
	rig: Rig,
	federation: Federation,
	observer: Pool,
	/// Who the reader's Run acts for: a real credential and grant, which
	/// placement checks again in its own transaction and when the Tool's comes
	/// back (ADR 0255 §4).
	identity: SubjectIdentity,
	subjects: Vec<String>,
	subnode: SubnodeId,
	creator: Uuid,
	reader: RunMetadata,
	sibling: Uuid,
}

type PodUse = Result<Option<aidash_application::ports::capabilities::pod_operations::PodContext>>;

impl Queue {
	async fn new(db: &DatabaseFixture, stub: StubState) -> Self {
		// Use the server connection settings, including the normal statement
		// timeout, on both Work and the derived Control pool.
		let connection = crate::database::runtime::connect(&db.url, 8).await.unwrap();
		let rig = Rig::with_connection(db, stub, connection).await;
		let federation = db.federation(rig.store.clone()).bind_in_process();
		let root = running(&rig.store, &rig.scope, rig.thread_id, None).await;
		let creator = rig
			.insert_run(root.id, aidash_domain::tool::conductor::ID, "WAITING", None)
			.await;
		let creator = crate::database::test_root(async |outside| {
			rig.store.run(outside, &rig.scope, creator).await
		})
		.await
		.unwrap()
		.metadata();
		// Inserting a synthetic Conductor Run skips the Card transition that
		// lets a nested Thread inherit its parent through inherit_card_thread.
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
		let changed = crate::database::lock_order::execute_update_for_mode(
			&mut *tx,
			crate::database::lock_order::LockResource::Threads,
			vec![crate::database::lock_order::LockKey::Uuid(rig.thread_id)],
			crate::database::lock_order::LockMode::NoKeyUpdate,
			true,
			|update| {
				update
					.value("conducted", true)
					.and_where(Expr::col("id").eq(Expr::value(rig.thread_id)));
			},
		)
		.await
		.unwrap();
		assert_eq!(changed, 1);
		tx.commit().await.unwrap();

		let mut access = Access::begin_subject(&rig.store, "acme", "alice", false)
			.await
			.unwrap();
		let allowance = Allowance {
			tools: ["shell".into()].into(),
			..Default::default()
		};
		let subnode = Creation {
			access: &mut access,
			federation: &federation,
			node_address: creator.home_node.clone(),
			card_thread_id: Some(rig.thread_id),
			creator_authority: allowance.clone(),
			members: Default::default(),
			requested: None,
		}
		.insert(
			&creator,
			"queue",
			&Create {
				leader: None,
				members: vec![EntityRef {
					id: "reader".into(),
					version: "1".into(),
				}],
				allowance,
				title: Some("Pages".into()),
			},
		)
		.await
		.unwrap();
		access.finish(Ok(())).await.unwrap();

		let thread = subnode.thread_id;
		let task = running(&rig.store, &rig.scope, thread, None).await;
		let run = rig
			.insert_run_in(thread, task.id, "reader", "TOOL_CALL", Some(Uuid::new_v4()))
			.await;
		let reader = crate::database::test_root(async |outside| {
			rig.store.run(outside, &rig.scope, run).await
		})
		.await
		.unwrap()
		.metadata();
		let sibling = running(&rig.store, &rig.scope, thread, None).await.id;
		let (identity, subjects) = super::super::machines::grant(&rig.store, &reader).await;
		Self {
			identity,
			subjects,
			rig,
			federation,
			observer: db.pool().await,
			subnode: subnode.id,
			creator: creator.id,
			root_task: root.id,
			reader,
			sibling,
		}
	}

	/// The authority of another session, begun as in [`Queue::other_session`].
	async fn access(&self) -> Access {
		let store = self.rig.store.clone();
		tokio::spawn(async move {
			Access::begin_subject(&store, "acme", "alice", false)
				.await
				.unwrap()
		})
		.await
		.unwrap()
	}

	/// A transaction of another session. Placement refuses to run while its
	/// own task holds one open, so a competitor begins on a task of its own.
	async fn other_session(&self) -> Transaction {
		let (pool, scope) = (self.observer.clone(), self.rig.scope.clone());
		tokio::spawn(async move { pool.begin(&scope).await.unwrap() })
			.await
			.unwrap()
	}

	/// The authority the reader's Run acts under: its grant's credential and
	/// subjects, which a placement compares with the stored grant.
	async fn caller(&self) -> Access {
		let mut access = Access::begin(&self.rig.store, &self.identity)
			.await
			.unwrap();
		access.subjects.clone_from(&self.subjects);
		access
	}

	async fn tool(&self) -> Access {
		let mut access = self.caller().await;
		require_writable(access.tx.native_mut(), self.reader.thread_id)
			.await
			.unwrap();
		access
	}

	/// The Tool's use of its Task Pod, with the phases of its owners: phase 1
	/// in `tool`, which ends there, then the placement and `meanwhile` with
	/// nothing open, then phase 3 in a transaction of its own (ADR 0255 §4).
	/// As in a worker step, `tool` begins under the root of `outside`.
	async fn use_pod_from(
		&self,
		outside: &mut OutsideTx,
		mut tool: Access,
		meanwhile: impl AsyncFnOnce(),
	) -> PodUse {
		use crate::database::provider_io::open;
		use std::ops::ControlFlow;

		let store = &self.rig.store;
		let mut meanwhile = Some(meanwhile);
		let mut rounds = pods::Rounds::default();
		loop {
			let result = pods::tool_context(store, &mut tool, &self.reader, rounds.placed())
				.await
				.map_err(Error::from);
			let result = tool.finish(result).await;
			assert_eq!(open(), 0, "the Pod is placed under the Tool's transaction");
			if let ControlFlow::Break(result) = rounds.settle(outside, store, result).await {
				return result;
			}
			if let Some(meanwhile) = meanwhile.take() {
				meanwhile().await;
			}
			tool = self.tool().await;
		}
	}

	/// [`Queue::use_pod_from`] under a root of its own.
	async fn use_pod(&self, meanwhile: impl AsyncFnOnce()) -> PodUse {
		crate::database::test_root(async move |outside| {
			let tool = self.tool().await;
			self.use_pod_from(outside, tool, meanwhile).await
		})
		.await
	}

	/// [`Queue::use_pod`] with the backend that ran the Tool's first phase.
	async fn use_pod_observed(&self) -> (i32, PodUse) {
		crate::database::test_root(async |outside| {
			let mut tool = self.tool().await;
			let backend = pid(&mut tool).await;
			(backend, self.use_pod_from(outside, tool, async || {}).await)
		})
		.await
	}

	// Fold obtains task-pods:<tenant>:<space> even when this Item has no Pod.
	async fn complete(&self) -> Access {
		let mut access = self.access().await;
		let key = "finish-sibling";
		self.rig
			.store
			.complete_in(
				access.tx.native_mut(),
				self.sibling,
				"alice",
				key,
				&Completion::new(self.sibling, key, "done".into(), None),
				crate::store::Publication::by(self.creator, false),
				None,
				&[],
			)
			.await
			.unwrap();
		access
	}

	async fn dispatch_lock(&self, access: &mut Access) -> Result<()> {
		let locked = Management {
			access,
			federation: &self.federation,
			creator_authority: Allowance::default(),
			candidate_authority: Some(Allowance::default()),
			message_limit: 0,
		}
		.lock(self.subnode)
		.await?;
		assert_eq!(
			locked.expect("live queue Subnode").thread_id,
			self.reader.thread_id
		);
		Ok(())
	}

	async fn capacity_wait(&self) -> Option<String> {
		native::query_scalar(
			&Query::select()
				.column("kind")
				.from("execution_task_capacity_waits")
				.and_where(Expr::col("task_id").eq(Expr::value(self.reader.task_id)))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(self.observer.in_scope(&self.rig.scope))
		.await
		.unwrap()
	}

	async fn sibling_status(&self) -> TaskStatus {
		crate::database::test_root(async |outside| {
			self.rig
				.store
				.task(outside, &self.rig.scope, self.sibling)
				.await
		})
		.await
		.unwrap()
		.status
	}
}

#[rstest::rstest]
#[tokio::test]
async fn file_settlement_reads_the_same_fence_while_dispatch_waits_for_the_tool(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let queue = Queue::new(&db, StubState::default()).await;
	let placed = queue.rig.place_task(queue.reader.task_id).await.unwrap();
	queue.rig.runner.lock().unwrap().calls.clear();
	timeout(WATCHDOG, async {
		let mut tool = queue.tool().await;
		let mut dispatch = queue.complete().await;
		let parent = pid(&mut tool).await;
		let writer = pid(&mut dispatch).await;
		{
			let mut lock = std::pin::pin!(queue.dispatch_lock(&mut dispatch));
			tokio::select! {
				result = &mut lock => panic!("dispatch bypassed the Subnode guard: {result:?}"),
				() = row_wait(&queue.observer, writer, parent, "subnodes") => {}
			}
			assert_eq!(queue.sibling_status().await, TaskStatus::Running);
			// Settlement (allocate=false) must not request placement or
			// depend on the Space writer that is waiting for our shared row.
			let pod = pods::settle_file_context(
				&queue.rig.store,
				&mut tool,
				&queue.reader,
				pods::space_refused,
			)
			.await
			.unwrap()
			.unwrap();
			assert_eq!(pod.runtime.execution_fence(), Some(placed.fence));
			tool.finish(Ok(())).await.unwrap();
			lock.await.unwrap();
		}
		dispatch.finish(Ok(())).await.unwrap();
		assert_eq!(queue.sibling_status().await, TaskStatus::Completed);
		assert_eq!(queue.capacity_wait().await, None);
		assert!(queue.rig.runner.lock().unwrap().calls.is_empty());
	})
	.await
	.expect("settlement or dispatch did not release its dependency");
}

#[rstest::rstest]
#[tokio::test]
async fn confirmed_cluster_shortage_records_a_wait_without_allocating(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let queue = Queue::new(
		&db,
		StubState {
			largest_free_bytes: Some(0),
			..Default::default()
		},
	)
	.await;
	timeout(WATCHDOG, async {
		// This is a detached poll. Tool placement can only use its result.
		assert_eq!(refresh_capacity(&queue.rig.store).await, Some(0));
		let result = queue.use_pod(async || {}).await;
		assert!(
			matches!(result, Err(Error::TaskPodCapacityPending(_))),
			"expected capacity refusal, got {:?}",
			result.err()
		);
		assert_eq!(queue.capacity_wait().await.as_deref(), Some("cluster"));
		assert_eq!(
			queue.rig.runner.lock().unwrap().calls,
			["/v2/storage-capacity"]
		);
		let mut check = queue.observer.begin(&queue.rig.scope).await.unwrap();
		assert!(matches!(
			task_pods::existing(&mut *check, queue.rig.space, queue.reader.task_id).await,
			Err(Error::NotFound(_))
		));
		check.rollback().await.unwrap();
	})
	.await
	.expect("capacity check did not finish");
}

// PostgreSQL splits the single bigint advisory key across two unsigned OIDs.
// Match the entire key: the dispatcher can own many other advisories, including
// the event sequence, on the same backend.
fn advisory(key: SimpleExpr, granted: bool) -> reinhardt::query::SelectStatement {
	Query::select()
		.column("pid")
		.from("pg_locks")
		.and_where(Expr::col("locktype").eq("advisory"))
		.and_where(Expr::col("granted").eq(granted))
		.and_where(Expr::col("objsubid").eq(1))
		.and_where(
			Expr::col("classid")
				.cast_as("int8")
				.left_shift(32)
				.bit_or(Expr::col("objid").cast_as("int8"))
				.eq(key),
		)
		.and_where(
			Expr::col("pid").in_subquery(
				Query::select()
					.column("pid")
					.from("pg_stat_activity")
					.and_where(in_this_database())
					.to_owned(),
			),
		)
		.to_owned()
}

async fn holds_event_lock(observer: &Pool, writer: i32) -> bool {
	let sql = advisory(Expr::value(71_003_201_i64).into(), true)
		.and_where(Expr::col("pid").eq(writer))
		.to_string(PostgresQueryBuilder);
	native::query_scalar::<i32>(&sql)
		.scalar_optional(observer.in_scope(&TEST_FIXTURE))
		.await
		.unwrap()
		.is_some()
}

async fn assert_released(observer: &Pool, pids: &[i32]) {
	let sql = Query::select()
		.column("pid")
		.from("pg_stat_activity")
		.and_where(in_this_database())
		.and_where(Expr::col("pid").is_in(pids.iter().copied()))
		.and_where(Expr::col("xact_start").is_not_null())
		.and_where(Expr::col("pid").ne(SimpleExpr::FunctionCall(
			"pg_backend_pid".into_iden(),
			vec![],
		)))
		.to_string(PostgresQueryBuilder);
	// Returning a cancelled statement to the pool can finish its rollback
	// asynchronously. Do not leave a waiter alive even on the red path.
	while native::query_scalar::<i32>(&sql)
		.scalar_optional(observer.in_scope(&TEST_FIXTURE))
		.await
		.unwrap()
		.is_some()
	{
		tokio::time::sleep(Duration::from_millis(10)).await;
	}
}

/// Place the reader's Task Pod through the tool path, running `meanwhile`
/// after placement and before the tool's transaction comes back.
async fn place_meanwhile(queue: &Queue, meanwhile: impl AsyncFnOnce(&Queue)) -> PodUse {
	queue.use_pod(async || meanwhile(queue).await).await
}

/// An administrator lowers the Space's budget after the call was admitted and
/// before its Pod is placed: placement judges the budget as it is then.
#[rstest::rstest]
#[tokio::test]
async fn placement_judges_the_budget_the_space_has_when_it_places(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let queue = Queue::new(&db, StubState::default()).await;
	timeout(WATCHDOG, async {
		let store = &queue.rig.store;
		let mut tool = queue.tool().await;
		let admitted = pods::admit_tool(store, &mut tool, &queue.reader)
			.await
			.unwrap()
			.expect("this Deployment runs Pods");
		tool.finish(Ok(())).await.unwrap();
		sqlx::query(
			"UPDATE scratch_space_settings SET settings = jsonb_set(settings, '{capacity_bytes}', $1) WHERE space_id = $2",
		)
		.bind(serde_json::json!(1_u64 << 30))
		.bind(queue.rig.space)
		.execute(store.pool.fixture_driver())
		.await
		.unwrap();

		let refused = crate::database::test_root(async |outside| admitted.place(outside, store).await).await.map(drop);

		assert!(
			matches!(&refused, Err(Error::Invalid(reason)) if reason.contains("cannot fit one Task Pod")),
			"{refused:?}"
		);
		assert_eq!(queue.fence(queue.reader.task_id).await, None);
	})
	.await
	.expect("placement did not finish");
}

/// Placement releases the tool's transaction; the Run revoked while the Pod
/// was placed is caught when the transaction comes back.
#[rstest::rstest]
#[tokio::test]
async fn a_run_revoked_while_its_pod_is_placed_is_refused_on_return(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let queue = Queue::new(&db, StubState::default()).await;
	timeout(WATCHDOG, async {
		let result = place_meanwhile(&queue, async |queue: &Queue| {
			sqlx::query(
				"INSERT INTO egress_run_revocations (run_id, tenant, revoked_at, reason) VALUES ($1, 'acme', now(), 'fixture')",
			)
			.bind(queue.reader.id)
			.execute(queue.rig.store.pool.fixture_driver())
			.await
			.unwrap();
		})
		.await;
		assert!(
			matches!(&result, Err(error) if error.is_forbidden()),
			"a revoked Run is refused: {:?}",
			result.err()
		);
		// The placement committed on its own; the refusal leaves it for the
		// Task's next call rather than undoing it.
		let mut check = queue.observer.begin(&queue.rig.scope).await.unwrap();
		task_pods::existing(&mut *check, queue.rig.space, queue.reader.task_id)
			.await
			.expect("the placement stands");
		check.rollback().await.unwrap();
	})
	.await
	.expect("placement did not finish");
}

/// A Scratch Space wiped while the Pod was placed is caught when the tool's
/// transaction comes back; without a change the same call returns the Pod.
#[rstest::rstest]
#[tokio::test]
async fn a_space_wiped_while_its_pod_is_placed_is_refused_on_return(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let queue = Queue::new(&db, StubState::default()).await;
	timeout(WATCHDOG, async {
		let changed = place_meanwhile(&queue, async |queue: &Queue| {
			sqlx::query(
				"UPDATE scratch_spaces SET wipe_generation = wipe_generation + 1 WHERE id = $1",
			)
			.bind(queue.rig.space)
			.execute(queue.rig.store.pool.fixture_driver())
			.await
			.unwrap();
		})
		.await;
		match changed {
			Err(Error::ToolRefused(refusal)) => assert!(
				matches!(
					refusal.pod_fault(),
					Some(PodFault::SpaceChangedBeforePlacement)
				) || matches!(
					refusal.pod_fault(),
					Some(PodFault::PlacementContextChanged { what }) if what.contains("wipe generation")
				),
				"{refusal:?}"
			),
			other => panic!("a wiped Space is refused, got {:?}", other.err()),
		}
		// A Space whose wipe is still pending places nothing; finish it.
		sqlx::query(
			"UPDATE scratch_spaces SET wipe_completed_generation = wipe_generation WHERE id = $1",
		)
		.bind(queue.rig.space)
		.execute(queue.rig.store.pool.fixture_driver())
		.await
		.unwrap();
		let unchanged = place_meanwhile(&queue, async |_: &Queue| {}).await;
		let pod = unchanged.unwrap().expect("this Deployment runs Pods");
		let mut check = queue.observer.begin(&queue.rig.scope).await.unwrap();
		let binding = task_pods::existing(&mut *check, queue.rig.space, queue.reader.task_id)
			.await
			.unwrap();
		check.rollback().await.unwrap();
		assert_eq!(pod.runtime.execution_fence(), Some(binding.fence));
	})
	.await
	.expect("placement did not finish");
}

mod events;
mod placement;
