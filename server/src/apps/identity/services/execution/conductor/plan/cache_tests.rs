//! Cache correctness and resilience tests for ADR 0116 (Track C / Issue #1671).
#![allow(clippy::disallowed_methods)] // Tests intentionally inspect and inject failures directly in PG/Redis.

use super::*;
use crate::apps::execution::models::Run as RunModel;
use crate::apps::execution::models::subnode_journal::{self, Stream};
use crate::apps::execution::test_database::{DatabaseFixture, database};
use crate::apps::identity::repositories::execution::guard::UseGuard;
use crate::apps::identity::services::{
	access::Access, core::Authorization, identity::SubjectIdentity,
};
use crate::cache::{
	BINDING_SNAPSHOT_FORMAT_VERSION, BindingIdentity, CachedSubnodeJournal, DynamicL2Cache,
	JournalCache, LatestJournalPointer, SUBNODE_JOURNAL_FORMAT_VERSION, binding_snapshot_key,
	journal_latest_key, journal_versioned_key,
};
use crate::database::fixture::AccessFixture as _;
use crate::database::fixture::PoolFixture as _;
use crate::database::test_root;
use aidash_application::ports::authorization::guard::UseRecheckScope;
use aidash_application::tenancy::TenancyScope;
use aidash_domain::registry::bindings::BindingSnapshot;
use aidash_domain::topology::journal::{
	AppliedTopology, Change, Command as JournalCommand, Outcome,
};
use aidash_domain::topology::task_plan::{
	ActivePlan, Confirmation, Execution, PlanEntry, PlannedTask,
};
use aidash_domain::{RunMetadata, nodes::NodeName};
use async_trait::async_trait;
use chrono::Utc;
use reinhardt::core::exception::{Error as FrameworkError, Result as FrameworkResult};
use reinhardt::query::{
	Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use reinhardt::test::testcontainers::{
	ContainerAsync, GenericImage,
	core::{IntoContainerPort, WaitFor},
	runners::AsyncRunner,
};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::{
	Arc,
	atomic::{AtomicBool, Ordering},
};
use std::time::Duration;
use uuid::Uuid;

struct FaultyL2 {
	fail_get: AtomicBool,
	fail_set: AtomicBool,
}

impl FaultyL2 {
	fn always_failing() -> Self {
		Self {
			fail_get: AtomicBool::new(true),
			fail_set: AtomicBool::new(true),
		}
	}
}

#[async_trait]
impl DynamicL2Cache for FaultyL2 {
	async fn get_raw(&self, _key: &str) -> FrameworkResult<Option<Vec<u8>>> {
		if self.fail_get.load(Ordering::Relaxed) {
			return Err(FrameworkError::Serialization(
				"injected L2 get failure".into(),
			));
		}
		Ok(None)
	}
	async fn set_raw(
		&self,
		_key: &str,
		_value: Vec<u8>,
		_ttl: Option<Duration>,
	) -> FrameworkResult<()> {
		if self.fail_set.load(Ordering::Relaxed) {
			return Err(FrameworkError::Serialization(
				"injected L2 set failure".into(),
			));
		}
		Ok(())
	}
	async fn delete_raw(&self, _key: &str) -> FrameworkResult<()> {
		Ok(())
	}
	async fn has_key_raw(&self, _key: &str) -> FrameworkResult<bool> {
		Ok(false)
	}
	async fn clear_raw(&self) -> FrameworkResult<()> {
		Ok(())
	}
}

async fn start_redis() -> (ContainerAsync<GenericImage>, String) {
	let container = GenericImage::new("redis", "8.0.0")
		.with_exposed_port(6379.tcp())
		.with_wait_for(WaitFor::message_on_stdout("Ready to accept connections"))
		.start()
		.await
		.expect("start local redis:8.0.0 container");
	let port = container
		.get_host_port_ipv4(6379)
		.await
		.expect("redis host port");
	(container, format!("redis://127.0.0.1:{port}"))
}

struct PlanFixture {
	_database: DatabaseFixture,
	store: crate::store::Store,
	scope: TenancyScope,
	deployment: String,
	node: String,
	conductor_thread: Uuid,
	subnode_a: Uuid,
	subnode_b: Uuid,
	member_task_b: Uuid,
	stream_a: Stream,
	completion_msg_a: Uuid,
	alice: SubjectIdentity,
	bob: SubjectIdentity,
}

async fn build_store(
	database: &DatabaseFixture,
	cache: Arc<JournalCache>,
	deployment: &str,
) -> crate::store::Store {
	crate::store::Store::from_pool(
		database.connection.clone().into_postgres().unwrap(),
		aidash_domain::nodes::DeploymentId::parse(deployment).unwrap(),
	)
	.await
	.unwrap()
	.with_journal_cache(cache)
}

async fn append_committed(
	store: &crate::store::Store,
	scope: &TenancyScope,
	stream: &Stream,
	key: &str,
	change: Change,
) -> u64 {
	let mut tx = store.pool.begin(scope).await.unwrap();
	let head: Option<i64> = native::query_scalar(
		&Query::select()
			.column(Alias::new("sequence"))
			.from(Alias::new("subnode_journal_events"))
			.and_where(Expr::col("subnode").eq(Expr::value(stream.subnode)))
			.order_by(Alias::new("sequence"), reinhardt::query::Order::Desc)
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut *tx)
	.await
	.unwrap();
	let cmd = JournalCommand {
		expected_sequence: head.unwrap_or(0) as u64,
		sender_task: None,
		trace_id: stream.card,
		cause: None,
		at: Utc::now(),
		dedup_key: key.to_owned(),
		change,
	};
	let appended = stream.append(&mut *tx, cmd, None).await.unwrap();
	tx.commit().await.unwrap();
	match appended {
		subnode_journal::Append::Written(ev, _, _) | subnode_journal::Append::Replay(ev) => {
			assert!(
				!matches!(ev.change, Change::Refused(_)),
				"journal command {key} refused: {:?}",
				ev.change
			);
			ev.sequence
		}
	}
}

fn queue_topology_doc() -> aidash_domain::topology::Topology {
	serde_json::from_value(json!({
		"participants": [
			{"id": "worker", "agent": "worker@1.0.0", "why": "Process queue items"},
			{"id": "boundary", "agent": "worker@1.0.0", "why": "Outside queue boundary"}
		],
		"threads": [
			{"id": "queue-exit", "participants": ["worker", "boundary"], "writers": ["worker", "boundary"], "ask": [], "pass": [["worker", "boundary"]], "why": "Exit queue"},
			{"id": "queue-entry", "participants": ["worker", "boundary"], "writers": ["worker", "boundary"], "ask": [], "pass": [["boundary", "worker"]], "back": [{"pair": ["boundary", "worker"], "rounds": 1}], "why": "Enter queue"}
		],
		"load_balancing": [{
			"queue": "items",
			"members": ["worker"],
			"source": {"items": [{"item_id": "item-1", "instruction": "Do item 1"}]},
			"completion_criteria": "All items completed",
			"why": "Queue items"
		}],
		"entry_points": ["worker"],
		"exit_points": ["worker"],
		"why_entry_exit": "Queue worker"
	}))
	.unwrap()
}

fn simple_topology_doc() -> aidash_domain::topology::Topology {
	serde_json::from_value(json!({
		"participants": [
			{"id": "worker", "agent": "worker@1.0.0", "why": "Do task B"}
		],
		"threads": [],
		"entry_points": ["worker"],
		"exit_points": ["worker"],
		"why_entry_exit": "Single worker"
	}))
	.unwrap()
}

async fn create_member_task(
	store: &crate::store::Store,
	scope: &TenancyScope,
	thread: Uuid,
	title: &str,
) -> Uuid {
	let input = aidash_domain::NewTask {
		task_model: None,
		title: title.into(),
		description: "Process the assigned work".into(),
		goal: None,
		requirements: json!({}),
		dependencies: vec![],
		parent_id: None,
	};
	store
		.create_task(scope, thread, &input, "alice", None)
		.await
		.unwrap()
		.id
}

async fn setup_plan_fixture(database: DatabaseFixture, cache: Arc<JournalCache>) -> PlanFixture {
	let scope = database.tenant("acme").await;
	let deployment = "aidash://journal-cache-test";
	let store = build_store(&database, cache, deployment).await;
	let node = NodeName::derived("acme").to_string();

	let auth = Authorization {
		pool: store.pool.clone(),
	};
	let full_bundle = serde_json::from_value(json!({
		"tenant": "acme",
		"subjects": {
			"alice": {"kind": "user"},
			"bob": {"kind": "user"}
		},
		"policies": [{
			"id": "all-read",
			"effect": "allow",
			"subjects": {"any": true},
			"actions": ["*"],
			"resources": {"kinds": ["*"]}
		}]
	}))
	.unwrap();
	auth.replace("acme", 0, full_bundle, "fixture")
		.await
		.unwrap();
	let alice_cred = test_root(async |outside| {
		auth.issue_credential(outside, "acme", "alice", 3600, "fixture")
			.await
	})
	.await
	.unwrap();
	let bob_cred = test_root(async |outside| {
		auth.issue_credential(outside, "acme", "bob", 3600, "fixture")
			.await
	})
	.await
	.unwrap();
	let alice = SubjectIdentity {
		http_session: None,
		tenant: "acme".into(),
		subject: "alice".into(),
		credential_id: alice_cred.credential.id,
	};
	let bob = SubjectIdentity {
		http_session: None,
		tenant: "acme".into(),
		subject: "bob".into(),
		credential_id: bob_cred.credential.id,
	};

	let conductor = store
		.create_thread(&scope, "alice", "Conductor Root")
		.await
		.unwrap();
	let sub_a = store
		.create_thread(&scope, "alice", "Subnode A")
		.await
		.unwrap();
	let sub_b = store
		.create_thread(&scope, "alice", "Subnode B")
		.await
		.unwrap();
	let stream_a = Stream {
		tenant: "acme".into(),
		node: node.clone(),
		card: sub_a.id,
		subnode: sub_a.id,
	};
	let stream_b = Stream {
		tenant: "acme".into(),
		node: node.clone(),
		card: sub_b.id,
		subnode: sub_b.id,
	};

	// Seed Subnode A with topology (concurrency limit 1) -> enqueue 3 items -> take & settle item-1 -> take item-2 -> participant joined.
	// Leaves queue progress at done=1, running=1, left=1, at exact committed sequence 6.
	append_committed(
		&store,
		&scope,
		&stream_a,
		"apply-a",
		Change::TopologyApplied(Box::new(AppliedTopology {
			document: queue_topology_doc(),
			conductor: Uuid::new_v4(),
			links: Default::default(),
			bindings: Default::default(),
			limits: BTreeMap::from([("items".into(), 1)]),
			confirmed_inputs: Default::default(),
		})),
	)
	.await;
	append_committed(
		&store,
		&scope,
		&stream_a,
		"enq-a-1",
		Change::Enqueued {
			queue: "items".into(),
			waiter: None,
			wave: Some("w1".into()),
			items: vec![
				serde_json::from_value(json!({"item_id": "item-1", "instruction": "Do 1"}))
					.unwrap(),
				serde_json::from_value(json!({"item_id": "item-2", "instruction": "Do 2"}))
					.unwrap(),
				serde_json::from_value(json!({"item_id": "item-3", "instruction": "Do 3"}))
					.unwrap(),
			],
		},
	)
	.await;
	let item1_task = Uuid::new_v4();
	append_committed(
		&store,
		&scope,
		&stream_a,
		"take-1",
		Change::ItemDispatched {
			queue: "items".into(),
			item: "item-1".into(),
			task: item1_task,
			budget_refused: false,
			thread: None,
		},
	)
	.await;
	append_committed(
		&store,
		&scope,
		&stream_a,
		"settle-1",
		Change::Settled {
			queue: "items".into(),
			item: "item-1".into(),
			task: item1_task,
			outcome: Outcome::Completed {
				summary: Some("Item 1 finished cleanly".into()),
				acp: None,
			},
		},
	)
	.await;
	let item2_task = Uuid::new_v4();
	append_committed(
		&store,
		&scope,
		&stream_a,
		"take-2",
		Change::ItemDispatched {
			queue: "items".into(),
			item: "item-2".into(),
			task: item2_task,
			budget_refused: false,
			thread: None,
		},
	)
	.await;
	let member_task_a = create_member_task(&store, &scope, sub_a.id, "Boundary").await;
	append_committed(
		&store,
		&scope,
		&stream_a,
		"join-a",
		Change::ParticipantJoined {
			participant: "boundary".into(),
			task: member_task_a,
		},
	)
	.await;

	// Seed Subnode B with simple topology (and explicit participant binding) + participant outcome.
	append_committed(
		&store,
		&scope,
		&stream_b,
		"apply-b",
		Change::TopologyApplied(Box::new(AppliedTopology {
			document: simple_topology_doc(),
			conductor: Uuid::new_v4(),
			links: Default::default(),
			bindings: BTreeMap::from([(
				"worker".into(),
				aidash_domain::topology::journal::ParticipantBinding {
					agent: aidash_domain::registry::EntityRef {
						id: "worker".into(),
						version: "1.0.0".into(),
					},
					model: None,
					allowance: aidash_domain::subnodes::Allowance {
						tools: Default::default(),
						secrets: Default::default(),
					},
					role_prompt: None,
					external_agent: None,
				},
			)]),
			limits: Default::default(),
			confirmed_inputs: Default::default(),
		})),
	)
	.await;
	let member_task_b = create_member_task(&store, &scope, sub_b.id, "Worker").await;
	append_committed(
		&store,
		&scope,
		&stream_b,
		"join-b",
		Change::ParticipantJoined {
			participant: "worker".into(),
			task: member_task_b,
		},
	)
	.await;

	// Completion message stored in subnode A's thread.
	let completion_msg_a = Uuid::new_v4();
	sqlx::query(
		"INSERT INTO messages (id, tenant, thread_id, sender, content, idempotency_key) VALUES ($1, 'acme', $2, 'worker', 'Completion A', $1::text)",
	)
	.bind(completion_msg_a)
	.bind(sub_a.id)
	.execute(store.pool.fixture_driver())
	.await
	.unwrap();

	let state = State {
		stored: None,
		plan: ActivePlan {
			revision: 1,
			entries: BTreeMap::from([
				(
					"task-a".into(),
					PlanEntry {
						task: PlannedTask {
							id: "task-a".into(),
							parent: None,
							deliverable: "Deliverable A".into(),
							completion_criteria: "Done A".into(),
							required_byproducts: vec![],
							approvals: vec![],
							duty_observation: None,
							topology: Some(queue_topology_doc()),
							dependencies: vec![],
							fold_verification: None,
						},
						execution: Execution::Running,
						stop_reason: None,
						replaced_by: None,
						retired: None,
						started_at: Some(Utc::now()),
						last_change_at: Some(Utc::now()),
					},
				),
				(
					"task-b".into(),
					PlanEntry {
						task: PlannedTask {
							id: "task-b".into(),
							parent: None,
							deliverable: "Deliverable B".into(),
							completion_criteria: "Done B".into(),
							required_byproducts: vec![],
							approvals: vec![],
							duty_observation: None,
							topology: Some(simple_topology_doc()),
							dependencies: vec![],
							fold_verification: None,
						},
						execution: Execution::Running,
						stop_reason: None,
						replaced_by: None,
						retired: None,
						started_at: Some(Utc::now()),
						last_change_at: Some(Utc::now()),
					},
				),
			]),
		},
		subnodes: BTreeMap::from([("task-a".into(), sub_a.id), ("task-b".into(), sub_b.id)]),
		results: vec![Confirmed {
			task: "task-a".into(),
			name: "report".into(),
			version: completion_msg_a,
			thread: sub_a.id,
			by: Confirmation::Conductor,
		}],
		proposals: vec![],
		draft: None,
	};
	let plan_json = serde_json::to_value(&state).unwrap();
	store
		.pool
		.atomic(&scope, async |tx| {
			crate::database::lock_order::execute_update_for_mode(
				tx,
				crate::database::lock_order::LockResource::Threads,
				vec![crate::database::lock_order::LockKey::Uuid(conductor.id)],
				crate::database::lock_order::LockMode::NoKeyUpdate,
				true,
				|update| {
					update
						.value(Alias::new("task_plan"), Expr::value(plan_json))
						.and_where(Expr::col("id").eq(Expr::value(conductor.id)));
				},
			)
			.await?;
			Ok(())
		})
		.await
		.unwrap();

	PlanFixture {
		_database: database,
		store,
		scope,
		deployment: deployment.to_owned(),
		node,
		conductor_thread: conductor.id,
		subnode_a: sub_a.id,
		subnode_b: sub_b.id,
		member_task_b,
		stream_a,
		completion_msg_a,
		alice,
		bob,
	}
}

async fn read_plan_view(
	store: &crate::store::Store,
	identity: &SubjectIdentity,
	thread: Uuid,
) -> Result<Value> {
	let mut access = Access::begin(store, identity).await?;
	let res = view(&mut access, thread).await;
	let snapshot = access.finish(res).await?;
	Ok(serde_json::to_value(snapshot)?)
}

fn normalized_plan_projection(mut view: Value) -> Value {
	if let Some(obj) = view.as_object_mut() {
		obj.remove("now");
		if let Some(tasks) = obj.get_mut("activity").and_then(Value::as_array_mut) {
			for t in tasks {
				if let Some(t_obj) = t.as_object_mut() {
					t_obj.remove("started_seconds_ago");
					t_obj.remove("last_change_seconds_ago");
				}
			}
		}
	}
	view
}

fn queue_progress_for(view: &Value, task_id: &str) -> (u64, u64, u64) {
	let task = view["activity"]
		.as_array()
		.unwrap()
		.iter()
		.find(|t| t["task"] == task_id)
		.expect("activity entry present");
	(
		task["queue"]["done"].as_u64().unwrap(),
		task["queue"]["running"].as_u64().unwrap(),
		task["queue"]["left"].as_u64().unwrap(),
	)
}

fn w_act_queue(
	t: &aidash_application::ports::execution::PlanTaskActivity,
) -> Option<(u64, u64, u64)> {
	t.queue
		.as_ref()
		.map(|q| (u64::from(q.done), u64::from(q.running), u64::from(q.left)))
}

#[rstest::rstest]
#[tokio::test]
async fn cold_and_warm_in_memory_read_matches_tasks_outcomes_completion_and_queue_progress(
	#[future] database: DatabaseFixture,
) {
	let cache = Arc::new(JournalCache::in_memory_default());
	let fx = setup_plan_fixture(database.await, cache.clone()).await;

	// Cold read populates L1 without any Redis backend configured.
	assert!(!cache.is_hybrid());
	let cold = read_plan_view(&fx.store, &fx.alice, fx.conductor_thread)
		.await
		.unwrap();
	let s1 = cache.stats();
	assert_eq!(s1.journal_full_rebuilds, 2, "two subnodes rebuilt: {s1:?}");
	assert_eq!(s1.journal_exact_hits, 0);
	assert_eq!(queue_progress_for(&cold, "task-a"), (1, 1, 1));
	assert_eq!(cold["results"][0]["version"], json!(fx.completion_msg_a));
	assert!(cold["plan"]["entries"].get("task-a").is_some());
	assert_eq!(
		cold["plan"]["entries"]["task-b"]["members"][0]["task_id"],
		json!(fx.member_task_b)
	);

	// Also verify participant and queue item outcomes via read_cached.
	let mut tx = fx.store.pool.begin(&fx.scope).await.unwrap();
	let saved_a = super::journal::read_cached(&mut *tx, fx.subnode_a, &fx.deployment, &cache)
		.await
		.unwrap()
		.unwrap();
	let saved_b = super::journal::read_cached(&mut *tx, fx.subnode_b, &fx.deployment, &cache)
		.await
		.unwrap()
		.unwrap();
	assert!(saved_b.runtime.members.contains_key("worker"));
	assert_eq!(
		saved_a.state.queues["items"].state.items["item-1"]
			.summary
			.as_deref(),
		Some("Item 1 finished cleanly")
	);
	tx.commit().await.unwrap();

	// Warm local read hits L1 with zero rebuilds and identical visible Tasks / outcomes / completion IDs / queue progress.
	let before_warm = cache.stats();
	let warm = read_plan_view(&fx.store, &fx.alice, fx.conductor_thread)
		.await
		.unwrap();
	let after_warm = cache.stats();
	assert_eq!(
		after_warm.journal_exact_hits - before_warm.journal_exact_hits,
		2
	);
	assert_eq!(
		after_warm.journal_full_rebuilds,
		before_warm.journal_full_rebuilds
	);
	assert_eq!(
		normalized_plan_projection(cold),
		normalized_plan_projection(warm)
	);
}

#[rstest::rstest]
#[tokio::test]
async fn real_redis_bidirectional_api_worker_reuse_and_independent_authority_recheck(
	#[future] database: DatabaseFixture,
) {
	let (_redis_container, redis_url) = start_redis().await;
	let api_cache = Arc::new(
		JournalCache::with_redis(&redis_url, Some(Duration::from_secs(300)), 1)
			.await
			.expect("connect API HybridCache to Redis"),
	);
	let worker_cache = Arc::new(
		JournalCache::with_redis(&redis_url, Some(Duration::from_secs(300)), 1)
			.await
			.expect("connect Worker HybridCache to Redis"),
	);
	assert!(api_cache.is_hybrid());
	assert!(worker_cache.is_hybrid());

	let fx = setup_plan_fixture(database.await, api_cache.clone()).await;
	let worker_store = fx.store.clone().with_journal_cache(worker_cache.clone());

	// 1. Worker side performs the first Task Plan activity read -> rebuilds from PG, writes Redis L2.
	let mut tx = worker_store.pool.begin(&fx.scope).await.unwrap();
	let worker_act = activity_cached(&mut *tx, fx.conductor_thread, &fx.deployment, &worker_cache)
		.await
		.unwrap()
		.unwrap();
	tx.commit().await.unwrap();
	assert_eq!(worker_cache.stats().journal_full_rebuilds, 2);
	let w_task_a = worker_act
		.tasks
		.iter()
		.find(|t| t.task == "task-a")
		.unwrap();
	assert_eq!(w_act_queue(w_task_a), Some((1, 1, 1)));

	// 2. API side (empty L1!) reads via plan::view -> reuses Worker's cached state from Redis L2!
	let api_view_1 = read_plan_view(&fx.store, &fx.alice, fx.conductor_thread)
		.await
		.unwrap();
	let s_api = api_cache.stats();
	assert_eq!(s_api.journal_exact_hits, 2, "API hit Redis L2: {s_api:?}");
	assert_eq!(s_api.journal_full_rebuilds, 0);
	assert_eq!(queue_progress_for(&api_view_1, "task-a"), (1, 1, 1));

	// Next API read hits API's promoted L1.
	let api_view_2 = read_plan_view(&fx.store, &fx.alice, fx.conductor_thread)
		.await
		.unwrap();
	assert_eq!(api_cache.stats().journal_exact_hits, 4);
	assert_eq!(
		normalized_plan_projection(api_view_1),
		normalized_plan_projection(api_view_2)
	);

	// 3. Journal advances (item-2 completes). API reads first -> delta replay writes seq 7 to Redis L2!
	let rows = {
		let mut tx_r = fx.store.pool.begin(&fx.scope).await.unwrap();
		let r = fx.stream_a.rows(&mut *tx_r).await.unwrap();
		tx_r.commit().await.unwrap();
		r
	};
	let item2_task = fx
		.stream_a
		.decode(rows)
		.unwrap()
		.into_iter()
		.find_map(|ev| match ev.change {
			Change::ItemDispatched { item, task, .. } if item == "item-2" => Some(task),
			_ => None,
		})
		.unwrap();
	append_committed(
		&fx.store,
		&fx.scope,
		&fx.stream_a,
		"settle-2",
		Change::Settled {
			queue: "items".into(),
			item: "item-2".into(),
			task: item2_task,
			outcome: Outcome::Completed {
				summary: Some("Item 2 finished".into()),
				acp: None,
			},
		},
	)
	.await;
	let api_view_3 = read_plan_view(&fx.store, &fx.alice, fx.conductor_thread)
		.await
		.unwrap();
	assert_eq!(queue_progress_for(&api_view_3, "task-a"), (2, 0, 1));
	let s_api_after = api_cache.stats();
	assert_eq!(s_api_after.journal_delta_hits, 1);
	assert_eq!(s_api_after.journal_exact_hits, 5); // task-b hit exact
	assert_eq!(s_api_after.journal_full_rebuilds, 0);

	// Worker side (whose L1 only knew seq 6) reads now -> hits API's published seq 7 via Redis L2 without rebuild!
	let mut tx = worker_store.pool.begin(&fx.scope).await.unwrap();
	let worker_act_2 =
		activity_cached(&mut *tx, fx.conductor_thread, &fx.deployment, &worker_cache)
			.await
			.unwrap()
			.unwrap();
	tx.commit().await.unwrap();
	let s_worker_after = worker_cache.stats();
	assert_eq!(
		s_worker_after.journal_exact_hits, 2,
		"Worker reused API L2 seq 7 directly: {s_worker_after:?}"
	);
	assert_eq!(s_worker_after.journal_full_rebuilds, 2); // Unchanged!
	let w_task_a_2 = worker_act_2
		.tasks
		.iter()
		.find(|t| t.task == "task-a")
		.unwrap();
	assert_eq!(w_act_queue(w_task_a_2), Some((2, 0, 1)));

	// 4. Independent authority recheck on the receiving reader:
	let bob_before = read_plan_view(&fx.store, &fx.bob, fx.conductor_thread)
		.await
		.unwrap();
	assert!(bob_before["plan"]["entries"].get("task-a").is_some());
	assert!(bob_before["plan"]["entries"].get("task-b").is_some());
	assert_eq!(bob_before["results"].as_array().unwrap().len(), 1);

	// Revoke Bob's access to Subnode A only, while L1 & Redis L2 remain hot!
	let auth = Authorization {
		pool: fx.store.pool.clone(),
	};
	let restricted = serde_json::from_value(json!({
		"tenant": "acme",
		"subjects": {
			"alice": {"kind": "user"},
			"bob": {"kind": "user"}
		},
		"policies": [
			{
				"id": "alice-all",
				"effect": "allow",
				"subjects": {"ids": ["alice"]},
				"actions": ["*"],
				"resources": {"kinds": ["*"]}
			},
			{
				"id": "bob-conductor-and-b",
				"effect": "allow",
				"subjects": {"ids": ["bob"]},
				"actions": ["thread.read", "message.read"],
				"resources": {"kinds": ["thread", "message"], "ids": [fx.conductor_thread.to_string(), fx.subnode_b.to_string()]}
			},
			{
				"id": "bob-worker-task",
				"effect": "allow",
				"subjects": {"ids": ["bob"]},
				"actions": ["task.read"],
				"resources": {"kinds": ["task"], "ids": [fx.member_task_b.to_string()]}
			}
		]
	}))
	.unwrap();
	auth.replace("acme", 1, restricted, "revoke-subnode-a")
		.await
		.unwrap();

	let bob_after = read_plan_view(&fx.store, &fx.bob, fx.conductor_thread)
		.await
		.unwrap();
	assert!(
		bob_after["plan"]["entries"].get("task-a").is_none(),
		"Bob must lose task-a when policy is revoked even on warm cache: {bob_after}"
	);
	assert!(bob_after["cards"].get("task-a").is_none());
	assert!(
		bob_after["results"].as_array().unwrap().is_empty(),
		"Bob must lose task-a completion message ID"
	);
	assert!(bob_after["plan"]["entries"].get("task-b").is_some());

	// Alice (owner) still sees full view from cache.
	let alice_still = read_plan_view(&fx.store, &fx.alice, fx.conductor_thread)
		.await
		.unwrap();
	assert!(alice_still["plan"]["entries"].get("task-a").is_some());
}

#[rstest::rstest]
#[tokio::test]
async fn exact_hit_delta_replay_and_full_replay_produce_identical_plan_results(
	#[future] database: DatabaseFixture,
) {
	let cache_delta = Arc::new(JournalCache::in_memory_default());
	let fx = setup_plan_fixture(database.await, cache_delta.clone()).await;

	// Warm delta cache at committed seq 6.
	let _ = read_plan_view(&fx.store, &fx.alice, fx.conductor_thread)
		.await
		.unwrap();
	let before_rebuilds = cache_delta.stats().journal_full_rebuilds;

	// Advance subnode A with several events while Plan revision stays 1.
	for i in 4..=7 {
		append_committed(
			&fx.store,
			&fx.scope,
			&fx.stream_a,
			&format!("enq-{i}"),
			Change::Enqueued {
				queue: "items".into(),
				waiter: None,
				wave: Some(format!("w{i}")),
				items: vec![
					serde_json::from_value(
						json!({"item_id": format!("item-{i}"), "instruction": "Do"}),
					)
					.unwrap(),
				],
			},
		)
		.await;
	}

	// 1. Delta replay read (seq 6 -> 10)
	let delta_view = read_plan_view(&fx.store, &fx.alice, fx.conductor_thread)
		.await
		.unwrap();
	let s_delta = cache_delta.stats();
	assert_eq!(s_delta.journal_delta_hits, 1, "{s_delta:?}");
	assert_eq!(s_delta.journal_full_rebuilds, before_rebuilds);

	// 2. Exact hit read on same cache (seq 10 -> 10)
	let exact_view = read_plan_view(&fx.store, &fx.alice, fx.conductor_thread)
		.await
		.unwrap();
	let s_exact = cache_delta.stats();
	assert_eq!(s_exact.journal_exact_hits - s_delta.journal_exact_hits, 2);

	// 3. Fresh cold cache full replay (0 -> 10)
	let cold_cache = Arc::new(JournalCache::in_memory_default());
	let cold_store = fx.store.clone().with_journal_cache(cold_cache.clone());
	let full_view = read_plan_view(&cold_store, &fx.alice, fx.conductor_thread)
		.await
		.unwrap();
	assert_eq!(cold_cache.stats().journal_full_rebuilds, 2);

	assert_eq!(queue_progress_for(&full_view, "task-a"), (1, 1, 5));
	let norm_delta = normalized_plan_projection(delta_view);
	let norm_exact = normalized_plan_projection(exact_view);
	let norm_full = normalized_plan_projection(full_view);
	assert_eq!(norm_delta, norm_exact);
	assert_eq!(norm_exact, norm_full);
}

#[rstest::rstest]
#[tokio::test]
async fn anomalies_late_write_cache_ahead_gap_and_restored_history_are_handled_safely(
	#[future] database: DatabaseFixture,
) {
	let cache = Arc::new(JournalCache::in_memory_default());
	let fx = setup_plan_fixture(database.await, cache.clone()).await;

	// Fetch target identity for subnode_a and warm seq 6.
	let mut tx = fx.store.pool.begin(&fx.scope).await.unwrap();
	let target_6 = super::journal::fetch_targets(&mut *tx, &fx.deployment, &[fx.subnode_a])
		.await
		.unwrap()
		.remove(&fx.subnode_a)
		.unwrap();
	assert_eq!(
		target_6.committed_sequence, 6,
		"head target must see 6 committed events"
	);
	let saved_6 = super::journal::read_cached(&mut *tx, fx.subnode_a, &fx.deployment, &cache)
		.await
		.unwrap()
		.unwrap();
	tx.commit().await.unwrap();
	assert_eq!(saved_6.state.sequence, 6);

	// A v3 reader can leave a valid anchor but different Pass semantics.
	// Seed two independent cold readers so the exact rebuild cannot warm the delta case.
	let id = &target_6.identity;
	let generation = cache.history_generation();
	let mut legacy: CachedSubnodeJournal = cache
		.inspect_raw(&journal_versioned_key(
			id,
			generation,
			SUBNODE_JOURNAL_FORMAT_VERSION,
			6,
		))
		.await
		.unwrap();
	legacy.format_version = 3;
	let pointer = LatestJournalPointer {
		identity: id.clone(),
		history_generation: generation,
		format_version: 3,
		sequence: 6,
	};
	let old_exact = JournalCache::in_memory_default();
	let old_delta = JournalCache::in_memory_default();
	for reader in [&old_exact, &old_delta] {
		reader
			.seed_raw(&journal_versioned_key(id, generation, 3, 6), &legacy)
			.await;
		reader
			.seed_raw(&journal_latest_key(id, generation, 3), &pointer)
			.await;
	}
	let mut tx = fx.store.pool.begin(&fx.scope).await.unwrap();
	let upgraded = super::journal::read_cached(&mut *tx, fx.subnode_a, &fx.deployment, &old_exact)
		.await
		.unwrap()
		.unwrap();
	tx.commit().await.unwrap();
	assert_eq!(upgraded.state.sequence, 6);
	assert_eq!(old_exact.stats().journal_full_rebuilds, 1);
	assert_eq!(old_exact.stats().journal_exact_hits, 0);

	// A. Late older write (seq 3 after seq 6) MUST NOT overwrite latest=6.
	let mut seq3_state = saved_6.state.clone();
	seq3_state.sequence = 3;
	let seq3_entry = CachedSubnodeJournal {
		identity: target_6.identity.clone(),
		history_generation: cache.history_generation(),
		format_version: SUBNODE_JOURNAL_FORMAT_VERSION,
		sequence: 3,
		head_dedup_key: "enq-a-2".into(),
		head_event_digest: "dummy".into(),
		management_subnode: None,
		state: seq3_state,
	};
	cache.publish_journal_state(&seq3_entry).await;
	assert!(cache.stats().journal_late_writes_skipped >= 1);
	let latest_key = journal_latest_key(
		&target_6.identity,
		cache.history_generation(),
		SUBNODE_JOURNAL_FORMAT_VERSION,
	);
	let latest_ptr: LatestJournalPointer = cache.inspect_raw(&latest_key).await.unwrap();
	assert_eq!(latest_ptr.sequence, 6);

	// B. Cache ahead of DB (seed seq 99 while DB committed is 6) -> discarded & rebuilt from PG.
	let cache_ahead = Arc::new(JournalCache::in_memory_default());
	let mut ahead_state = saved_6.state.clone();
	ahead_state.sequence = 99;
	let ahead_entry = CachedSubnodeJournal {
		identity: target_6.identity.clone(),
		history_generation: cache_ahead.history_generation(),
		format_version: SUBNODE_JOURNAL_FORMAT_VERSION,
		sequence: 99,
		head_dedup_key: "future".into(),
		head_event_digest: "future-digest".into(),
		management_subnode: None,
		state: ahead_state,
	};
	cache_ahead.publish_journal_state(&ahead_entry).await;
	let mut tx = fx.store.pool.begin(&fx.scope).await.unwrap();
	let rebuilt = super::journal::read_cached(&mut *tx, fx.subnode_a, &fx.deployment, &cache_ahead)
		.await
		.unwrap()
		.unwrap();
	tx.commit().await.unwrap();
	assert_eq!(rebuilt.state.sequence, 6);
	assert!(cache_ahead.stats().journal_anomalies_discarded >= 1);
	assert_eq!(cache_ahead.stats().journal_full_rebuilds, 1);

	// C. Uncertain delta anchor (tampered cached digest before advance 6 -> 7) -> candidate discarded, rebuilt from PG.
	append_committed(
		&fx.store,
		&fx.scope,
		&fx.stream_a,
		"enq-a-7",
		Change::Enqueued {
			queue: "items".into(),
			waiter: None,
			wave: Some("w7".into()),
			items: vec![
				serde_json::from_value(json!({"item_id": "item-7", "instruction": "Do"})).unwrap(),
			],
		},
	)
	.await;
	let mut tx = fx.store.pool.begin(&fx.scope).await.unwrap();
	let upgraded = super::journal::read_cached(&mut *tx, fx.subnode_a, &fx.deployment, &old_delta)
		.await
		.unwrap()
		.unwrap();
	tx.commit().await.unwrap();
	assert_eq!(upgraded.state.sequence, 7);
	assert_eq!(old_delta.stats().journal_full_rebuilds, 1);
	assert_eq!(old_delta.stats().journal_delta_hits, 0);
	let retained: LatestJournalPointer = old_delta
		.inspect_raw(&journal_latest_key(id, generation, 3))
		.await
		.unwrap();
	assert_eq!(
		retained.sequence, 6,
		"rolling upgrade must leave v3 readers isolated"
	);

	let bad_anchor_cache = Arc::new(JournalCache::in_memory_default());
	let bad_anchor = CachedSubnodeJournal {
		identity: target_6.identity.clone(),
		history_generation: bad_anchor_cache.history_generation(),
		format_version: SUBNODE_JOURNAL_FORMAT_VERSION,
		sequence: 6,
		head_dedup_key: target_6.head_dedup_key.clone().unwrap(),
		head_event_digest: "tampered-digest".into(),
		management_subnode: None,
		state: saved_6.state.clone(),
	};
	bad_anchor_cache.publish_journal_state(&bad_anchor).await;
	let mut tx = fx.store.pool.begin(&fx.scope).await.unwrap();
	let recovered =
		super::journal::read_cached(&mut *tx, fx.subnode_a, &fx.deployment, &bad_anchor_cache)
			.await
			.unwrap()
			.unwrap();
	tx.commit().await.unwrap();
	assert_eq!(recovered.state.sequence, 7);
	assert!(bad_anchor_cache.stats().journal_anomalies_discarded >= 1);
	assert_eq!(bad_anchor_cache.stats().journal_full_rebuilds, 1);

	// D. Restored DB history reusing sequence numbers 5..7 with new dedup keys:
	sqlx::query("DELETE FROM subnode_journal_events WHERE subnode = $1 AND sequence >= 5")
		.bind(fx.subnode_a)
		.execute(fx.store.pool.fixture_driver())
		.await
		.unwrap();
	for s in 5..=7 {
		append_committed(
			&fx.store,
			&fx.scope,
			&fx.stream_a,
			&format!("restored-{s}"),
			Change::Enqueued {
				queue: "items".into(),
				waiter: None,
				wave: Some(format!("restored-w{s}")),
				items: vec![
					serde_json::from_value(
						json!({"item_id": format!("restored-item-{s}"), "instruction": "Restored"}),
					)
					.unwrap(),
				],
			},
		)
		.await;
	}
	// Same generation=1 sees seq=7 in cache with old head_dedup_key != "restored-7" -> discards & rebuilds!
	let mut tx = fx.store.pool.begin(&fx.scope).await.unwrap();
	let restored_same_gen =
		super::journal::read_cached(&mut *tx, fx.subnode_a, &fx.deployment, &bad_anchor_cache)
			.await
			.unwrap()
			.unwrap();
	assert!(
		restored_same_gen.state.queues["items"]
			.state
			.items
			.contains_key("restored-item-7")
	);
	assert!(bad_anchor_cache.stats().journal_anomalies_discarded >= 2);
	let before_gen2_rebuilds = bad_anchor_cache.stats().journal_full_rebuilds;
	// Bumped history_generation=2 isolates key namespace completely (with_history_generation shares stats handle).
	let gen2_cache = bad_anchor_cache.with_history_generation(2);
	let restored_gen2 =
		super::journal::read_cached(&mut *tx, fx.subnode_a, &fx.deployment, &gen2_cache)
			.await
			.unwrap()
			.unwrap();
	assert!(
		restored_gen2.state.queues["items"]
			.state
			.items
			.contains_key("restored-item-7")
	);
	assert_eq!(
		gen2_cache.stats().journal_full_rebuilds,
		before_gen2_rebuilds + 1
	);
	tx.commit().await.unwrap();

	// E. Actual PG sequence gap (delete middle sequence 3 while cache is cold) -> fails closed!
	sqlx::query("DELETE FROM subnode_journal_events WHERE subnode = $1 AND sequence = 3")
		.bind(fx.subnode_a)
		.execute(fx.store.pool.fixture_driver())
		.await
		.unwrap();
	let gap_cache = Arc::new(JournalCache::in_memory_default());
	let gap_store = fx.store.clone().with_journal_cache(gap_cache.clone());
	let err = read_plan_view(&gap_store, &fx.alice, fx.conductor_thread)
		.await
		.expect_err("PG delta gap must fail closed");
	assert!(!err.to_string().is_empty());
}

#[rstest::rstest]
#[tokio::test]
async fn rolled_back_staged_and_direct_appends_stay_isolated_and_never_pollute_cache(
	#[future] database: DatabaseFixture,
) {
	let (_redis_container, redis_url) = start_redis().await;
	let cache = Arc::new(
		JournalCache::with_redis(&redis_url, Some(Duration::from_secs(300)), 1)
			.await
			.unwrap(),
	);
	let fx = setup_plan_fixture(database.await, cache.clone()).await;

	// Warm committed seq 6 into L1 and Redis L2.
	let baseline = read_plan_view(&fx.store, &fx.alice, fx.conductor_thread)
		.await
		.unwrap();
	assert_eq!(queue_progress_for(&baseline, "task-a"), (1, 1, 1));
	let mut tx_t = fx.store.pool.begin(&fx.scope).await.unwrap();
	let target_6 = super::journal::fetch_targets(&mut *tx_t, &fx.deployment, &[fx.subnode_a])
		.await
		.unwrap()
		.remove(&fx.subnode_a)
		.unwrap();
	tx_t.commit().await.unwrap();

	// Start tx1: append an uncommitted DB row (seq 7), THEN enter batch::scope and append a staged event (seq 8).
	let mut tx1 = fx.store.pool.begin(&fx.scope).await.unwrap();
	tx1.savepoint("private_append").await.unwrap();
	let direct_cmd = JournalCommand {
		expected_sequence: 6,
		sender_task: None,
		trace_id: fx.stream_a.card,
		cause: None,
		at: Utc::now(),
		dedup_key: "uncommitted-direct".into(),
		change: Change::Enqueued {
			queue: "items".into(),
			waiter: None,
			wave: Some("w-direct".into()),
			items: vec![
				serde_json::from_value(
					json!({"item_id": "item-direct", "instruction": "Uncommitted"}),
				)
				.unwrap(),
			],
		},
	};
	fx.stream_a
		.append(&mut *tx1, direct_cmd, None)
		.await
		.unwrap();

	// RELEASE leaves the child write private until the outer commit.
	tx1.release_savepoint("private_append").await.unwrap();
	subnode_journal::batch::scope(async {
		subnode_journal::batch::begin(&mut *tx1).await.unwrap();
		let staged_cmd = JournalCommand {
			expected_sequence: 7,
			sender_task: None,
			trace_id: fx.stream_a.card,
			cause: None,
			at: Utc::now(),
			dedup_key: "staged-in-tx".into(),
			change: Change::Enqueued {
				queue: "items".into(),
				waiter: None,
				wave: Some("w-staged".into()),
				items: vec![
					serde_json::from_value(
						json!({"item_id": "item-staged", "instruction": "Staged"}),
					)
					.unwrap(),
				],
			},
		};
		fx.stream_a
			.append(&mut *tx1, staged_cmd, None)
			.await
			.unwrap();

		// Inside tx1: read_cached sees overlay (seq 8, both item-direct and item-staged),
		// WITHOUT publishing seq 7/8 into L1 or Redis L2!
		let in_tx = super::journal::read_cached(&mut *tx1, fx.subnode_a, &fx.deployment, &cache)
			.await
			.unwrap()
			.unwrap();
		assert_eq!(in_tx.state.sequence, 8);
		assert!(
			in_tx.state.queues["items"]
				.state
				.items
				.contains_key("item-direct")
		);
		assert!(
			in_tx.state.queues["items"]
				.state
				.items
				.contains_key("item-staged")
		);
	})
	.await;

	let latest_key = journal_latest_key(
		&target_6.identity,
		cache.history_generation(),
		SUBNODE_JOURNAL_FORMAT_VERSION,
	);
	let latest: LatestJournalPointer = cache.inspect_raw(&latest_key).await.unwrap();
	assert_eq!(
		latest.sequence, 6,
		"cache latest must stay at committed seq 6"
	);
	let seq8_key = journal_versioned_key(
		&target_6.identity,
		cache.history_generation(),
		SUBNODE_JOURNAL_FORMAT_VERSION,
		8,
	);
	assert!(
		cache
			.inspect_raw::<CachedSubnodeJournal>(&seq8_key)
			.await
			.is_none(),
		"uncommitted seq 8 must not be written to cache"
	);

	// Concurrent reader (fresh reader sharing Redis L2) sees committed seq 6 only.
	let other_cache = Arc::new(
		JournalCache::with_redis(&redis_url, Some(Duration::from_secs(300)), 1)
			.await
			.unwrap(),
	);
	let other_store = fx.store.clone().with_journal_cache(other_cache.clone());
	let concurrent = read_plan_view(&other_store, &fx.alice, fx.conductor_thread)
		.await
		.unwrap();
	assert_eq!(queue_progress_for(&concurrent, "task-a"), (1, 1, 1));

	// Roll back tx1 and verify cache + DB remain clean at committed seq 6.
	tx1.rollback().await.unwrap();
	let after_rb = read_plan_view(&other_store, &fx.alice, fx.conductor_thread)
		.await
		.unwrap();
	assert_eq!(queue_progress_for(&after_rb, "task-a"), (1, 1, 1));
}

#[rstest::rstest]
#[tokio::test]
async fn redis_outage_falls_back_to_pg_and_pg_outage_fails_closed(
	#[future] database: DatabaseFixture,
) {
	// 1. Injected L2 fault on both get and set still succeeds via PostgreSQL.
	let faulty = Arc::new(JournalCache::with_custom_l2(
		Arc::new(FaultyL2::always_failing()),
		Some(Duration::from_secs(60)),
		1,
	));
	let fx = setup_plan_fixture(database.await, faulty.clone()).await;
	let view_faulty = read_plan_view(&fx.store, &fx.alice, fx.conductor_thread)
		.await
		.unwrap();
	assert_eq!(queue_progress_for(&view_faulty, "task-a"), (1, 1, 1));
	assert!(
		faulty.stats().cache_errors_fallback >= 1,
		"expected recorded L2 error fallback"
	);

	// 2. Real Redis outage (stopped container) with cold L1 falls back to PostgreSQL cleanly.
	let (container2, url2) = start_redis().await;
	let connected_hybrid = Arc::new(
		JournalCache::with_redis(&url2, Some(Duration::from_secs(300)), 1)
			.await
			.unwrap(),
	);
	container2.stop().await.expect("stop redis container");
	let outage_store = fx
		.store
		.clone()
		.with_journal_cache(connected_hybrid.clone());
	let view_outage = read_plan_view(&outage_store, &fx.alice, fx.conductor_thread)
		.await
		.unwrap();
	assert_eq!(queue_progress_for(&view_outage, "task-a"), (1, 1, 1));
	assert!(
		connected_hybrid.stats().cache_errors_fallback >= 1,
		"stopping Redis must trigger PG fallback metric"
	);

	// 3. PostgreSQL failure MUST fail closed even when L1 memory cache is warm with exact seq!
	let warm_in_mem = Arc::new(JournalCache::in_memory_default());
	let warm_store = fx.store.clone().with_journal_cache(warm_in_mem.clone());
	let _ = read_plan_view(&warm_store, &fx.alice, fx.conductor_thread)
		.await
		.unwrap();
	let closed_pg = sqlx::postgres::PgPoolOptions::new()
		.connect_lazy("postgres://127.0.0.1:1/unused")
		.unwrap();
	closed_pg.close().await;
	let mut broken_store = warm_store;
	broken_store.pool =
		crate::database::native::Pool::from(closed_pg).with_journal_cache(warm_in_mem.clone());
	broken_store.control_pool = broken_store.pool.clone();

	let err = read_plan_view(&broken_store, &fx.alice, fx.conductor_thread)
		.await
		.expect_err("PG outage must NOT serve cached Task Plan progress");
	assert!(!err.to_string().is_empty());
}

#[rstest::rstest]
#[tokio::test]
async fn binding_snapshot_cache_reuses_and_verifies_run_tenant_node_thread(
	#[future] database: DatabaseFixture,
) {
	let (_redis_container, redis_url) = start_redis().await;
	let cache1 = Arc::new(
		JournalCache::with_redis(&redis_url, Some(Duration::from_secs(300)), 1)
			.await
			.unwrap(),
	);
	let cache2 = Arc::new(
		JournalCache::with_redis(&redis_url, Some(Duration::from_secs(300)), 1)
			.await
			.unwrap(),
	);
	let fx = setup_plan_fixture(database.await, cache1.clone()).await;

	let task_id = fx
		.store
		.create_task(
			&fx.scope,
			fx.subnode_a,
			&aidash_domain::NewTask {
				task_model: None,
				title: "Binding test task".into(),
				description: "Binding test".into(),
				goal: None,
				requirements: json!({}),
				dependencies: vec![],
				parent_id: None,
			},
			"alice",
			None,
		)
		.await
		.unwrap()
		.id;
	let run_id = Uuid::new_v4();
	let snapshot_struct = BindingSnapshot {
		task_model: None,
		schema_version: 1,
		agent: aidash_domain::registry::bindings::QualifiedRef {
			registry_deployment: fx.deployment.clone(),
			id: "research".into(),
			version: "1.0.0".into(),
		},
		remote: false,
		bindings: vec![],
		definitions: vec![],
		agent_plugins: vec![],
	};
	let snapshot_json = serde_json::to_value(&snapshot_struct).unwrap();
	let context_json = json!({
		"binding_snapshot": snapshot_json
	});
	let mut tx_seed = fx.store.pool.begin(&fx.scope).await.unwrap();
	crate::database::lock_order::execute_fresh_row(
		&mut *tx_seed,
		crate::database::lock_order::LockResource::TaskExecutions,
		crate::database::lock_order::LockKey::Uuid(run_id),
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
						"context",
						"pending",
						"revision",
					]
					.map(Alias::new),
				)
				.values_panic([
					Expr::value(run_id),
					Expr::value("acme"),
					Expr::value(task_id),
					Expr::value(fx.subnode_a),
					Expr::value(fx.node.clone()),
					Expr::value(fx.deployment.clone()),
					Expr::value("research"),
					Expr::value("1.0.0"),
					Expr::value("TOOL_CALL"),
					Expr::value(context_json.clone()),
					Expr::value(json!({})),
					Expr::value(1),
				]);
		},
	)
	.await
	.unwrap();
	tx_seed.commit().await.unwrap();

	// First read misses and publishes to L1 + Redis L2.
	let mut tx = fx.store.pool.begin(&fx.scope).await.unwrap();
	let got1 = RunModel::cached_binding_snapshot_in(
		&mut *tx,
		&cache1,
		&fx.deployment,
		run_id,
		"acme",
		Some(&fx.node),
		Some(fx.subnode_a),
	)
	.await
	.unwrap()
	.expect("binding snapshot present");
	assert_eq!(got1, snapshot_json);
	assert_eq!(cache1.stats().binding_misses, 1);

	// Second cache instance hits Redis L2 after PG verification passes.
	let got2 = RunModel::cached_binding_snapshot_in(
		&mut *tx,
		&cache2,
		&fx.deployment,
		run_id,
		"acme",
		Some(&fx.node),
		Some(fx.subnode_a),
	)
	.await
	.unwrap()
	.expect("cache2 hits L2");
	assert_eq!(got2, snapshot_json);
	assert_eq!(cache2.stats().binding_hits, 1);

	// Tenant / Node / Thread mismatch MUST reject even with hot cache!
	assert!(
		RunModel::cached_binding_snapshot_in(
			&mut *tx,
			&cache1,
			&fx.deployment,
			run_id,
			"other-tenant",
			Some(&fx.node),
			Some(fx.subnode_a),
		)
		.await
		.unwrap()
		.is_none()
	);
	assert!(
		RunModel::cached_binding_snapshot_in(
			&mut *tx,
			&cache1,
			&fx.deployment,
			run_id,
			"acme",
			Some("wrong-node"),
			Some(fx.subnode_a),
		)
		.await
		.unwrap()
		.is_none()
	);
	assert!(
		RunModel::cached_binding_snapshot_in(
			&mut *tx,
			&cache1,
			&fx.deployment,
			run_id,
			"acme",
			Some(&fx.node),
			Some(fx.subnode_b),
		)
		.await
		.unwrap()
		.is_none()
	);
	tx.commit().await.unwrap();

	// Also test UseGuard::binding_snapshot using Access.
	let store2 = fx.store.clone().with_journal_cache(cache2.clone());
	let mut access = Access::begin(&store2, &fx.alice).await.unwrap();
	let run_meta: RunMetadata =
		sqlx::query_scalar("SELECT to_jsonb(te.*) FROM task_executions te WHERE id = $1")
			.bind(run_id)
			.fetch_one(fx.store.pool.fixture_driver())
			.await
			.map(|v: Value| serde_json::from_value(v).unwrap())
			.unwrap();
	let mut guard = UseGuard {
		access: &mut access,
	};
	let snap = guard.binding_snapshot(&run_meta).await.unwrap();
	assert_eq!(snap.schema_version, 1);
	access.finish(Ok(())).await.unwrap();

	// Uncommitted Run in rolled-back tx must NOT be cached!
	let uncomm_task_id = fx
		.store
		.create_task(
			&fx.scope,
			fx.subnode_a,
			&aidash_domain::NewTask {
				task_model: None,
				title: "Uncommitted binding task".into(),
				description: "Uncommitted binding test".into(),
				goal: None,
				requirements: json!({}),
				dependencies: vec![],
				parent_id: None,
			},
			"alice",
			None,
		)
		.await
		.unwrap()
		.id;
	let uncomm_run = Uuid::new_v4();
	let mut tx_uncomm = fx.store.pool.begin(&fx.scope).await.unwrap();
	tx_uncomm.savepoint("private_run").await.unwrap();
	crate::database::lock_order::execute_fresh_row(
		&mut *tx_uncomm,
		crate::database::lock_order::LockResource::TaskExecutions,
		crate::database::lock_order::LockKey::Uuid(uncomm_run),
		None,
		|insert| {
			insert
				.columns([
					Alias::new("id"),
					Alias::new("tenant"),
					Alias::new("task_id"),
					Alias::new("thread_id"),
					Alias::new("node"),
					Alias::new("home_node"),
					Alias::new("agent_id"),
					Alias::new("agent_version"),
					Alias::new("phase"),
					Alias::new("context"),
					Alias::new("pending"),
					Alias::new("revision"),
				])
				.values_panic([
					Expr::value(uncomm_run),
					Expr::value("acme"),
					Expr::value(uncomm_task_id),
					Expr::value(fx.subnode_a),
					Expr::value(fx.node.clone()),
					Expr::value(fx.deployment.clone()),
					Expr::value("research"),
					Expr::value("1.0.0"),
					Expr::value("TOOL_CALL"),
					Expr::value(context_json.clone()),
					Expr::value(json!({})),
					Expr::value(1),
				]);
		},
	)
	.await
	.unwrap();
	let found_in_tx = RunModel::cached_binding_snapshot_in(
		&mut *tx_uncomm,
		&cache1,
		&fx.deployment,
		uncomm_run,
		"acme",
		Some(&fx.node),
		Some(fx.subnode_a),
	)
	.await
	.unwrap();
	assert_eq!(found_in_tx, Some(snapshot_json.clone()));
	let bs_key = binding_snapshot_key(
		&BindingIdentity {
			deployment: fx.deployment.clone(),
			placement: super::journal::fetch_targets(
				&mut *tx_uncomm,
				&fx.deployment,
				&[fx.subnode_a],
			)
			.await
			.unwrap()[&fx.subnode_a]
				.identity
				.placement
				.clone(),
			tenant: "acme".into(),
			node: fx.node.clone(),
			thread_id: fx.subnode_a,
			run_id: uncomm_run,
		},
		cache1.history_generation(),
		BINDING_SNAPSHOT_FORMAT_VERSION,
	);
	assert!(
		cache1.inspect_raw::<Value>(&bs_key).await.is_none(),
		"uncommitted run snapshot must never be published to cache"
	);
	tx_uncomm
		.rollback_to_savepoint("private_run")
		.await
		.unwrap();
	tx_uncomm.commit().await.unwrap();

	// Deleting committed Run from PG invalidates reuse even while L1 & Redis L2 remain warm.
	let mut tx_del = fx.store.pool.begin(&fx.scope).await.unwrap();
	crate::database::lock_order::execute_delete_for(
		&mut *tx_del,
		crate::database::lock_order::LockResource::TaskExecutions,
		vec![crate::database::lock_order::LockKey::Uuid(run_id)],
		true,
		|delete| {
			delete.and_where(Expr::col("id").eq(Expr::value(run_id)));
		},
	)
	.await
	.unwrap();
	tx_del.commit().await.unwrap();
	let mut tx_after = fx.store.pool.begin(&fx.scope).await.unwrap();
	assert!(
		RunModel::cached_binding_snapshot_in(
			&mut *tx_after,
			&cache1,
			&fx.deployment,
			run_id,
			"acme",
			Some(&fx.node),
			Some(fx.subnode_a),
		)
		.await
		.unwrap()
		.is_none(),
		"deleted Run must be rejected even with warm L1+L2"
	);
	tx_after.commit().await.unwrap();
}

#[rstest::rstest]
#[case(false, false, "context_unreducible")]
#[case(true, false, "context_unreducible")]
#[case(false, true, "external_agent_allowance")]
#[case(true, true, "external_agent_allowance")]
#[tokio::test]
async fn task_plan_reads_open_interventions_even_on_a_warm_journal(
	#[future] database: DatabaseFixture,
	#[case] queued: bool,
	#[case] allowance: bool,
	#[case] expected: &str,
) {
	let fx = setup_plan_fixture(database.await, Arc::new(JournalCache::in_memory_default())).await;
	let (entry, thread, task) = if queued {
		(
			"task-a",
			fx.subnode_a,
			create_member_task(&fx.store, &fx.scope, fx.subnode_a, "Queue participant").await,
		)
	} else {
		("task-b", fx.subnode_b, fx.member_task_b)
	};
	let id = Uuid::new_v4();
	let owner = Uuid::new_v4();
	let pool = fx.store.pool.fixture_driver();
	let pending = json!({"state_version":1,"data":json!(aidash_domain::RunState::default())["data"],"recovery":aidash_domain::RecoveryState::default()});
	{
		let mut tx = fx
			.store
			.pool
			.begin(&aidash_application::tenancy::TEST_FIXTURE)
			.await
			.unwrap();
		crate::database::lock_order::execute_fresh_row(
			tx.as_mut(),
			crate::database::lock_order::LockResource::TaskExecutions,
			crate::database::lock_order::LockKey::Uuid(id),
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
							"context",
							"pending",
							"revision",
							"lease_owner",
							"ledger_worker_ready",
						]
						.map(reinhardt::query::Alias::new),
					)
					.values_panic([
						reinhardt::query::Expr::value(id),
						reinhardt::query::Expr::value("acme"),
						reinhardt::query::Expr::value(task),
						reinhardt::query::Expr::value(thread),
						reinhardt::query::Expr::value(fx.node.as_str()),
						reinhardt::query::Expr::value(format!("{}/{}", fx.deployment, fx.node)),
						reinhardt::query::Expr::value("worker"),
						reinhardt::query::Expr::value("1.0.0"),
						reinhardt::query::Expr::value("READY"),
						reinhardt::query::Expr::value(json!(crate::context::Context::default())),
						reinhardt::query::Expr::value(pending),
						reinhardt::query::Expr::value(1_i64),
						reinhardt::query::Expr::value(owner),
						reinhardt::query::Expr::value(true),
					]);
			},
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
	}
	sqlx::query(
		"INSERT INTO run_leases (tenant,run_id,owner,until) VALUES ('acme',$1,$2,now()+interval '5 min')",
	)
	.bind(id)
	.bind(owner)
	.execute(pool)
	.await
	.unwrap();
	let stream = Stream {
		tenant: "acme".into(),
		node: fx.node.clone(),
		card: thread,
		subnode: thread,
	};
	let change = if queued {
		let mut tx = fx.store.pool.begin(&fx.scope).await.unwrap();
		let team = super::journal::read(&mut *tx, thread)
			.await
			.unwrap()
			.unwrap();
		let attempt = team.state.queues["items"].state.items["item-2"].attempts;
		tx.commit().await.unwrap();
		Change::ItemParticipantBound {
			queue: "items".into(),
			item: "item-2".into(),
			attempt,
			participant: "worker".into(),
			task,
			run: Some(id),
			external_agent: None,
		}
	} else {
		Change::RunBound {
			participant: "worker".into(),
			run: id,
		}
	};
	append_committed(&fx.store, &fx.scope, &stream, "bind-participant", change).await;
	let before = read_plan_view(&fx.store, &fx.alice, fx.conductor_thread)
		.await
		.unwrap();
	assert!(
		before["plan"]["entries"][entry]["members"]
			.as_array()
			.unwrap()
			.iter()
			.all(|m| m["intervention"].is_null())
	);
	let mut run =
		crate::database::test_root(async |outside| fx.store.run(outside, &fx.scope, id).await)
			.await
			.unwrap();
	if allowance {
		run.state = aidash_domain::RunState::Waiting(Box::new(
			aidash_domain::WaitingState::ExternalAgentAllowance {
				resets_at: None,
				resume: Default::default(),
			},
		));
		fx.store
			.save_run(
				&fx.scope,
				&run,
				owner,
				aidash_domain::run_state::RunEventKind::WaitingForExternalAgentAllowance,
			)
			.await
			.unwrap();
	} else {
		fx.store
			.pause_for_context_execution(
				&run,
				owner,
				aidash_domain::context::recovery::Failure::ContextUnreducible,
			)
			.await
			.unwrap();
	}
	let after = read_plan_view(&fx.store, &fx.alice, fx.conductor_thread)
		.await
		.unwrap();
	if queued {
		assert_eq!(
			queue_progress_for(&after, entry),
			(1, 1, 1),
			"paused Attempts retain the slot"
		);
	}
	let participant = after["plan"]["entries"][entry]["members"]
		.as_array()
		.unwrap()
		.iter()
		.find(|m| m["task_id"] == json!(task))
		.expect("visible participant");
	let intervention = &participant["intervention"];
	assert_eq!(intervention["kind"], expected, "{after}");
	assert_eq!(intervention.as_object().unwrap().len(), 5);
	assert!(intervention.get("detail").is_none());
}
