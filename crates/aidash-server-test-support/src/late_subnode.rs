//! A Run's call that passed the tool's entrance just before its Subnode ended,
//! on a fixture that has no Subnode: the Run's own Thread is made a Subnode,
//! the call is recorded as the model's choice, and the end is committed while
//! the call waits at the Subnode check of the write (#759).
//!
//! The entrance reads the Subnode without a lock, so a call that starts while
//! the end is uncommitted passes it. The write then waits for the end if, and
//! only if, it takes the shared Subnode lock first.
use aidash_server::database::fixture::PoolFixture as _;
use aidash_server::{domain::Run, federation::Federation, harness::Harness};
use reinhardt::query::ExprTrait as _;
use serde_json::{Value, json};
use uuid::Uuid;

/// Make `run`'s own Thread an active Subnode whose only member is the Run's
/// Agent, with `allowance` as the tools its members may use. The Run is also the
/// creator, which the schema allows and nothing here reads. Like
/// `create_subnode`, it records the Node's address, not its bare name.
#[allow(dead_code)]
pub async fn seed_subnode(f: &Federation, run: Uuid, allowance: &[String]) -> Uuid {
	let subnode = Uuid::new_v4();
	let mut tx = f
		.store
		.pool
		.begin(&aidash_application::tenancy::TEST_FIXTURE)
		.await
		.unwrap();
	let source = reinhardt::query::Query::select()
		.expr(reinhardt::query::Expr::value(subnode))
		.column("tenant")
		.expr(reinhardt::query::Expr::cust(format!(
			"'{}' || '/' || node",
			f.config.deployment
		)))
		.column("id")
		.column("task_id")
		.column("agent_id")
		.column("agent_version")
		.column("agent_id")
		.column("agent_version")
		.expr(reinhardt::query::Expr::value(
			json!({"tools":allowance,"secrets":[]}),
		))
		.column("thread_id")
		.expr(reinhardt::query::Expr::value("Late writes"))
		.expr(reinhardt::query::Expr::value("active"))
		.expr(reinhardt::query::Expr::current_timestamp())
		.expr(reinhardt::query::Expr::value("late"))
		.expr(reinhardt::query::Expr::value("late"))
		.from("task_executions")
		.and_where(reinhardt::query::Expr::col("id").eq(reinhardt::query::Expr::value(run)))
		.to_owned();
	aidash_server::database::lock_order::execute_fresh_row(
		&mut *tx,
		aidash_server::database::lock_order::LockResource::Subnodes,
		aidash_server::database::lock_order::LockKey::Uuid(subnode),
		None,
		|insert| {
			insert
				.columns([
					"id",
					"tenant",
					"node",
					"creator_run_id",
					"creator_task_id",
					"creator_agent_id",
					"creator_agent_version",
					"leader_agent_id",
					"leader_agent_version",
					"allowance",
					"thread_id",
					"title",
					"state",
					"created_at",
					"creation_key",
					"creation_fingerprint",
				])
				.from_subquery(source);
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	sqlx::query(
		"INSERT INTO subnode_members (subnode_id, agent_id, tenant, agent_version, \
		  added_by_run_id, added_at) \
		 SELECT $1, agent_id, tenant, agent_version, id, now() FROM task_executions WHERE id = $2",
	)
	.bind(subnode)
	.bind(run)
	.execute(f.store.pool.fixture_driver())
	.await
	.unwrap();
	subnode
}

/// Record one model tool call on `run` for the worker to run next, as the
/// shared `state.rs` fixtures compose it. Only this file is included by the
/// targets that use it, so it does not borrow their `common` module.
#[allow(dead_code)]
pub async fn stage(f: &Federation, run: Uuid, name: &str, arguments: Value, call_id: &str) {
	let mut data = json!(aidash_server::domain::ToolCallState {
		response_epoch: 1,
		request_window: 120000,
		..Default::default()
	});
	let mut response = json!(aidash_server::provider::ModelResponse::default());
	response["tool_calls"] = json!([{"id":call_id,"name":name,"arguments":arguments}]);
	data["response"] = response;
	let state: aidash_server::domain::ToolCallState =
		serde_json::from_value(data).expect("a current ToolCall state");
	let pending = json!({
		"state_version": 1,
		"data": json!(aidash_server::domain::RunState::ToolCall(Box::new(state)))["data"],
		"recovery": {"retry": null},
	});
	let mut tx = f
		.store
		.pool
		.begin(&aidash_application::tenancy::TEST_FIXTURE)
		.await
		.unwrap();
	aidash_server::database::lock_order::execute_update_for_mode(
		&mut *tx,
		aidash_server::database::lock_order::LockResource::TaskExecutions,
		vec![aidash_server::database::lock_order::LockKey::Uuid(run)],
		aidash_server::database::lock_order::LockMode::NoKeyUpdate,
		true,
		|update| {
			update
				.value("phase", "TOOL_CALL")
				.value("pending", pending)
				.and_where(
					reinhardt::query::Expr::col("id").eq(reinhardt::query::Expr::value(run)),
				);
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
}

/// The end of a Subnode, written but not committed: its row is locked and
/// marked dissolved in a transaction of the test's own.
#[allow(dead_code)]
pub struct EndFirst {
	tx: aidash_server::database::native::Transaction,
	holder: i32,
	run: Uuid,
}

impl EndFirst {
	#[allow(dead_code)]
	pub async fn begin(f: &Federation, subnode: Uuid, run: Uuid) -> Self {
		let mut tx = f
			.store
			.pool
			.begin(&aidash_application::tenancy::TEST_FIXTURE)
			.await
			.unwrap();
		let holder: i32 = aidash_server::database::native::query_scalar("SELECT pg_backend_pid()")
			.scalar_one(&mut *tx)
			.await
			.unwrap();
		aidash_server::database::lock_order::query_one(
			&mut *tx,
			aidash_server::database::lock_order::LockResource::Subnodes,
			vec![aidash_server::database::lock_order::LockKey::Uuid(subnode)],
			aidash_server::database::lock_order::LockMode::Update,
			None,
			reinhardt::query::Query::select()
				.column("id")
				.from("subnodes")
				.and_where(
					reinhardt::query::Expr::col("id").eq(reinhardt::query::Expr::value(subnode)),
				)
				.to_owned(),
		)
		.await
		.unwrap();
		aidash_server::database::lock_order::execute_update_for_mode(
			&mut *tx,
			aidash_server::database::lock_order::LockResource::Subnodes,
			vec![aidash_server::database::lock_order::LockKey::Uuid(subnode)],
			aidash_server::database::lock_order::LockMode::NoKeyUpdate,
			true,
			|update| {
				update
					.value("state", "dissolved")
					.value_expr(
						reinhardt::query::Alias::new("ended_at"),
						reinhardt::query::Expr::current_timestamp(),
					)
					.value("ended_reason", "dissolved")
					.and_where(
						reinhardt::query::Expr::col("id")
							.eq(reinhardt::query::Expr::value(subnode)),
					);
			},
		)
		.await
		.unwrap();
		Self { tx, holder, run }
	}

	/// Wait, for at most 30 seconds, until a session waits on this transaction,
	/// and return what it is running. `None` when the call finished without
	/// waiting, which is what a write that is not fenced does: the test then
	/// goes on to show what that write left behind.
	#[allow(dead_code)]
	pub async fn until_a_call_waits(
		&self,
		f: &Federation,
		worker: &tokio::task::JoinHandle<bool>,
	) -> Option<Vec<String>> {
		let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
		loop {
			let waiting: Vec<String> = sqlx::query_scalar(
				"SELECT query FROM pg_stat_activity WHERE $1 = ANY(pg_blocking_pids(pid))",
			)
			.bind(self.holder)
			.fetch_all(f.store.pool.fixture_driver())
			.await
			.unwrap();
			if !waiting.is_empty() {
				return Some(waiting);
			}
			if worker.is_finished() {
				return None;
			}
			assert!(
				tokio::time::Instant::now() < deadline,
				"the call neither waited for the end nor finished"
			);
			tokio::time::sleep(std::time::Duration::from_millis(50)).await;
		}
	}

	/// Cancel the Run and commit the end. The Run ranks before its Subnode,
	/// which this transaction holds, so its own transaction locks it (ADR 0256).
	#[allow(dead_code)]
	pub async fn commit(self, f: &Federation) {
		let mut cancelling = f
			.store
			.pool
			.begin(&aidash_application::tenancy::TEST_FIXTURE)
			.await
			.unwrap();
		aidash_server::database::lock_order::execute_update_for_mode(
			&mut *cancelling,
			aidash_server::database::lock_order::LockResource::TaskExecutions,
			vec![aidash_server::database::lock_order::LockKey::Uuid(self.run)],
			aidash_server::database::lock_order::LockMode::NoKeyUpdate,
			true,
			|update| {
				update
					.value("control", "CANCELLED")
					.value_expr(
						reinhardt::query::Alias::new("control_source"),
						reinhardt::query::Expr::cust("CASE WHEN control IS DISTINCT FROM 'CANCELLED' THEN 'system' ELSE control_source END"),
					)
					.value_expr(
						reinhardt::query::Alias::new("control_revision"),
						reinhardt::query::Expr::cust("CASE WHEN control IS DISTINCT FROM 'CANCELLED' THEN control_revision + 1 ELSE control_revision END"),
					)
					.and_where(
						reinhardt::query::Expr::col("id")
							.eq(reinhardt::query::Expr::value(self.run)),
					);
			},
		)
		.await
		.unwrap();
		cancelling.commit().await.unwrap();
		self.tx.commit().await.unwrap();
	}
}

/// The call waited at the shared lock the write takes on the Subnode, not at
/// some other lock.
#[allow(dead_code)]
pub fn assert_waited_at_the_subnode_check(waiting: Option<Vec<String>>) {
	let waiting = waiting.expect("the call finished without waiting: its write is not fenced");
	assert!(
		waiting
			.iter()
			.all(|query| query.contains("subnodes") && query.contains(concat!("FOR ", "SHARE"))),
		"the call must wait at the Subnode check: {waiting:?}"
	);
}

#[allow(dead_code)]
pub fn start_worker(f: &Federation) -> tokio::task::JoinHandle<bool> {
	let harness = Harness {
		federation: f.clone(),
	};
	tokio::spawn(async move { harness.worker_once().await.unwrap() })
}

/// Step the worker until the Run ends, and return how it ended.
#[allow(dead_code)]
pub async fn run_to_its_end(f: &Federation, run: Uuid) -> Run {
	let harness = Harness {
		federation: f.clone(),
	};
	for _ in 0..8 {
		let current = aidash_server::database::test_root(async |outside| {
			f.store
				.run(outside, &aidash_application::tenancy::TEST_FIXTURE, run)
				.await
		})
		.await
		.unwrap();
		if matches!(
			current.state.phase(),
			aidash_domain::RunPhase::Completed
				| aidash_domain::RunPhase::Failed
				| aidash_domain::RunPhase::Cancelled
		) {
			return current;
		}
		harness.worker_once().await.unwrap();
	}
	aidash_server::database::test_root(async |outside| {
		f.store
			.run(outside, &aidash_application::tenancy::TEST_FIXTURE, run)
			.await
	})
	.await
	.unwrap()
}

/// The Run ended as cancelled, not failed or paused.
#[allow(dead_code)]
pub fn assert_cancelled(run: &Run) {
	assert_eq!(
		run.state.phase(),
		aidash_domain::RunPhase::Cancelled,
		"the Run must end as cancelled, not failed or paused: control {:?}, error {:?}",
		run.control,
		run.causes
	);
	assert_eq!(run.control, aidash_domain::RunControl::Cancelled);
}
