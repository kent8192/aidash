//! Real PostgreSQL regression tests for the end of a Tool Batch whose children
//! are still rolling back. Only the connections of the children go through the
//! `DelayProxy`, and no child locks the authority itself, so the step's own
//! lease is all that keeps a withdrawal waiting. It must do so until the last
//! child's physical rollback, when the step is cancelled from outside and when
//! the step ends its batch itself (ADR 0010, ADR 0121, ADR 0153, ADR 0234).
use super::{Environment, Guard, Visibility};
use crate::database::fixture::PoolFixture as _;
use crate::{
	apps::execution::test_database::{DatabaseFixture, database},
	database::{
		authority_change, disposal, held,
		native::{self, Pool},
		provider_io,
		visibility::VisibilityEpoch,
	},
	egress_tests::settings,
	tenant_roots,
};
use aidash_application::{
	Result,
	ports::{
		ModelProvider,
		bindings::BindingResolver,
		execution::{
			ContextSourceFrame, ContextSourceHandle, ExecutionAgent, ExecutionAuthority,
			ExecutionCatalog, ExecutionEnvironment, ExecutionHome, ExecutionStore, ExecutionTool,
			PlannedContextSource, SemanticContextRead, ToolSlots, Tools, worker::TaskScope,
		},
	},
	task_group::{ChildContext, ExpectedVisibilityEpoch, RunDrains, TaskGroup, visibility},
	tenancy::TenancyScope,
};
use aidash_domain::{
	Run, RunState, TaskStatus,
	model::ModelConfig,
	provider::{ModelResponse, ToolCall, ToolSpec},
	registry::Entry,
	run_state::ToolCallState,
	tool::{
		ToolContract, builtin_contract,
		concurrency::{ConcurrentCall, OutputKind, Resource, ResourceClaim},
	},
};
use async_trait::async_trait;
use reinhardt::query::{
	Alias, Expr, ExprTrait, LockBehavior, LockType, PostgresQueryBuilder, Query,
	QueryStatementBuilder,
};
use serde_json::{Value, json};
use std::{
	collections::BTreeMap,
	future::Future,
	pin::Pin,
	sync::{
		Arc,
		atomic::{AtomicUsize, Ordering},
	},
	time::Duration,
};
use tokio::{sync::Notify, time::timeout};
use uuid::Uuid;

struct DelayedReadTool {
	pool: Pool,
	tenant: TenancyScope,
	expected_epoch: ExpectedVisibilityEpoch,
	entered_count: Arc<AtomicUsize>,
	expected_children: usize,
	all_entered: Arc<Notify>,
}

#[async_trait]
impl ExecutionTool for DelayedReadTool {
	fn specification(&self) -> ToolSpec {
		ToolSpec {
			name: "file_read".into(),
			description: "Delayed read fixture".into(),
			parameters: json!({"type": "object"}),
		}
	}

	fn contract(&self) -> ToolContract {
		builtin_contract("file_read").expect("file_read contract")
	}

	fn replay_safe(&self) -> bool {
		true
	}

	fn agent_result(
		&self,
		receipt: Value,
		_replay_safe: bool,
	) -> aidash_domain::agent_result::AgentResult {
		aidash_domain::agent_result::AgentResult::Done { data: receipt }
	}

	fn concurrent_call(&self, _input: &Value) -> Option<ConcurrentCall> {
		Some(ConcurrentCall {
			claims: vec![ResourceClaim::shared(Resource::WorkingArea)],
			output_bytes: 64,
			output: OutputKind::Text,
		})
	}

	async fn invoke(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_run: &Run,
		_input: Value,
		_key: &str,
	) -> Result<Value> {
		panic!("delayed read fixture must execute through Tool Batch dispatch")
	}

	async fn dispatch(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_run: &Run,
		_admitted: Value,
		_key: &str,
	) -> Result<Value> {
		assert_eq!(
			visibility::current_expected_epoch(),
			Some(self.expected_epoch),
			"Tool Batch child must inherit parent ExpectedVisibilityEpoch"
		);
		let mut tx = self
			.pool
			.begin(&self.tenant)
			.await
			.map_err(|error| aidash_application::Error::Conflict(error.to_string()))?;
		// A plain read takes no row lock: the authority stays protected by the
		// step's lease only.
		let read = Query::select()
			.column(Alias::new("tenant"))
			.from(Alias::new("authorization_bundles"))
			.and_where(Expr::col("tenant").eq("acme"))
			.to_string(PostgresQueryBuilder);
		let _: String = native::query_scalar(&read)
			.scalar_one(&mut *tx)
			.await
			.map_err(|error| aidash_application::Error::Conflict(error.to_string()))?;
		if self.entered_count.fetch_add(1, Ordering::SeqCst) + 1 == self.expected_children {
			self.all_entered.notify_one();
		}
		// Keep the transaction open until this child is cancelled, while the
		// DelayProxy holds its rollback back on the wire.
		let _held = &tx;
		std::future::pending::<()>().await;
		unreachable!("cancelled before resuming")
	}
}

struct DelayedBatchEnv<'env, 'inner> {
	inner: &'env Environment<'inner>,
	slots: ToolSlots,
	tool: Arc<dyn ExecutionTool>,
	run_cancelled: Arc<Notify>,
}

#[async_trait]
impl BindingResolver for DelayedBatchEnv<'_, '_> {
	async fn tools(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_run: &Run,
	) -> Result<Tools> {
		Ok(BTreeMap::from([(
			"file_read".to_owned(),
			Arc::clone(&self.tool),
		)]))
	}
}

#[async_trait]
impl ExecutionEnvironment for DelayedBatchEnv<'_, '_> {
	fn node_id(&self) -> &str {
		self.inner.node_id()
	}

	fn store(&self) -> &dyn ExecutionStore {
		self.inner.store()
	}

	fn catalog(&self) -> &dyn ExecutionCatalog {
		self.inner.catalog()
	}

	fn authority(&self) -> Option<&dyn ExecutionAuthority> {
		self.inner.authority()
	}

	fn home(&self, run: &Run) -> Box<dyn ExecutionHome> {
		self.inner.home(run)
	}

	fn agent(&self, entry: &Entry) -> Result<ExecutionAgent> {
		self.inner.agent(entry)
	}

	fn tool_slots(&self) -> Option<&ToolSlots> {
		Some(&self.slots)
	}

	fn provider(&self, model: ModelConfig) -> Result<Arc<dyn ModelProvider>> {
		self.inner.provider(model)
	}

	fn binding_resolver(&self) -> &dyn BindingResolver {
		self
	}

	fn context_source_plan(&self, run: &Run) -> Result<Vec<PlannedContextSource>> {
		self.inner.context_source_plan(run)
	}

	async fn context_source(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
		source: &ContextSourceHandle,
		worker: Uuid,
		frame: ContextSourceFrame<'_>,
	) -> SemanticContextRead {
		self.inner
			.context_source(outside, run, source, worker, frame)
			.await
	}

	async fn recheck_source_observation(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
		content: &Value,
	) -> Result<()> {
		self.inner
			.recheck_source_observation(outside, run, content)
			.await
	}

	async fn direct_skills(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
	) -> Result<Vec<aidash_domain::exposure::DirectSkill>> {
		self.inner.direct_skills(outside, run).await
	}

	async fn direct_skill_body(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
		skill_id: Uuid,
		digest: &str,
	) -> Result<Option<String>> {
		self.inner
			.direct_skill_body(outside, run, skill_id, digest)
			.await
	}

	async fn source_revision(
		&self,
		outside: &mut aidash_application::OutsideTx,
		source: &ContextSourceHandle,
		run: &Run,
	) -> Result<Option<i64>> {
		self.inner.source_revision(outside, source, run).await
	}

	async fn cache_scope(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
	) -> Result<aidash_domain::projection::CacheScope> {
		self.inner.cache_scope(outside, run).await
	}

	async fn retrieval_scope(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
	) -> Result<aidash_domain::context::sources::RetrievalScope> {
		self.inner.retrieval_scope(outside, run).await
	}

	async fn source_retrieval_key(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
		bindings: &str,
		frame: ContextSourceFrame<'_>,
	) -> Result<aidash_domain::context::sources::RetrievalKey> {
		self.inner
			.source_retrieval_key(outside, run, bindings, frame)
			.await
	}

	async fn run_message_limit(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
	) -> Result<usize> {
		self.inner.run_message_limit(outside, run).await
	}

	async fn deliver_run_messages(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
	) -> Result<()> {
		self.inner.deliver_run_messages(outside, run).await
	}

	async fn reconcile_run_messages(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
	) -> Result<()> {
		self.inner.reconcile_run_messages(outside, run).await
	}

	async fn require_terminal_safe_delivery(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
	) -> Result<()> {
		self.inner
			.require_terminal_safe_delivery(outside, run)
			.await
	}

	async fn transition_terminal_run_messages(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
		status: TaskStatus,
	) -> Result<TaskStatus> {
		self.inner
			.transition_terminal_run_messages(outside, run, status)
			.await
	}

	fn capture_task_scope(&self) -> Arc<dyn TaskScope> {
		self.inner.capture_task_scope()
	}

	async fn wait_for_inference_interruption(
		&self,
		run: Uuid,
		included_input_seq: i64,
	) -> Result<aidash_application::ports::execution::InferenceInterruption> {
		self.inner
			.wait_for_inference_interruption(run, included_input_seq)
			.await
	}

	fn watch_inference_interruption(
		&self,
		run: Uuid,
		included_input_seq: i64,
	) -> Pin<
		Box<
			dyn Future<Output = Result<aidash_application::ports::execution::InferenceInterruption>>
				+ Send
				+ 'static,
		>,
	> {
		let _ = (run, included_input_seq);
		let cancelled = Arc::clone(&self.run_cancelled);
		Box::pin(async move {
			cancelled.notified().await;
			Ok(aidash_application::ports::execution::InferenceInterruption::Cancelled)
		})
	}

	async fn summary_dependencies_current(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
		dependencies: &aidash_domain::context::summary::SummaryDependencies,
	) -> Result<bool> {
		self.inner
			.summary_dependencies_current(outside, run, dependencies)
			.await
	}
}

/// A Run of the Tenant `acme` that a worker has leased, and what it runs in.
struct LeasedRun {
	f: crate::federation::Federation,
	tenant: TenancyScope,
	run: Run,
	leased: Run,
	token: Uuid,
	_context: reinhardt::InjectionContext,
}

async fn leased_run(database: &DatabaseFixture) -> LeasedRun {
	let context = reinhardt::InjectionContext::builder(reinhardt::SingletonScope::new()).build();
	let settings = settings::settings_for(&database.url);
	let connection = crate::database::runtime::connect(&database.url, 8)
		.await
		.unwrap();
	let f = crate::bootstrap::initialize(&context, &settings, connection)
		.await
		.unwrap();
	let tenant = tenant_roots::tenant_scope(&f.store, "acme").await;
	let thread = f
		.store
		.create_thread(&tenant, "alice", "Tool Batch drain")
		.await
		.unwrap();
	let name = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	let model_config = json!({
		"provider": "openai_compatible",
		"model_id": "fixture",
		"endpoint": "http://127.0.0.1:9/v1",
		"streaming": false,
		"context_window": 128000,
		"provider_max_output_tokens": 4096,
		"modalities": ["text"],
		"cost": {},
	});
	for (kind, id, config) in [
		("model", "batch-drain-model", model_config),
		(
			"agent",
			"batch-drain-agent",
			json!({
				"model": {"id": "batch-drain-model", "version": "1.0.0"},
				"instructions": "Run batched reads",
				"bindings": [],
				"remove_default": [],
			}),
		),
	] {
		crate::database::test_root(async |outside| {
			f.registry
				.register(
					outside,
					&name,
					serde_json::from_value(json!({
						"id": id, "version": "1.0.0", "kind": kind,
						"name": {"en": id}, "description": {"en": "Tool Batch drain fixture"},
						"capabilities": [], "languages": ["en"], "schema": {"type": "object"},
						"config": config,
					}))
					.unwrap(),
				)
				.await
		})
		.await
		.unwrap();
	}
	let agent = crate::database::test_root(async |outside| {
		f.registry
			.get(outside, &name, "batch-drain-agent", "1.0.0")
			.await
	})
	.await
	.unwrap();
	let task = f
		.store
		.create_task(
			&tenant,
			thread.id,
			&aidash_domain::NewTask {
				title: "Batch drain".into(),
				description: "Cancel during admitted batch".into(),
				requirements: json!({}),
				goal: None,
				dependencies: vec![],
				parent_id: None,
				task_model: None,
			},
			"alice",
			None,
		)
		.await
		.unwrap();
	let run = tenant_roots::admitted_run(&f, "acme", &task, &agent).await;
	let token = Uuid::new_v4();
	let leased = f.store.lease_run(token, 60).await.unwrap().unwrap();
	assert_eq!(leased.id, run.id);
	LeasedRun {
		f,
		tenant,
		run,
		leased,
		token,
		_context: context,
	}
}

/// The state of a Run whose model asked for two reads that run together.
fn two_reads(leased: &Run) -> RunState {
	RunState::ToolCall(Box::new(ToolCallState {
		response: ModelResponse {
			tool_calls: vec![
				ToolCall {
					id: "call-0".into(),
					name: "file_read".into(),
					arguments: json!({"file_id": Uuid::from_u128(1), "representation": "text"}),
				},
				ToolCall {
					id: "call-1".into(),
					name: "file_read".into(),
					arguments: json!({"file_id": Uuid::from_u128(2), "representation": "text"}),
				},
			],
			..Default::default()
		},
		response_epoch: 7,
		included_input_seq: leased.observed_input_seq,
		request_window: 1_000_000,
		batch_end: Some(2),
		..Default::default()
	}))
}

/// `bundle` with `action` denied to everyone.
fn denying(
	bundle: &crate::authorization::policy::PolicyBundle,
	action: &str,
) -> crate::authorization::policy::PolicyBundle {
	let mut denied = serde_json::to_value(bundle).unwrap();
	denied["policies"].as_array_mut().unwrap().push(json!({
		"id": "withdrawn",
		"effect": "deny",
		"subjects": {"any": true},
		"actions": [action],
		"resources": {"kinds": ["*"]}
	}));
	serde_json::from_value(denied).unwrap()
}

enum End {
	/// The step is dropped, as when its worker lease is lost.
	StepDropped,
	/// The Run is cancelled: the step joins its calls and ends its own authority.
	RunCancelled,
}

#[rstest::rstest]
#[case::step_dropped(End::StepDropped)]
#[case::run_cancelled(End::RunCancelled)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tool_batch_keeps_its_lease_until_the_last_child_has_rolled_back(
	#[future] database: DatabaseFixture,
	#[case] end: End,
) {
	let database = database.await;
	let _serial = disposal::test_lock().await;
	let proxy = native::tests::DelayProxy::start(&database.url).await;
	let child_pool = Pool::from(
		crate::database::runtime::connect(&proxy.url, 4)
			.await
			.unwrap()
			.into_postgres()
			.unwrap(),
	);
	let LeasedRun {
		f,
		tenant,
		run,
		mut leased,
		token,
		_context,
	} = leased_run(&database).await;
	leased.state = two_reads(&leased);

	let direct_pool = native::Pool::from(database.connection.clone().into_postgres().unwrap());
	let policy = crate::authorization::Authorization {
		pool: direct_pool.clone(),
	};
	let before = crate::database::test_root(async |outside| policy.snapshot(outside, "acme").await)
		.await
		.unwrap();
	let withdrawn_bundle = denying(&before.bundle, "tool.invoke");

	let drains = Arc::new(RunDrains::new());
	let admitted = drains
		.try_claim_run(run.id, 1, token)
		.await
		.expect("initial generation claim must succeed");
	let supervisor = admitted.supervisor().clone();
	let entered_count = Arc::new(AtomicUsize::new(0));
	let all_entered = Arc::new(Notify::new());
	let baseline = disposal::in_flight_count();

	let f_parent = f.clone();
	let tenant_parent = tenant.clone();
	let entered_parent = Arc::clone(&entered_count);
	let all_entered_parent = Arc::clone(&all_entered);
	let sup_parent = supervisor.clone();
	let run_cancelled = Arc::new(Notify::new());
	let cancelled_parent = Arc::clone(&run_cancelled);
	let mut parent = Box::pin(provider_io::run_owner(provider_io::run_root(
		async move |outside| {
			let mut group = TaskGroup::new();
			group
				.try_spawn_root_with_context(
					outside,
					ChildContext::new().abort_under(sup_parent),
					move |outside| {
						Box::pin(disposal::run_owner(async move {
							let guard = Guard::begin(outside, &f_parent, &leased).await.unwrap();
							let mut visibility_epoch =
								VisibilityEpoch::begin_for(outside, &f_parent.store, "step")
									.await
									.unwrap();
							let expected = ExpectedVisibilityEpoch(visibility_epoch.commit_epoch());
							let result = {
								let inner = Environment::new(&f_parent, Some(&guard), &leased);
								let env = DelayedBatchEnv {
									inner: &inner,
									slots: ToolSlots::new(2),
									tool: Arc::new(DelayedReadTool {
										pool: child_pool,
										tenant: tenant_parent,
										expected_epoch: expected,
										entered_count: entered_parent,
										expected_children: 2,
										all_entered: all_entered_parent,
									}),
									run_cancelled: cancelled_parent,
								};
								let mut vis = Visibility {
									visibility: &mut visibility_epoch,
									store: &f_parent.store,
									tenant: Some("acme"),
								};
								aidash_harness::agent::Executor::new(&env)
									.advance(outside, &mut leased, token, &mut vis)
									.await
							};
							// As the worker does after every step.
							guard
								.finish(result.map_err(crate::Error::from))
								.await
								.expect_err("a cancelled batch fails its step");
						}))
					},
				)
				.unwrap();
			let _ = group.join_first_unless_draining().await;
		},
	)));

	let nowait_policy = Query::select()
		.column(Alias::new("tenant"))
		.from(Alias::new("authorization_bundles"))
		.and_where(Expr::col("tenant").eq("acme"))
		.lock(LockType::Update)
		.lock_behavior(LockBehavior::Nowait)
		.to_string(PostgresQueryBuilder);

	timeout(Duration::from_secs(30), async {
		let pause = tokio::select! {
			() = &mut parent => panic!("Tool Batch parent finished before both children entered"),
			() = all_entered.notified() => proxy.pause().await,
		};
		// Both children have a transaction open. Their rollback cannot reach the
		// database from here on.
		let parent = match end {
			End::StepDropped => {
				drop(parent);
				None
			}
			End::RunCancelled => {
				run_cancelled.notify_one();
				Some(parent)
			}
		};

		timeout(Duration::from_secs(2), async {
			while disposal::in_flight_count() == baseline {
				tokio::task::yield_now().await;
			}
		})
		.await
		.expect("cancelled Tool Batch children must register physical disposal holds");
		assert!(supervisor.active_count() >= 1);
		// Give the step time to join its children and to try to end its lease.
		tokio::time::sleep(Duration::from_millis(200)).await;

		let mut observer = database.begin_in(&tenant).await;
		let locked = native::query_scalar::<String>(&nowait_policy)
			.scalar_one(&mut *observer)
			.await
			.expect_err("the step's lease must stay while a child's rollback is paused");
		observer.rollback().await.unwrap();
		assert!(
			locked.has_database_code("55P03"),
			"expected lock_not_available (55P03), got {locked:?}"
		);

		let mut recovery = Box::pin(drains.try_claim_run(run.id, 2, Uuid::new_v4()));
		assert!(
			timeout(Duration::from_millis(200), &mut recovery)
				.await
				.is_err(),
			"next-generation recovery must remain blocked while child rollback is paused"
		);

		let mut withdrawal =
			Box::pin(policy.replace("acme", before.revision, withdrawn_bundle, "admin"));
		let mut raised = false;
		timeout(Duration::from_secs(2), async {
			while !raised {
				assert!(
					timeout(Duration::from_millis(20), &mut withdrawal)
						.await
						.is_err(),
					"ADR 0121 authority withdrawal must wait for admitted child rollback"
				);
				raised = !authority_change::is_clear(&direct_pool, "acme").await;
			}
		})
		.await
		.expect("authority change flag must stay raised while waiting for child cleanup");
		assert!(
			timeout(Duration::from_millis(200), &mut withdrawal)
				.await
				.is_err(),
			"ADR 0121 authority withdrawal must stay blocked while child rollback is paused"
		);

		// Release physical rollback bytes; recovery and withdrawal may now finish.
		drop(pause);
		let next = timeout(Duration::from_secs(5), recovery)
			.await
			.expect("recovery must finish once child rollback completes")
			.expect("claim revision 2 must advance after drain");
		assert_eq!(next.claim_revision(), 2);
		if let Some(parent) = parent {
			timeout(Duration::from_secs(5), parent)
				.await
				.expect("the step ends once its children have rolled back");
		}
		let after = timeout(Duration::from_secs(5), withdrawal)
			.await
			.expect("authority withdrawal must finish once child rollback completes")
			.unwrap();
		assert_eq!(after.revision, before.revision + 1);
		assert_eq!(supervisor.active_count(), 0);
		assert_eq!(disposal::in_flight_count(), baseline);

		let mut observer = database.begin_in(&tenant).await;
		let tenant_locked = timeout(
			Duration::from_secs(1),
			native::query_scalar::<String>(&nowait_policy).scalar_one(&mut *observer),
		)
		.await
		.expect("NOWAIT policy lock must succeed immediately after drain completes")
		.unwrap();
		assert_eq!(tenant_locked, "acme");
		observer.rollback().await.unwrap();
	})
	.await
	.expect("Tool Batch drain regression test timed out");
}

/// Only a step that calls tools makes a withdrawal wait, and only until its call
/// gives the lease up. In every other step the withdrawal lands at once. Either
/// way the step's next use of its authority is refused (ADR 0010, ADR 0234).
#[rstest::rstest]
#[case::thinking(false, false)]
#[case::last_answer(true, false)]
#[case::calling_tools(true, true)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_withdrawal_waits_for_a_running_call_only_and_the_step_is_refused_after_it(
	#[future] database: DatabaseFixture,
	#[case] answered: bool,
	#[case] calls: bool,
) {
	let database = database.await;
	let _serial = disposal::test_lock().await;
	let LeasedRun {
		f,
		mut leased,
		_context,
		..
	} = leased_run(&database).await;
	if answered {
		leased.state = two_reads(&leased);
	}
	if !calls && let RunState::ToolCall(answer) = &mut leased.state {
		answer.response.tool_calls.clear();
		answer.batch_end = None;
	}
	let pool = native::Pool::from(database.connection.clone().into_postgres().unwrap());
	let policy = crate::authorization::Authorization { pool: pool.clone() };
	let before = crate::database::test_root(async |outside| policy.snapshot(outside, "acme").await)
		.await
		.unwrap();
	let withdrawn = denying(&before.bundle, "thread.read");
	let (begun, give_up, changed) = (
		Arc::new(Notify::new()),
		Arc::new(Notify::new()),
		Arc::new(Notify::new()),
	);
	let (step_begun, step_give_up, step_changed) =
		(begun.clone(), give_up.clone(), changed.clone());

	// A flow of its own: the transactions opened beside the step are not the step's.
	let step = held::flow(provider_io::run_owner(provider_io::run_root(
		async |outside| {
			let guard = Guard::begin(outside, &f, &leased).await.unwrap();
			assert_eq!(guard.transaction_active().await, calls);
			step_begun.notify_one();
			let refused = if calls {
				step_give_up.notified().await;
				let error = guard
					.authority()
					.outside_transaction(outside, async |_| step_changed.notified().await)
					.await
					.expect_err("a call cannot take back an authority that was withdrawn");
				assert!(
					matches!(error, crate::Error::AuthorityRefused(_)),
					"{error:?}"
				);
				error
			} else {
				step_changed.notified().await;
				let Err(error) = guard.authority().phase(outside).await else {
					panic!("a phase must not open with an authority that was withdrawn")
				};
				assert!(error.is_forbidden(), "{error:?}");
				error
			};
			assert!(!guard.transaction_active().await);
			guard
				.finish(Err(refused))
				.await
				.expect_err("the step ends with the refusal");
		},
	)));
	let before_revision = before.revision;
	let withdrawal = tokio::spawn(async move {
		begun.notified().await;
		let mut change = Box::pin(policy.replace("acme", before_revision, withdrawn, "admin"));
		if calls {
			timeout(Duration::from_secs(5), async {
				loop {
					assert!(
						timeout(Duration::from_millis(50), &mut change)
							.await
							.is_err(),
						"a withdrawal must wait for the running call"
					);
					if !authority_change::is_clear(&pool, "acme").await {
						break;
					}
				}
			})
			.await
			.expect("the withdrawal must announce itself while it waits");
			assert_eq!(
				crate::database::test_root(async |outside| policy.snapshot(outside, "acme").await)
					.await
					.unwrap()
					.revision,
				before_revision
			);
			give_up.notify_one();
		}
		let after = timeout(Duration::from_secs(5), change)
			.await
			.expect("nothing may hold the withdrawal back now")
			.unwrap();
		assert_eq!(after.revision, before_revision + 1);
		changed.notify_one();
	});
	timeout(Duration::from_secs(30), async {
		let ((), joined) = tokio::join!(step, withdrawal);
		joined.unwrap();
	})
	.await
	.expect("the step and the withdrawal must both finish");
}
