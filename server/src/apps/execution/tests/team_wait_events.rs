//! Regression tests for #2008: `SchedulingScope::next_wait_event` and
//! `ExecutionStore::wait_events` must agree on which `run_activations` rows
//! are visible during `WaitingState::TaskWait` with `team_wait = true` (and on
//! deliverable `duty_event:*` rows in both `team_wait` and non-`team_wait` waits).
use super::Store;
use super::targeted_leases::run_fixtures::run;
use crate::apps::execution::activation::repositories::scheduling;
use crate::apps::execution::models::{Run as Record, states::RunPhase};
use crate::apps::execution::tests::native_database::{DatabaseFixture, database};
use crate::database::fixture::PoolFixture as _;
use aidash_application::ports::activation::SchedulingScope;
use aidash_application::ports::execution::{ExecutionStore, ThreadEvent, WaitEvents};
use aidash_application::tenancy::{DeploymentScopeReason, TEST_FIXTURE, TenancyScope};
use aidash_domain::run_state::PersistedCapability;
use aidash_domain::{
	RecoveryState, ResumeState, Run, RunState, ThinkingState, WaitContinuation, WaitFilter,
	WaitingState,
};
use chrono::{Duration, Utc};
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::db::orm::{Model, execution::convert_values};
use reinhardt::query::{
	Alias, Expr, ExprTrait, Func, IntoValue, PostgresQueryBuilder, Query, QueryStatementBuilder,
	SimpleExpr,
};
use rstest::rstest;
use serde_json::json;
use uuid::Uuid;

const DEPLOYMENT: &str = "aidash://team-wait-events-test";

struct Harness {
	store: Store,
	record: Record,
	decoded: Run,
	cursor: i64,
	_database: DatabaseFixture,
}

impl Harness {
	async fn new(
		database: DatabaseFixture,
		run: Record,
		team_wait: bool,
		team_tasks: Vec<Uuid>,
		handoff_task: Option<Uuid>,
	) -> Self {
		database.tenant("acme").await;
		let store = Store::from_pool(
			database.connection.clone().into_postgres().unwrap(),
			aidash_domain::nodes::DeploymentId::parse(DEPLOYMENT).unwrap(),
		)
		.await
		.unwrap();
		let recovery = RecoveryState {
			team_wait,
			team_tasks,
			handoff_task,
			..Default::default()
		};
		let state = RunState::Waiting(Box::new(WaitingState::TaskWait {
			wake_at: Utc::now() + Duration::hours(1),
			cursor: 0,
			resume: ResumeState::Thinking(ThinkingState::default()),
		}));
		let record = Record {
			agent_id: aidash_domain::tool::conductor::ID.into(),
			home_node: DEPLOYMENT.into(),
			phase: RunPhase::Waiting,
			pending: aidash_domain::run_state::encode(&state, &recovery)
				.unwrap()
				.into(),
			..run
		};
		let mut db = database.lease.handle();
		Record::objects()
			.create_with_conn(&mut db, &record)
			.await
			.unwrap();
		let cursor = Self::latest_generation(&store, record.id).await;
		let mut decoded = crate::database::test_root(async |outside| {
			store.run(outside, &TEST_FIXTURE, record.id).await
		})
		.await
		.unwrap();
		decoded.state = RunState::Waiting(Box::new(WaitingState::TaskWait {
			wake_at: Utc::now() + Duration::hours(1),
			cursor,
			resume: ResumeState::Thinking(ThinkingState::default()),
		}));
		decoded.recovery = recovery;
		Self {
			store,
			record,
			decoded,
			cursor,
			_database: database,
		}
	}

	async fn latest_generation(store: &Store, run_id: Uuid) -> i64 {
		let mut tx = store.pool.begin(&TEST_FIXTURE).await.unwrap();
		let (sql, values) = Query::select()
			.expr_as(
				Func::coalesce(vec![
					Func::max(Expr::col("generation").into()),
					Expr::value(0_i64).into(),
				]),
				Alias::new("generation"),
			)
			.from(Alias::new("run_activations"))
			.and_where(Expr::col("run_id").eq(Expr::value(run_id)))
			.build(PostgresQueryBuilder);
		let generation: i64 = tx
			.fetch_one(&sql, convert_values(values))
			.await
			.unwrap()
			.get("generation")
			.unwrap();
		tx.commit().await.unwrap();
		generation
	}

	async fn push_activation(&self, reason: &str) -> i64 {
		let mut tx = self.store.pool.begin(&TEST_FIXTURE).await.unwrap();
		let (sql, values) = Query::insert()
			.into_table(Alias::new("run_activations"))
			.columns([
				Alias::new("run_id"),
				Alias::new("run_revision"),
				Alias::new("reason"),
				Alias::new("tenant"),
			])
			.values_panic([
				IntoValue::into_value(self.record.id),
				IntoValue::into_value(self.record.revision),
				IntoValue::into_value(reason),
				IntoValue::into_value(self.record.tenant.as_str()),
			])
			.returning_col(Alias::new("generation"))
			.build(PostgresQueryBuilder);
		let generation: i64 = tx
			.fetch_one(&sql, convert_values(values))
			.await
			.unwrap()
			.get("generation")
			.unwrap();
		tx.commit().await.unwrap();
		generation
	}

	async fn wait_events(&self) -> WaitEvents {
		self.page(&self.decoded, self.cursor).await
	}

	async fn page(&self, run: &Run, after: i64) -> WaitEvents {
		crate::database::test_root(async |outside| {
			ExecutionStore::wait_events(
				&self.store.for_run(TEST_FIXTURE),
				outside,
				run,
				after,
				&WaitFilter::from_recovery(&run.recovery),
			)
			.await
		})
		.await
		.unwrap()
	}

	/// Every page the Run reads for one wake, each continuing the last.
	async fn pages(&self) -> Vec<Vec<ThreadEvent>> {
		let mut run = self.decoded.clone();
		let mut after = self.cursor;
		let mut pages = Vec::new();
		loop {
			let page = self.page(&run, after).await;
			pages.push(page.events);
			if !page.has_more {
				return pages;
			}
			assert!(page.next_cursor > after);
			after = page.next_cursor;
			run.recovery.wait_continuation = Some(WaitContinuation {
				filter: WaitFilter::from_recovery(&run.recovery),
				next_cursor: after,
				upper_bound_gen: page.upper_bound_gen,
			});
		}
	}

	async fn next_wait_event(&self) -> Option<chrono::DateTime<Utc>> {
		let tx = self
			.store
			.pool
			.begin(&TenancyScope::Deployment(
				DeploymentScopeReason::ActivationClaim,
			))
			.await
			.unwrap()
			.into_executor()
			.await
			.unwrap();
		let mut scope = scheduling::Scope {
			capabilities: PersistedCapability::supported(),
			holds_recoveries: false,
			candidate_savepoint: false,
			tx,
		};
		let result = scope
			.next_wait_event(
				self.record.id,
				self.cursor,
				&WaitFilter::from_recovery(&self.decoded.recovery),
			)
			.await
			.unwrap();
		scope.tx.commit().await.unwrap();
		result
	}

	async fn seed_duty(&self, tenant: &str) -> (Uuid, Uuid) {
		self._database.tenant(tenant).await;
		let scope = if tenant == "acme" {
			TEST_FIXTURE
		} else {
			TenancyScope::Deployment(DeploymentScopeReason::ActivationClaim)
		};
		let mut tx = self.store.pool.begin(&scope).await.unwrap();
		let node = aidash_domain::nodes::NodeName::derived(tenant).to_string();
		let scratch_id = Uuid::new_v4();
		let thread_id = Uuid::new_v4();
		let duty_id = Uuid::new_v4();
		let now = Utc::now();
		let (sql, values) = Query::insert()
			.into_table(Alias::new("scratch_spaces"))
			.columns(
				[
					"id",
					"tenant",
					"node",
					"name",
					"creator",
					"state",
					"created_at",
					"last_used_at",
				]
				.map(Alias::new),
			)
			.values_panic([
				IntoValue::into_value(scratch_id),
				IntoValue::into_value(tenant),
				IntoValue::into_value(node.as_str()),
				IntoValue::into_value("Fixture"),
				IntoValue::into_value("alice"),
				IntoValue::into_value("active"),
				IntoValue::into_value(now),
				IntoValue::into_value(now),
			])
			.build(PostgresQueryBuilder);
		tx.execute(&sql, convert_values(values)).await.unwrap();
		crate::database::lock_order::execute_fresh_row(
			tx.as_mut(),
			crate::database::lock_order::LockResource::Threads,
			crate::database::lock_order::LockKey::Uuid(thread_id),
			None,
			|insert| {
				insert
					.columns(
						[
							"id",
							"tenant",
							"node",
							"scratch_space_id",
							"title",
							"created_by",
							"created_at",
							"revision",
						]
						.map(reinhardt::query::Alias::new),
					)
					.values_panic([
						reinhardt::query::Expr::value(thread_id),
						reinhardt::query::Expr::value(tenant),
						reinhardt::query::Expr::value(node.as_str()),
						reinhardt::query::Expr::value(scratch_id),
						reinhardt::query::Expr::value("Duty thread"),
						reinhardt::query::Expr::value("alice"),
						reinhardt::query::Expr::value(now),
						reinhardt::query::Expr::value(0_i64),
					]);
			},
		)
		.await
		.unwrap();
		let (sql, values) = Query::insert()
			.into_table(Alias::new("duties"))
			.columns(
				[
					"id",
					"tenant",
					"thread_id",
					"origin_thread_id",
					"requester",
					"credential_id",
					"title",
					"mission",
					"procedure",
					"agent_id",
					"agent_version",
					"max_lateness_seconds",
					"pause_after_failures",
					"anchor",
					"consecutive_failures",
					"revision",
					"created_at",
					"updated_at",
				]
				.map(Alias::new),
			)
			.values_panic([
				IntoValue::into_value(duty_id),
				IntoValue::into_value(tenant),
				IntoValue::into_value(thread_id),
				IntoValue::into_value(Some(thread_id)),
				IntoValue::into_value("alice"),
				IntoValue::into_value(Uuid::now_v7()),
				IntoValue::into_value("Duty"),
				IntoValue::into_value("Watch"),
				IntoValue::into_value(""),
				IntoValue::into_value(Some("reporter")),
				IntoValue::into_value(Some("1.0.0")),
				IntoValue::into_value(3600_i64),
				IntoValue::into_value(3_i32),
				IntoValue::into_value(now),
				IntoValue::into_value(0_i32),
				IntoValue::into_value(0_i64),
				IntoValue::into_value(now),
				IntoValue::into_value(now),
			])
			.build(PostgresQueryBuilder);
		tx.execute(&sql, convert_values(values)).await.unwrap();
		tx.commit().await.unwrap();
		(thread_id, duty_id)
	}

	async fn insert_duty_event(
		&self,
		tenant: &str,
		thread_id: Uuid,
		duty_id: Uuid,
		run_id: Option<Uuid>,
	) -> Uuid {
		let scope = if tenant == "acme" {
			TEST_FIXTURE
		} else {
			TenancyScope::Deployment(DeploymentScopeReason::ActivationClaim)
		};
		let mut tx = self.store.pool.begin(&scope).await.unwrap();
		let event_id = Uuid::now_v7();
		let payload = json!({"ok": true}).to_string();
		let (sql, values) = Query::insert()
			.into_table(Alias::new("duty_events"))
			.columns(
				[
					"id",
					"tenant",
					"thread_id",
					"duty_id",
					"trigger_id",
					"received_at",
					"source",
					"event_id",
					"chain_depth",
					"attempts",
					"payload",
					"payload_bytes",
					"payload_visible",
					"outcome",
					"run_id",
				]
				.map(Alias::new),
			)
			.from_subquery(
				Query::select()
					.expr(Expr::value(event_id))
					.expr(Expr::value(tenant))
					.expr(Expr::value(thread_id))
					.expr(Expr::value(duty_id))
					.expr(Expr::value(duty_id))
					.expr(Expr::value(Utc::now()))
					.expr(Expr::value("webhook"))
					.expr(Expr::value(event_id))
					.expr(Expr::value(0_i32))
					.expr(Expr::value(0_i32))
					.expr(SimpleExpr::from(Expr::value(payload.clone())).cast_as("jsonb"))
					.expr(Expr::value(payload.len() as i64))
					.expr(Expr::value(true))
					.expr(Expr::value("delivered"))
					.expr(Expr::value(run_id))
					.to_owned(),
			)
			.build(PostgresQueryBuilder);
		tx.execute(&sql, convert_values(values)).await.unwrap();
		tx.commit().await.unwrap();
		event_id
	}

	async fn insert_plan_wait(&self, thread_id: Uuid, duty_id: Uuid, event_id: Uuid) {
		let mut tx = self.store.pool.begin(&TEST_FIXTURE).await.unwrap();
		let (sql, values) = Query::insert()
			.into_table(Alias::new("duty_plan_waits"))
			.columns(
				[
					"id",
					"tenant",
					"thread_id",
					"root_task_id",
					"run_id",
					"duty_id",
					"trigger_id",
					"requester",
					"matches",
					"condition",
					"event_id",
					"observation_only",
				]
				.map(Alias::new),
			)
			.from_subquery(
				Query::select()
					.expr(Expr::value(Uuid::now_v7()))
					.expr(Expr::value("acme"))
					.expr(Expr::value(thread_id))
					.expr(Expr::value(self.record.task_id))
					.expr(Expr::value(self.record.id))
					.expr(Expr::value(duty_id))
					.expr(Expr::value(duty_id))
					.expr(Expr::value("alice"))
					.expr(SimpleExpr::from(Expr::value("{}")).cast_as("jsonb"))
					.expr(Expr::value("always"))
					.expr(Expr::value(event_id))
					.expr(Expr::value(false))
					.to_owned(),
			)
			.build(PostgresQueryBuilder);
		tx.execute(&sql, convert_values(values)).await.unwrap();
		tx.commit().await.unwrap();
	}
}

#[rstest]
#[tokio::test]
async fn team_wait_events_keeps_member_terminal_events_past_window(
	#[future] database: DatabaseFixture,
	run: Record,
) {
	let member_a = Uuid::new_v4();
	let member_b = Uuid::new_v4();
	let h = Harness::new(database.await, run, true, vec![member_a, member_b], None).await;

	let gen_a = h
		.push_activation(&format!("thread_task:{member_a}:CANCELLED"))
		.await;
	let gen_b = h
		.push_activation(&format!("thread_task:{member_b}:CANCELLED"))
		.await;
	for _ in 0..58 {
		let sibling = Uuid::new_v4();
		h.push_activation(&format!("thread_task:{sibling}:CANCELLED"))
			.await;
	}
	// Non-terminal activations for watched members must remain invisible too.
	h.push_activation(&format!("thread_task:{member_a}:RUNNING"))
		.await;

	let wake = h.next_wait_event().await;
	let events = h.wait_events().await;

	assert!(wake.is_some(), "next_wait_event must wake the waiting Run");
	assert!(
		!events.has_more,
		"unrelated sibling events must not open another page"
	);
	assert_eq!(
		events
			.events
			.iter()
			.map(|event| (event.generation, event.task_id, event.status.as_str()))
			.collect::<Vec<_>>(),
		vec![
			(gen_a, member_a, "CANCELLED"),
			(gen_b, member_b, "CANCELLED"),
		]
	);
}

#[rstest]
#[tokio::test]
async fn a_team_wait_pages_only_the_filtered_reasons(
	#[future] database: DatabaseFixture,
	run: Record,
) {
	let mut members = Vec::new();
	for _ in 0..35 {
		members.push(Uuid::new_v4());
	}
	let h = Harness::new(database.await, run, true, members.clone(), None).await;

	let mut expected = Vec::new();
	for (idx, member) in members.iter().enumerate() {
		let generation = h
			.push_activation(&format!("thread_task:{member}:COMPLETED"))
			.await;
		expected.push((generation, *member));
		if idx < 10 {
			h.push_activation(&format!("thread_task:{}:CANCELLED", Uuid::new_v4()))
				.await;
		}
	}

	let pages = h.pages().await;

	assert_eq!(
		pages.iter().map(Vec::len).collect::<Vec<_>>(),
		[32, 3],
		"pages must count only matching team_wait events, not unrelated siblings"
	);
	assert_eq!(
		pages
			.iter()
			.flatten()
			.map(|event| (event.generation, event.task_id))
			.collect::<Vec<_>>(),
		expected
	);
}

#[rstest]
#[tokio::test]
async fn team_wait_with_empty_team_tasks_ignores_thread_task_events(
	#[future] database: DatabaseFixture,
	run: Record,
) {
	let h = Harness::new(database.await, run, true, vec![], None).await;
	let (thread_id, duty_id) = h.seed_duty("acme").await;
	let duty_event = h
		.insert_duty_event("acme", thread_id, duty_id, Some(h.record.id))
		.await;
	let duty_gen = h.push_activation(&format!("duty_event:{duty_event}")).await;
	for _ in 0..40 {
		h.push_activation(&format!("thread_task:{}:CANCELLED", Uuid::new_v4()))
			.await;
	}

	let wake = h.next_wait_event().await;
	let events = h.wait_events().await;

	assert!(wake.is_some());
	assert!(!events.has_more);
	assert_eq!(events.events.len(), 1);
	assert_eq!(events.events[0].generation, duty_gen);
	assert!(events.events[0].duty_event.is_some());
}

#[rstest]
#[tokio::test]
async fn team_wait_delivers_a_member_and_a_later_handoff_together(
	#[future] database: DatabaseFixture,
	run: Record,
) {
	let member = Uuid::new_v4();
	let handoff = Uuid::new_v4();
	let h = Harness::new(database.await, run, true, vec![member], Some(handoff)).await;

	let member_gen = h
		.push_activation(&format!("thread_task:{member}:FAILED"))
		.await;
	let handoff_gen = h
		.push_activation(&format!("thread_task:{handoff}:COMPLETED"))
		.await;
	for _ in 0..40 {
		h.push_activation(&format!("thread_task:{}:CANCELLED", Uuid::new_v4()))
			.await;
	}

	let wake = h.next_wait_event().await;
	let events = h.wait_events().await;

	assert!(wake.is_some());
	assert!(!events.has_more);
	assert_eq!(
		events
			.events
			.iter()
			.map(|event| (event.generation, event.task_id, event.status.as_str()))
			.collect::<Vec<_>>(),
		vec![
			(member_gen, member, "FAILED"),
			(handoff_gen, handoff, "COMPLETED")
		]
	);
}

#[rstest]
#[case::mixed(true)]
#[case::handoff_only(false)]
#[tokio::test]
async fn a_pending_handoff_wakes_only_for_its_terminal_event(
	#[future] database: DatabaseFixture,
	run: Record,
	#[case] team_wait: bool,
) {
	let child = Uuid::new_v4();
	let h = Harness::new(database.await, run, team_wait, vec![], Some(child)).await;
	h.push_activation(&format!("thread_task:{child}:RUNNING"))
		.await;
	h.push_activation(&format!("thread_task:{}:COMPLETED", Uuid::new_v4()))
		.await;
	assert!(h.next_wait_event().await.is_none());
	assert!(h.wait_events().await.events.is_empty());

	let generation = h
		.push_activation(&format!("thread_task:{child}:COMPLETED"))
		.await;
	assert!(h.next_wait_event().await.is_some());
	let events = h.wait_events().await;
	assert_eq!(events.events.len(), 1);
	assert_eq!(events.events[0].generation, generation);
	assert_eq!(events.events[0].task_id, child);
}

#[rstest]
#[tokio::test]
async fn a_full_team_page_keeps_the_pending_handoff_and_pages_the_displaced_member(
	#[future] database: DatabaseFixture,
	run: Record,
) {
	let child = Uuid::new_v4();
	let members: Vec<_> = (0..32).map(|_| Uuid::new_v4()).collect();
	let h = Harness::new(database.await, run, true, members.clone(), Some(child)).await;
	let first = h
		.push_activation(&format!("thread_task:{child}:COMPLETED"))
		.await;
	for member in &members {
		h.push_activation(&format!("thread_task:{member}:FAILED"))
			.await;
	}

	let pages = h.pages().await;
	assert_eq!(pages.iter().map(Vec::len).collect::<Vec<_>>(), [32, 1]);
	assert_eq!(pages[0][0].generation, first);
	assert_eq!(
		pages
			.iter()
			.flatten()
			.map(|event| event.task_id)
			.collect::<Vec<_>>(),
		std::iter::once(child).chain(members).collect::<Vec<_>>()
	);
}

#[rstest]
#[tokio::test]
async fn a_handoff_burst_does_not_crowd_out_an_older_watched_member(
	#[future] database: DatabaseFixture,
	run: Record,
) {
	let member = Uuid::new_v4();
	let handoff = Uuid::new_v4();
	let h = Harness::new(database.await, run, true, vec![member], Some(handoff)).await;
	let member_gen = h
		.push_activation(&format!("thread_task:{member}:FAILED"))
		.await;
	for _ in 0..34 {
		h.push_activation(&format!("thread_task:{handoff}:FAILED"))
			.await;
	}
	let handoff_gen = h
		.push_activation(&format!("thread_task:{handoff}:COMPLETED"))
		.await;

	let events = h.wait_events().await;
	assert!(!events.has_more);
	assert_eq!(
		events
			.events
			.iter()
			.map(|event| (event.generation, event.task_id, event.status.as_str()))
			.collect::<Vec<_>>(),
		vec![
			(member_gen, member, "FAILED"),
			(handoff_gen, handoff, "COMPLETED"),
		]
	);
}

#[rstest]
#[case::team_wait(true)]
#[case::thread_wait(false)]
#[tokio::test]
async fn undeliverable_duty_events_do_not_wake_or_error(
	#[future] database: DatabaseFixture,
	run: Record,
	#[case] team_wait: bool,
) {
	let h = Harness::new(database.await, run, team_wait, vec![], None).await;
	let (thread_id, duty_id) = h.seed_duty("acme").await;
	let (other_thread, other_duty) = h.seed_duty("other").await;
	let other_run_event = h
		.insert_duty_event("acme", thread_id, duty_id, Some(Uuid::new_v4()))
		.await;
	let other_tenant_event = h
		.insert_duty_event("other", other_thread, other_duty, Some(h.record.id))
		.await;
	h.push_activation("duty_event:not-a-uuid").await;
	h.push_activation(&format!("duty_event:{}", Uuid::new_v4()))
		.await;
	h.push_activation(&format!("duty_event:{other_run_event}"))
		.await;
	h.push_activation(&format!("duty_event:{other_tenant_event}"))
		.await;

	let wake = h.next_wait_event().await;
	let events = h.wait_events().await;

	assert_eq!(
		wake, None,
		"undeliverable duty events must not wake the Run"
	);
	assert!(!events.has_more);
	assert!(events.events.is_empty());

	let own_event = h
		.insert_duty_event("acme", thread_id, duty_id, Some(h.record.id))
		.await;
	let observed_event = h
		.insert_duty_event("acme", thread_id, duty_id, Some(Uuid::new_v4()))
		.await;
	h.insert_plan_wait(thread_id, duty_id, observed_event).await;
	let own_gen = h.push_activation(&format!("duty_event:{own_event}")).await;
	let observed_gen = h
		.push_activation(&format!("duty_event:{observed_event}"))
		.await;

	let wake = h.next_wait_event().await;
	let events = h.wait_events().await;

	assert!(wake.is_some());
	assert!(!events.has_more);
	assert_eq!(
		events
			.events
			.iter()
			.map(|event| event.generation)
			.collect::<Vec<_>>(),
		vec![own_gen, observed_gen]
	);
	assert!(events.events.iter().all(|event| event.duty_event.is_some()));
}
