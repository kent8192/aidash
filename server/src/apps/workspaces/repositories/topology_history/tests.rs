use super::*;
use crate::database::fixture::AccessFixture as _;
use crate::database::fixture::PoolFixture as _;
use crate::database::test_root;
use crate::{
	apps::{
		execution::test_database::{DatabaseFixture, DatabaseFuture, database},
		workspaces::models::Message as MessageRecord,
	},
	authorization::{Authorization, identity::SubjectIdentity},
	database::native,
	store::{Store, ThreadInsert},
};
use aidash_domain::{
	NewTask, Task, Thread,
	capacity::DeploymentCapacity,
	deliverable::{Completion, Deliverable},
	goal::TaskOutcome,
	nodes::{DeploymentId, NodeName},
	topology::work_queue::{
		AcpItemMetadata, FileDigest, ManifestEntry, QueueEvent, QueueItemStatus, QueueParticipant,
		WorkQueueSummary, delivery::DeliveryView,
	},
};
use chrono::{Duration, Utc};
use reinhardt::query::{
	Alias, Expr, ExprTrait, IntoValue, Order, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use rstest::rstest;
use serde_json::json;
use uuid::Uuid;

async fn setup_store_and_users(
	database: &DatabaseFixture,
	tenant: &str,
) -> (
	aidash_application::tenancy::TenancyScope,
	Store,
	Authorization,
	SubjectIdentity,
	SubjectIdentity,
) {
	let tenancy = database.tenant(tenant).await;
	let pool = database.pool().await;
	let deployment = DeploymentId::parse("aidash://replay-queues-test").unwrap();
	let store = Store::from_pool(pool.fixture_driver().clone(), deployment)
		.await
		.unwrap();
	let authorization = Authorization { pool };
	let bundle = serde_json::from_value(json!({
		"tenant": tenant,
		"subjects": {
			"alice": {"kind": "user"},
			"bob": {"kind": "user"}
		},
		"policies": [{
			"id": "all",
			"effect": "allow",
			"subjects": {"any": true},
			"actions": ["*"],
			"resources": {"kinds": ["*"]}
		}]
	}))
	.unwrap();
	authorization
		.replace(tenant, 0, bundle, "fixture")
		.await
		.unwrap();
	let alice_cred = test_root(async |outside| {
		authorization
			.issue_credential(outside, tenant, "alice", 3600, "fixture")
			.await
	})
	.await
	.unwrap();
	let bob_cred = test_root(async |outside| {
		authorization
			.issue_credential(outside, tenant, "bob", 3600, "fixture")
			.await
	})
	.await
	.unwrap();
	let alice = SubjectIdentity {
		http_session: None,
		credential_id: alice_cred.credential.id,
		tenant: tenant.into(),
		subject: "alice".into(),
	};
	let bob = SubjectIdentity {
		http_session: None,
		credential_id: bob_cred.credential.id,
		tenant: tenant.into(),
		subject: "bob".into(),
	};
	(tenancy, store, authorization, alice, bob)
}

/// Create an unsealed Card Thread and register its Replay ownership row.
async fn create_card(
	store: &Store,
	tx: &mut crate::database::native::Transaction,
	tenant: &str,
	node: &NodeName,
	title: &str,
	owner: &str,
) -> Thread {
	let scratch_space_id: Uuid = native::query_scalar(
		&Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("scratch_spaces"))
			.and_where(Expr::col("tenant").eq(tenant))
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut **tx)
	.await
	.unwrap();

	let card = store
		.create_thread_in(
			tx,
			ThreadInsert {
				card_thread_id: None,
				id: Uuid::new_v4(),
				tenant,
				node,
				title,
				scratch_space_id,
				created_by: owner,
				completion_review: None,
			},
		)
		.await
		.unwrap();
	store
		.record_thread_tenant_in(tx, card.id, tenant, owner)
		.await
		.unwrap();
	card
}

/// Create a Task inside `thread_id` using standard fixture defaults.
async fn create_task(
	store: &Store,
	tx: &mut crate::database::native::Transaction,
	thread_id: Uuid,
	title: &str,
	description: &str,
	parent_id: Option<Uuid>,
	owner: &str,
) -> Task {
	store
		.create_task_in(
			tx,
			thread_id,
			&NewTask {
				task_model: None,
				title: title.into(),
				description: description.into(),
				goal: None,
				requirements: json!({}),
				dependencies: vec![],
				parent_id,
			},
			owner,
			None,
		)
		.await
		.unwrap()
}

/// Seal a conducted Card after inserting its Root Task so Node members can read it.
async fn seal_conducted(tx: &mut dyn reinhardt::db::backends::TransactionExecutor, card_id: Uuid) {
	crate::database::lock_order::execute_update_for_mode(
		tx,
		crate::database::lock_order::LockResource::Threads,
		vec![crate::database::lock_order::LockKey::Uuid(card_id)],
		crate::database::lock_order::LockMode::Update,
		true,
		|update| {
			update
				.value(Alias::new("conducted"), true)
				.value(Alias::new("node_readable"), true)
				.and_where(Expr::col("id").eq(Expr::value(card_id)));
		},
	)
	.await
	.unwrap();
}

/// Create a conducted Card with its sole Root Task already inserted and sealed.
async fn create_conducted_card(
	store: &Store,
	tx: &mut crate::database::native::Transaction,
	tenant: &str,
	node: &NodeName,
	title: &str,
	root_description: &str,
	owner: &str,
) -> (Thread, Task) {
	let card = create_card(store, tx, tenant, node, title, owner).await;
	let root_task = create_task(
		store,
		tx,
		card.id,
		"Conductor",
		root_description,
		None,
		owner,
	)
	.await;
	seal_conducted(&mut **tx, card.id).await;
	(card, root_task)
}

#[rstest]
#[case::legacy(false)]
#[case::staged(true)]
#[tokio::test]
async fn record_queues_writes_safe_deltas_and_replay_reconstructs_with_live_access(
	#[case] staged: bool,
	#[from(database)] database: DatabaseFuture,
) {
	let database = database.await;
	let tenant = "replay-wq";
	let (tenancy, mut store, authorization, alice, bob) =
		setup_store_and_users(&database, tenant).await;
	if !staged {
		store.pool = store.pool.clone().with_legacy_events();
	}
	let node = NodeName::derived(tenant);

	let mut tx = store.pool.begin(&tenancy).await.unwrap();
	let (card, root_task) = create_conducted_card(
		&store,
		&mut tx,
		tenant,
		&node,
		"OCR Card",
		"Coordinate OCR",
		"alice",
	)
	.await;

	let child_1 = create_task(
		&store,
		&mut tx,
		card.id,
		"ocr/p1",
		"Process p1",
		Some(root_task.id),
		"alice",
	)
	.await;

	let child_2 = create_task(
		&store,
		&mut tx,
		card.id,
		"ocr/p2",
		"Process p2",
		Some(root_task.id),
		"alice",
	)
	.await;

	let reviewer_1 = create_task(
		&store,
		&mut tx,
		card.id,
		"reviewer/p1",
		"Review p1",
		Some(child_1.id),
		"alice",
	)
	.await;

	let topo_v1 = json!({"participants": [{"id": "reader"}, {"id": "reviewer"}], "threads": []});
	let topo_v2 = json!({"participants": [{"id": "reader"}, {"id": "reviewer"}, {"id": "checker"}], "threads": []});

	let first_summary = WorkQueueSummary {
		capacity_waiting: true,
		queue: "ocr".into(),
		current_wave: Some("wave-1".into()),
		total: 2,
		pending: 1,
		running: 1,
		waiting_outage: 0,
		completed: 0,
		failed: 0,
		fold_conflicts: 0,
		cancelled: 0,
		current_concurrency: 1,
		max_concurrency: Some(2),
		circuit_broken: false,
		intervention_hold: None,
		breaker_hold: None,
		pilot: None,
		sign_in_hold: None,
		outage_hold: None,
		profile_holds: Vec::new(),
		evidence_gates_retired: false,
		items: vec![
			ManifestEntry {
				wave_name: Some("Pages".into()),
				attempts: 1,
				wait_reason: Some("Waiting for Pod capacity".into()),
				revision: Some(1),
				participants: vec![QueueParticipant {
					id: "reader".into(),
					task_id: Some(child_1.id),
					status: "running".into(),
					wait_reason: None,
				}],
				history: vec![QueueEvent {
					seq: 1,
					operation: "enqueue".into(),
					from: Some("feeder".into()),
					to: Some("reader".into()),
					thread: Some("intake".into()),
					round: None,
					request_id: None,
					reason: None,
				}],
				deliveries: vec![],
				follow_ups: vec![],
				topology: Some(topo_v1.clone()),
				item_id: "p1".into(),
				wave: "wave-1".into(),
				status: QueueItemStatus::Running,
				output_dir: "/work/queues/ocr/p1/".into(),
				child_task_id: Some(child_1.id),
				summary: None,
				error: None,
				acp: None,
			},
			ManifestEntry {
				wave_name: Some("Pages".into()),
				attempts: 0,
				wait_reason: None,
				revision: Some(1),
				participants: vec![],
				deliveries: vec![],
				follow_ups: vec![],
				history: vec![],
				topology: Some(topo_v1.clone()),
				item_id: "p2".into(),
				wave: "wave-1".into(),
				status: QueueItemStatus::Pending,
				output_dir: "/work/queues/ocr/p2/".into(),
				child_task_id: None,
				summary: None,
				error: None,
				acp: None,
			},
		],
	};

	record_queues(&mut *tx, card.id, vec![first_summary.clone()])
		.await
		.unwrap();
	// Calling again with identical state must not emit a duplicate ledger event.
	record_queues(&mut *tx, card.id, vec![first_summary.clone()])
		.await
		.unwrap();

	let completion_msg = MessageRecord::insert_completion_fixture(
		&mut *tx,
		&child_1,
		"reader",
		"ocr-p1-done",
		None,
		&Completion {
			message_id: Uuid::new_v4(),
			text: "SECRET_OCR_PAGE_1_OUTPUT".into(),
			report: vec![],
			verdict: None,
			outcome: Some(TaskOutcome::Done),
			outcome_reason: None,
			harness_failure: None,
			fold: None,
			external_agent_signal: None,
			attachments: vec![],
			deliverable: Deliverable::default(),
		},
		&DeploymentCapacity::default(),
	)
	.await
	.unwrap();

	let second_summary = WorkQueueSummary {
		capacity_waiting: false,
		queue: "ocr".into(),
		current_wave: Some("wave-1".into()),
		total: 2,
		pending: 0,
		running: 1,
		waiting_outage: 0,
		completed: 1,
		failed: 0,
		fold_conflicts: 0,
		cancelled: 0,
		current_concurrency: 2,
		max_concurrency: Some(2),
		circuit_broken: false,
		intervention_hold: None,
		breaker_hold: None,
		pilot: None,
		sign_in_hold: None,
		outage_hold: None,
		profile_holds: Vec::new(),
		evidence_gates_retired: false,
		items: vec![
			ManifestEntry {
				wave_name: Some("Pages".into()),
				attempts: 1,
				wait_reason: None,
				revision: Some(1),
				participants: vec![
					QueueParticipant {
						id: "reader".into(),
						task_id: Some(child_1.id),
						status: "completed".into(),
						wait_reason: None,
					},
					QueueParticipant {
						id: "reviewer".into(),
						task_id: Some(reviewer_1.id),
						status: "completed".into(),
						wait_reason: None,
					},
				],
				history: vec![
					QueueEvent {
						seq: 1,
						operation: "enqueue".into(),
						from: Some("feeder".into()),
						to: Some("reader".into()),
						thread: Some("intake".into()),
						round: None,
						request_id: None,
						reason: None,
					},
					QueueEvent {
						seq: 2,
						operation: "ask".into(),
						from: Some("reader".into()),
						to: Some("reviewer".into()),
						thread: Some("review".into()),
						round: Some(1),
						request_id: Some("ask-1".into()),
						reason: None,
					},
				],
				deliveries: vec![],
				follow_ups: vec![],
				topology: Some(topo_v1.clone()),
				item_id: "p1".into(),
				wave: "wave-1".into(),
				status: QueueItemStatus::Completed,
				output_dir: "/work/queues/ocr/p1/".into(),
				child_task_id: Some(child_1.id),
				summary: Some("SECRET_OCR_PAGE_1_OUTPUT".into()),
				error: None,
				acp: None,
			},
			ManifestEntry {
				wave_name: Some("Pages".into()),
				attempts: 1,
				wait_reason: None,
				revision: Some(2),
				participants: vec![],
				deliveries: vec![],
				follow_ups: vec![],
				history: vec![],
				topology: Some(topo_v2.clone()),
				item_id: "p2".into(),
				wave: "wave-1".into(),
				status: QueueItemStatus::Running,
				output_dir: "/work/queues/ocr/p2/".into(),
				child_task_id: Some(child_2.id),
				summary: None,
				error: None,
				acp: None,
			},
		],
	};

	record_queues(&mut *tx, card.id, vec![second_summary])
		.await
		.unwrap();

	tx.commit().await.unwrap();
	let mut tx = store.pool.begin(&tenancy).await.unwrap();
	let stored_events: Vec<Event> = crate::database::query_as(
		&Query::select()
			.column(ColumnRef::Asterisk)
			.from(Alias::new("events"))
			.and_where(Expr::col("thread_id").eq(Expr::value(card.id)))
			.and_where(Expr::col("kind").eq(work_queues::QUEUE_EVENT_KIND))
			.order_by(Alias::new("sequence"), Order::Asc)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(&mut *tx)
	.await
	.unwrap();
	assert_eq!(stored_events.len(), 2, "identical update must be skipped");
	for ev in &stored_events {
		assert!(
			!ev.data.to_string().contains("SECRET_OCR_PAGE_1_OUTPUT"),
			"private item output must never be written to events"
		);
		assert!(
			ev.data.get("run_id").is_none(),
			"queue delta events must not expose raw deltas on /api/events"
		);
	}
	assert_eq!(
		stored_events[0].data["topologies"]
			.as_object()
			.unwrap()
			.len(),
		1,
		"shared revision topology stored once"
	);
	assert_eq!(
		stored_events[1].data["queues"][0]["items"][0]["history_added"]
			.as_array()
			.unwrap()
			.len(),
		1,
		"second delta appends only new QueueEvent"
	);
	tx.commit().await.unwrap();

	// Authorized viewer sees full reconstructed frames at both sequences.
	let mut alice_access = Access::begin(&store, &alice).await.unwrap();
	let alice_page = history(
		&mut alice_access,
		card.id,
		HistoryQuery {
			cursor: None,
			limit: Some(50),
		},
	)
	.await;
	let alice_page = alice_access.finish(alice_page).await.unwrap();
	assert!(alice_page.initial.work_queues.is_empty());
	assert_eq!(alice_page.events.len(), 2);

	let frame_1 = &alice_page.events[0].snapshot.work_queues[0];
	assert!(frame_1.capacity_waiting);
	assert_eq!(frame_1.current_concurrency, 1);
	assert_eq!(frame_1.max_concurrency, Some(2));
	assert_eq!(frame_1.running, 1);
	assert_eq!(frame_1.pending, 1);
	assert_eq!(frame_1.items[0].summary, None);
	assert_eq!(frame_1.items[0].topology.as_ref(), Some(&topo_v1));
	assert_eq!(frame_1.items[1].topology.as_ref(), Some(&topo_v1));

	let frame_2 = &alice_page.events[1].snapshot.work_queues[0];
	assert!(!frame_2.capacity_waiting);
	assert_eq!(frame_2.current_concurrency, 2);
	assert_eq!(frame_2.completed, 1);
	assert_eq!(frame_2.running, 1);
	assert_eq!(
		frame_2.items[0].summary.as_deref(),
		Some("SECRET_OCR_PAGE_1_OUTPUT")
	);
	assert_eq!(frame_2.items[0].revision, Some(1));
	assert_eq!(frame_2.items[0].topology.as_ref(), Some(&topo_v1));
	assert_eq!(frame_2.items[0].history.len(), 2);
	assert_eq!(frame_2.items[0].participants.len(), 2);
	assert_eq!(frame_2.items[1].revision, Some(2));
	assert_eq!(frame_2.items[1].topology.as_ref(), Some(&topo_v2));

	// Revoke bob's access to child_1's completion message: summary must be hidden.
	let hide_msg = serde_json::from_value(json!({
		"tenant": tenant,
		"subjects": {"alice": {"kind": "user"}, "bob": {"kind": "user"}},
		"policies": [
			{
				"id": "all",
				"effect": "allow",
				"subjects": {"any": true},
				"actions": ["*"],
				"resources": {"kinds": ["*"]}
			},
			{
				"id": "hide-msg",
				"effect": "deny",
				"subjects": {"ids": ["bob"]},
				"actions": ["message.read"],
				"resources": {"kinds": ["message"], "ids": [completion_msg.id.to_string()]}
			}
		]
	}))
	.unwrap();
	authorization
		.replace(tenant, 1, hide_msg, "fixture")
		.await
		.unwrap();

	let mut bob_access = Access::begin(&store, &bob).await.unwrap();
	let bob_page = history(
		&mut bob_access,
		card.id,
		HistoryQuery {
			cursor: None,
			limit: Some(50),
		},
	)
	.await;
	let bob_page = bob_access.finish(bob_page).await.unwrap();
	assert_eq!(
		bob_page.events[1].snapshot.work_queues[0].items[0].summary,
		None
	);

	// Revoke bob's access to child_1's Task: private item execution details must be redacted.
	let hide_task = serde_json::from_value(json!({
		"tenant": tenant,
		"subjects": {"alice": {"kind": "user"}, "bob": {"kind": "user"}},
		"policies": [
			{
				"id": "all",
				"effect": "allow",
				"subjects": {"any": true},
				"actions": ["*"],
				"resources": {"kinds": ["*"]}
			},
			{
				"id": "hide-child-task",
				"effect": "deny",
				"subjects": {"ids": ["bob"]},
				"actions": ["task.read"],
				"resources": {"kinds": ["task"], "ids": [child_1.id.to_string()]}
			}
		]
	}))
	.unwrap();
	authorization
		.replace(tenant, 2, hide_task, "fixture")
		.await
		.unwrap();

	let mut bob_access = Access::begin(&store, &bob).await.unwrap();
	let bob_page = history(
		&mut bob_access,
		card.id,
		HistoryQuery {
			cursor: None,
			limit: Some(50),
		},
	)
	.await;
	let bob_page = bob_access.finish(bob_page).await.unwrap();
	let bob_p1 = &bob_page.events[1].snapshot.work_queues[0].items[0];
	assert_eq!(bob_p1.child_task_id, None);
	assert_eq!(bob_p1.summary, None);
	assert_eq!(bob_p1.error, None);
	assert_eq!(bob_p1.wait_reason, None);
	assert!(bob_p1.participants.is_empty());
	assert!(bob_p1.history.is_empty());
	// Item p2 remains visible to bob.
	assert_eq!(
		bob_page.events[1].snapshot.work_queues[0].items[1].child_task_id,
		Some(child_2.id)
	);

	// Revoke bob's access to the Card thread itself: history returns NotFound.
	let hide_card = serde_json::from_value(json!({
		"tenant": tenant,
		"subjects": {"alice": {"kind": "user"}, "bob": {"kind": "user"}},
		"policies": [
			{
				"id": "all",
				"effect": "allow",
				"subjects": {"any": true},
				"actions": ["*"],
				"resources": {"kinds": ["*"]}
			},
			{
				"id": "hide-card",
				"effect": "deny",
				"subjects": {"ids": ["bob"]},
				"actions": ["thread.read"],
				"resources": {"kinds": ["thread"], "ids": [card.id.to_string()]}
			}
		]
	}))
	.unwrap();
	authorization
		.replace(tenant, 3, hide_card, "fixture")
		.await
		.unwrap();

	let mut bob_access = Access::begin(&store, &bob).await.unwrap();
	let denied = history(
		&mut bob_access,
		card.id,
		HistoryQuery {
			cursor: None,
			limit: Some(50),
		},
	)
	.await;
	let denied = bob_access.finish(denied).await;
	assert!(matches!(denied, Err(crate::Error::NotFound(_))));
}

#[rstest]
#[tokio::test]
async fn replay_reconstructs_congestion_holds_private_errors_and_paginates(
	#[from(database)] database: DatabaseFuture,
) {
	let database = database.await;
	let tenant = "replay-wq-holds";
	let (tenancy, store, authorization, alice, bob) =
		setup_store_and_users(&database, tenant).await;
	let node = NodeName::derived(tenant);

	let mut tx = store.pool.begin(&tenancy).await.unwrap();
	let (card, root_task) = create_conducted_card(
		&store,
		&mut tx,
		tenant,
		&node,
		"Holds Card",
		"Coordinate holds",
		"alice",
	)
	.await;

	let failed_task = create_task(
		&store,
		&mut tx,
		card.id,
		"ocr/p1",
		"Process p1",
		Some(root_task.id),
		"alice",
	)
	.await;

	let err_msg = MessageRecord::insert_completion_fixture(
		&mut *tx,
		&failed_task,
		"reader",
		"ocr-p1-fail",
		None,
		&Completion {
			message_id: Uuid::new_v4(),
			text: "PRIVATE_FAILURE_TRACE".into(),
			report: vec![],
			verdict: None,
			outcome: Some(TaskOutcome::CouldNot),
			outcome_reason: None,
			harness_failure: None,
			fold: None,
			external_agent_signal: None,
			attachments: vec![],
			deliverable: Deliverable::default(),
		},
		&DeploymentCapacity::default(),
	)
	.await
	.unwrap();

	let step1 = WorkQueueSummary {
		capacity_waiting: true,
		queue: "ocr".into(),
		current_wave: Some("wave-1".into()),
		total: 1,
		pending: 0,
		running: 0,
		waiting_outage: 0,
		completed: 0,
		failed: 1,
		fold_conflicts: 0,
		cancelled: 0,
		current_concurrency: 1,
		max_concurrency: Some(1),
		circuit_broken: true,
		intervention_hold: None,
		breaker_hold: None,
		pilot: None,
		sign_in_hold: None,
		outage_hold: Some(aidash_domain::topology::work_queue::SharedOutageHold {
			dependency_scope: "acp:alice:claude_code".into(),
			reason: "quota window exhausted".into(),
			reset_at: None,
			metered_fallback_forbidden: true,
			generation: 1,
		}),
		profile_holds: Vec::new(),
		evidence_gates_retired: false,
		items: vec![ManifestEntry {
			wave_name: None,
			attempts: 2,
			wait_reason: None,
			revision: Some(1),
			participants: vec![],
			deliveries: vec![],
			follow_ups: vec![],
			history: vec![],
			topology: None,
			item_id: "p1".into(),
			wave: "wave-1".into(),
			status: QueueItemStatus::Failed,
			output_dir: "/work/queues/ocr/p1/".into(),
			child_task_id: Some(failed_task.id),
			summary: None,
			error: Some("PRIVATE_FAILURE_TRACE".into()),
			acp: None,
		}],
	};
	record_queues(&mut *tx, card.id, vec![step1]).await.unwrap();

	// Step 2: remove the queue (e.g. topology edit removed it).
	record_queues(&mut *tx, card.id, vec![]).await.unwrap();

	tx.commit().await.unwrap();
	let mut tx = store.pool.begin(&tenancy).await.unwrap();
	let stored_events: Vec<Event> = crate::database::query_as(
		&Query::select()
			.column(ColumnRef::Asterisk)
			.from(Alias::new("events"))
			.and_where(Expr::col("thread_id").eq(Expr::value(card.id)))
			.and_where(Expr::col("kind").eq(work_queues::QUEUE_EVENT_KIND))
			.order_by(Alias::new("sequence"), Order::Asc)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(&mut *tx)
	.await
	.unwrap();
	assert_eq!(stored_events.len(), 2);
	assert!(
		!stored_events[0]
			.data
			.to_string()
			.contains("PRIVATE_FAILURE_TRACE"),
		"private message error must not be duplicated into events"
	);
	tx.commit().await.unwrap();

	// Paginate with limit=1 as alice.
	let mut alice_access = Access::begin(&store, &alice).await.unwrap();
	let p1 = history(
		&mut alice_access,
		card.id,
		HistoryQuery {
			cursor: None,
			limit: Some(1),
		},
	)
	.await;
	let p1 = alice_access.finish(p1).await.unwrap();
	assert_eq!(p1.events.len(), 1);
	assert_eq!(p1.events[0].kind, "failure");
	let q1 = &p1.events[0].snapshot.work_queues[0];
	assert!(q1.circuit_broken);
	assert!(q1.capacity_waiting);
	assert!(q1.outage_hold.is_some());
	assert_eq!(q1.items[0].error.as_deref(), Some("PRIVATE_FAILURE_TRACE"));

	let next_cursor: i64 = p1.next_cursor.as_deref().unwrap().parse().unwrap();
	let mut alice_access = Access::begin(&store, &alice).await.unwrap();
	let p2 = history(
		&mut alice_access,
		card.id,
		HistoryQuery {
			cursor: Some(next_cursor),
			limit: Some(10),
		},
	)
	.await;
	let p2 = alice_access.finish(p2).await.unwrap();
	assert_eq!(p2.events.len(), 1);
	assert!(p2.events[0].snapshot.work_queues.is_empty());

	// Deny bob access to the failure message: error must be hidden.
	let hide_err_msg = serde_json::from_value(json!({
		"tenant": tenant,
		"subjects": {"alice": {"kind": "user"}, "bob": {"kind": "user"}},
		"policies": [
			{
				"id": "all",
				"effect": "allow",
				"subjects": {"any": true},
				"actions": ["*"],
				"resources": {"kinds": ["*"]}
			},
			{
				"id": "hide-err-msg",
				"effect": "deny",
				"subjects": {"ids": ["bob"]},
				"actions": ["message.read"],
				"resources": {"kinds": ["message"], "ids": [err_msg.id.to_string()]}
			}
		]
	}))
	.unwrap();
	authorization
		.replace(tenant, 1, hide_err_msg, "fixture")
		.await
		.unwrap();

	let mut bob_access = Access::begin(&store, &bob).await.unwrap();
	let bob_p1 = history(
		&mut bob_access,
		card.id,
		HistoryQuery {
			cursor: None,
			limit: Some(1),
		},
	)
	.await;
	let bob_p1 = bob_access.finish(bob_p1).await.unwrap();
	assert_eq!(
		bob_p1.events[0].snapshot.work_queues[0].items[0].error,
		None
	);
}

/// Insert a local Run row using the Deployment/Node address so `run_visible` treats it as local.
#[allow(
	clippy::too_many_arguments,
	reason = "test fixture writing one row column by column"
)]
async fn insert_test_run(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	run_id: Uuid,
	tenant: &str,
	deployment: &DeploymentId,
	task_id: Uuid,
	thread_id: Uuid,
	node: &NodeName,
	created_at: chrono::DateTime<Utc>,
) {
	let home_node = deployment.node(node.clone()).to_string();
	crate::database::lock_order::execute_fresh_row(
		tx,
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
						"home_node",
						"node",
						"created_at",
						"agent_id",
						"agent_version",
					]
					.map(Alias::new),
				)
				.values_panic([
					run_id.into_value(),
					tenant.to_owned().into_value(),
					task_id.into_value(),
					thread_id.into_value(),
					home_node.into_value(),
					node.as_str().to_owned().into_value(),
					created_at.into_value(),
					"fixture".into_value(),
					"1.0.0".into_value(),
				]);
		},
	)
	.await
	.unwrap();
}

/// Set `tasks.created_at` explicitly so sequential Roots sort deterministically within one tx.
async fn set_task_created_at(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	task_id: Uuid,
	created_at: chrono::DateTime<Utc>,
) {
	crate::database::lock_order::execute_update_for_mode(
		tx,
		crate::database::lock_order::LockResource::Tasks,
		vec![crate::database::lock_order::LockKey::Uuid(task_id)],
		crate::database::lock_order::LockMode::Update,
		true,
		|update| {
			update
				.value(Alias::new("created_at"), created_at)
				.and_where(Expr::col("id").eq(Expr::value(task_id)));
		},
	)
	.await
	.unwrap();
}

#[rstest]
#[tokio::test]
async fn replay_withholds_hidden_conductor_run_and_preserves_intermediate_deltas(
	#[from(database)] database: DatabaseFuture,
) {
	let database = database.await;
	let tenant = "replay-wq-runs";
	let (tenancy, store, authorization, alice, bob) =
		setup_store_and_users(&database, tenant).await;
	let node = NodeName::derived(tenant);

	let mut tx = store.pool.begin(&tenancy).await.unwrap();
	let card = create_card(
		&store,
		&mut tx,
		tenant,
		&node,
		"Multi-Run Replay Card",
		"alice",
	)
	.await;

	// Use timestamps strictly before card/event creation inside this transaction so `frame` sees them.
	let t0 = card.created_at - Duration::seconds(10);
	let run_1 = Uuid::new_v4();
	let run_2 = Uuid::new_v4();
	let run_3 = Uuid::new_v4();

	// `task_executions` enforces UNIQUE (home_node, task_id), so each Run needs its own Task
	// created before the Card is sealed with `conducted = true`.
	let root_1 = create_task(
		&store,
		&mut tx,
		card.id,
		"Conductor 1",
		"Coordinate runs (1)",
		None,
		"alice",
	)
	.await;
	set_task_created_at(&mut *tx, root_1.id, t0).await;
	insert_test_run(
		&mut *tx,
		run_1,
		tenant,
		&store.deployment,
		root_1.id,
		card.id,
		&node,
		t0,
	)
	.await;

	let topo_v1 = json!({"participants": [{"id": "reader"}], "threads": []});
	let topo_v2 = json!({"participants": [{"id": "reader"}, {"id": "reviewer"}], "threads": []});

	let q_step_1 = WorkQueueSummary {
		capacity_waiting: false,
		queue: "ocr".into(),
		current_wave: Some("wave-1".into()),
		total: 1,
		pending: 0,
		running: 1,
		waiting_outage: 0,
		completed: 0,
		failed: 0,
		fold_conflicts: 0,
		cancelled: 0,
		current_concurrency: 1,
		max_concurrency: Some(2),
		circuit_broken: false,
		intervention_hold: None,
		breaker_hold: None,
		pilot: None,
		sign_in_hold: None,
		outage_hold: None,
		profile_holds: Vec::new(),
		evidence_gates_retired: false,
		items: vec![ManifestEntry {
			wave_name: Some("Wave 1".into()),
			attempts: 1,
			wait_reason: None,
			revision: Some(1),
			participants: vec![],
			deliveries: vec![],
			follow_ups: vec![],
			history: vec![],
			topology: Some(topo_v1.clone()),
			item_id: "p1".into(),
			wave: "wave-1".into(),
			status: QueueItemStatus::Running,
			output_dir: "/work/queues/ocr/p1/".into(),
			child_task_id: None,
			summary: None,
			error: Some("transient".into()),
			acp: None,
		}],
	};
	record_queues(&mut *tx, card.id, vec![q_step_1])
		.await
		.unwrap();

	// Run 2 (later hidden from bob): removes p1 and introduces p2 + topo_v2.
	let root_2 = create_task(
		&store,
		&mut tx,
		card.id,
		"Conductor 2",
		"Coordinate runs (2)",
		None,
		"alice",
	)
	.await;
	set_task_created_at(&mut *tx, root_2.id, t0 + Duration::seconds(1)).await;
	insert_test_run(
		&mut *tx,
		run_2,
		tenant,
		&store.deployment,
		root_2.id,
		card.id,
		&node,
		t0 + Duration::seconds(1),
	)
	.await;

	let q_step_2 = WorkQueueSummary {
		capacity_waiting: false,
		queue: "ocr".into(),
		current_wave: Some("wave-2".into()),
		total: 1,
		pending: 1,
		running: 0,
		waiting_outage: 0,
		completed: 0,
		failed: 0,
		fold_conflicts: 0,
		cancelled: 0,
		current_concurrency: 0,
		max_concurrency: Some(2),
		circuit_broken: false,
		intervention_hold: None,
		breaker_hold: None,
		pilot: None,
		sign_in_hold: None,
		outage_hold: None,
		profile_holds: Vec::new(),
		evidence_gates_retired: false,
		items: vec![ManifestEntry {
			wave_name: Some("Wave 2".into()),
			attempts: 0,
			wait_reason: None,
			revision: Some(2),
			participants: vec![],
			deliveries: vec![],
			follow_ups: vec![],
			history: vec![QueueEvent {
				seq: 1,
				operation: "enqueue".into(),
				from: Some("feeder".into()),
				to: Some("reader".into()),
				thread: Some("intake".into()),
				round: None,
				request_id: None,
				reason: None,
			}],
			topology: Some(topo_v2.clone()),
			item_id: "p2".into(),
			wave: "wave-2".into(),
			status: QueueItemStatus::Pending,
			output_dir: "/work/queues/ocr/p2/".into(),
			child_task_id: None,
			summary: None,
			error: None,
			acp: None,
		}],
	};
	record_queues(&mut *tx, card.id, vec![q_step_2.clone()])
		.await
		.unwrap();

	// Visible non-queue mark between hidden run_2 and visible run_3.
	crate::apps::execution::models::event_records::append(
		&mut *tx,
		Some(card.id),
		"execution.updated",
		json!({"run_id": run_1, "phase": "RUNNING"}),
	)
	.await
	.unwrap();

	// Run 3 (visible): advances p2 without re-sending topo_v2 or wave/output_dir/history.
	let root_3 = create_task(
		&store,
		&mut tx,
		card.id,
		"Conductor 3",
		"Coordinate runs (3)",
		None,
		"alice",
	)
	.await;
	set_task_created_at(&mut *tx, root_3.id, t0 + Duration::seconds(2)).await;
	seal_conducted(&mut *tx, card.id).await;
	let child_2 = create_task(
		&store,
		&mut tx,
		card.id,
		"ocr/p2",
		"Process p2",
		Some(root_3.id),
		"alice",
	)
	.await;
	insert_test_run(
		&mut *tx,
		run_3,
		tenant,
		&store.deployment,
		root_3.id,
		card.id,
		&node,
		t0 + Duration::seconds(2),
	)
	.await;

	let mut q_step_3 = q_step_2;
	q_step_3.pending = 0;
	q_step_3.running = 1;
	q_step_3.current_concurrency = 1;
	q_step_3.items[0].status = QueueItemStatus::Running;
	q_step_3.items[0].attempts = 1;
	q_step_3.items[0].child_task_id = Some(child_2.id);
	record_queues(&mut *tx, card.id, vec![q_step_3])
		.await
		.unwrap();
	tx.commit().await.unwrap();

	// Deny bob access to run_2 only.
	let hide_run_2 = serde_json::from_value(json!({
		"tenant": tenant,
		"subjects": {"alice": {"kind": "user"}, "bob": {"kind": "user"}},
		"policies": [
			{
				"id": "all",
				"effect": "allow",
				"subjects": {"any": true},
				"actions": ["*"],
				"resources": {"kinds": ["*"]}
			},
			{
				"id": "hide-run-2",
				"effect": "deny",
				"subjects": {"ids": ["bob"]},
				"actions": ["run.read"],
				"resources": {"kinds": ["run"], "ids": [run_2.to_string()]}
			}
		]
	}))
	.unwrap();
	authorization
		.replace(tenant, 1, hide_run_2, "fixture")
		.await
		.unwrap();

	let mut alice_access = Access::begin(&store, &alice).await.unwrap();
	let alice_page = history(
		&mut alice_access,
		card.id,
		HistoryQuery {
			cursor: None,
			limit: Some(50),
		},
	)
	.await;
	let alice_page = alice_access.finish(alice_page).await.unwrap();
	assert_eq!(alice_page.events.len(), 4);

	let mut bob_access = Access::begin(&store, &bob).await.unwrap();
	let bob_page = history(
		&mut bob_access,
		card.id,
		HistoryQuery {
			cursor: None,
			limit: Some(50),
		},
	)
	.await;
	let bob_page = bob_access.finish(bob_page).await.unwrap();
	// run_2 mark is omitted; run_1, execution.updated, and run_3 marks remain.
	assert_eq!(bob_page.events.len(), 3);
	assert_eq!(
		bob_page.events[0].snapshot.work_queues[0].items[0].item_id,
		"p1"
	);
	// At the mark immediately following hidden run_2, neither run_2 nor stale run_1 p1 leaks.
	assert!(bob_page.events[1].snapshot.work_queues.is_empty());
	// At run_3, intermediate run_2 deltas (p1 removal, p2 metadata, topo_v2) are intact.
	let bob_q3 = &bob_page.events[2].snapshot.work_queues[0];
	assert_eq!(bob_q3.items.len(), 1);
	let bob_p2 = &bob_q3.items[0];
	assert_eq!(bob_p2.item_id, "p2");
	assert_eq!(bob_p2.wave, "wave-2");
	assert_eq!(bob_p2.wave_name.as_deref(), Some("Wave 2"));
	assert_eq!(bob_p2.output_dir, "/work/queues/ocr/p2/");
	assert_eq!(bob_p2.revision, Some(2));
	assert_eq!(bob_p2.child_task_id, Some(child_2.id));
	assert_eq!(bob_p2.history.len(), 1);
	assert_eq!(bob_p2.topology.as_ref(), Some(&topo_v2));
}

#[rstest]
#[tokio::test]
async fn replay_redacts_all_sensitive_item_data_on_participant_task_or_message_revocation(
	#[from(database)] database: DatabaseFuture,
) {
	let database = database.await;
	let tenant = "replay-wq-part-revoke";
	let (tenancy, store, authorization, alice, bob) =
		setup_store_and_users(&database, tenant).await;
	let node = NodeName::derived(tenant);

	let mut tx = store.pool.begin(&tenancy).await.unwrap();
	let (card, root_task) = create_conducted_card(
		&store,
		&mut tx,
		tenant,
		&node,
		"Participant Revocation Card",
		"Coordinate",
		"alice",
	)
	.await;
	let child_1 = create_task(
		&store,
		&mut tx,
		card.id,
		"ocr/p1",
		"Process p1",
		Some(root_task.id),
		"alice",
	)
	.await;
	let reviewer_1 = create_task(
		&store,
		&mut tx,
		card.id,
		"reviewer/p1",
		"Review p1",
		Some(child_1.id),
		"alice",
	)
	.await;
	let reviewer_2 = create_task(
		&store,
		&mut tx,
		card.id,
		"reviewer/p_partial",
		"Review partial",
		Some(root_task.id),
		"alice",
	)
	.await;

	let child_msg = MessageRecord::insert_completion_fixture(
		&mut *tx,
		&child_1,
		"reader",
		"p1-done",
		None,
		&Completion {
			message_id: Uuid::new_v4(),
			text: "SECRET_ITEM_SUMMARY".into(),
			report: vec![],
			verdict: None,
			outcome: Some(TaskOutcome::Done),
			outcome_reason: None,
			harness_failure: None,
			fold: None,
			external_agent_signal: None,
			attachments: vec![],
			deliverable: Deliverable::default(),
		},
		&DeploymentCapacity::default(),
	)
	.await
	.unwrap();
	let rev_msg_1 = MessageRecord::insert_completion_fixture(
		&mut *tx,
		&reviewer_1,
		"reviewer",
		"rev-1-fail",
		None,
		&Completion {
			message_id: Uuid::new_v4(),
			text: "SECRET_REVIEWER_FAIL".into(),
			report: vec![],
			verdict: None,
			outcome: Some(TaskOutcome::CouldNot),
			outcome_reason: Some("SECRET_REVIEWER_FAIL".into()),
			harness_failure: None,
			fold: None,
			external_agent_signal: None,
			attachments: vec![],
			deliverable: Deliverable::default(),
		},
		&DeploymentCapacity::default(),
	)
	.await
	.unwrap();
	let rev_msg_2 = MessageRecord::insert_completion_fixture(
		&mut *tx,
		&reviewer_2,
		"reviewer",
		"rev-2-fail",
		None,
		&Completion {
			message_id: Uuid::new_v4(),
			text: "SECRET_PARTIAL_FAIL".into(),
			report: vec![],
			verdict: None,
			outcome: Some(TaskOutcome::CouldNot),
			outcome_reason: None,
			harness_failure: None,
			fold: None,
			external_agent_signal: None,
			attachments: vec![],
			deliverable: Deliverable::default(),
		},
		&DeploymentCapacity::default(),
	)
	.await
	.unwrap();

	let acp_meta = AcpItemMetadata {
		exchange_id: "ex-1".into(),
		harness: "claude_code".into(),
		saved_files: vec![FileDigest {
			path: "secret/findings.md".into(),
			sha256: "deadbeef".into(),
			bytes: 42,
		}],
		findings_ref: Some("secret/findings.md".into()),
	};

	let summary = WorkQueueSummary {
		capacity_waiting: false,
		queue: "ocr".into(),
		current_wave: Some("wave-1".into()),
		total: 2,
		pending: 0,
		running: 0,
		waiting_outage: 0,
		completed: 1,
		failed: 1,
		fold_conflicts: 0,
		cancelled: 0,
		current_concurrency: 0,
		max_concurrency: Some(2),
		circuit_broken: false,
		intervention_hold: None,
		breaker_hold: None,
		pilot: None,
		sign_in_hold: None,
		outage_hold: None,
		profile_holds: Vec::new(),
		evidence_gates_retired: false,
		items: vec![
			ManifestEntry {
				wave_name: Some("Pages".into()),
				attempts: 1,
				wait_reason: Some("Waiting for answer from reviewer".into()),
				revision: Some(1),
				participants: vec![
					QueueParticipant {
						id: "reader".into(),
						task_id: Some(child_1.id),
						status: "completed".into(),
						wait_reason: Some("Waiting for answer from reviewer".into()),
					},
					QueueParticipant {
						id: "reviewer".into(),
						task_id: Some(reviewer_1.id),
						status: "failed".into(),
						wait_reason: Some("Waiting on external check".into()),
					},
				],
				history: vec![
					QueueEvent {
						seq: 1,
						operation: "ask".into(),
						from: Some("reader".into()),
						to: Some("reviewer".into()),
						thread: Some("review".into()),
						round: Some(1),
						request_id: Some("ask-1".into()),
						reason: Some("SECRET_ASK_TEXT".into()),
					},
					QueueEvent {
						seq: 2,
						operation: "host_return".into(),
						from: Some("reader".into()),
						to: None,
						thread: None,
						round: None,
						request_id: None,
						reason: Some("SECRET_ITEM_SUMMARY".into()),
					},
				],
				deliveries: vec![],
				follow_ups: vec![],
				topology: None,
				item_id: "p1".into(),
				wave: "wave-1".into(),
				status: QueueItemStatus::Completed,
				output_dir: "/work/queues/ocr/p1/".into(),
				child_task_id: Some(child_1.id),
				summary: Some("SECRET_ITEM_SUMMARY".into()),
				error: Some(
					"Failed 2 times for infrastructure reasons: SECRET_REVIEWER_FAIL".into(),
				),
				acp: Some(acp_meta.clone()),
			},
			ManifestEntry {
				wave_name: Some("Pages".into()),
				attempts: 1,
				wait_reason: Some("Waiting for reviewer_2".into()),
				revision: Some(1),
				participants: vec![QueueParticipant {
					id: "reviewer".into(),
					task_id: Some(reviewer_2.id),
					status: "failed".into(),
					wait_reason: Some("Waiting".into()),
				}],
				history: vec![QueueEvent {
					seq: 1,
					operation: "fail".into(),
					from: Some("reviewer".into()),
					to: None,
					thread: None,
					round: None,
					request_id: Some("req-partial".into()),
					reason: Some("SECRET_PARTIAL_FAIL".into()),
				}],
				deliveries: vec![],
				follow_ups: vec![],
				topology: None,
				item_id: "p_partial".into(),
				wave: "wave-1".into(),
				status: QueueItemStatus::Failed,
				output_dir: "/work/queues/ocr/p_partial/".into(),
				child_task_id: None,
				summary: None,
				error: Some("Failed 1 times: SECRET_PARTIAL_FAIL".into()),
				acp: Some(acp_meta.clone()),
			},
		],
	};

	record_queues(&mut *tx, card.id, vec![summary.clone()])
		.await
		.unwrap();
	tx.commit().await.unwrap();
	let mut tx = store.pool.begin(&tenancy).await.unwrap();
	let stored_events: Vec<Event> = crate::database::query_as(
		&Query::select()
			.column(ColumnRef::Asterisk)
			.from(Alias::new("events"))
			.and_where(Expr::col("thread_id").eq(Expr::value(card.id)))
			.and_where(Expr::col("kind").eq(work_queues::QUEUE_EVENT_KIND))
			.order_by(Alias::new("sequence"), Order::Asc)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(&mut *tx)
	.await
	.unwrap();
	assert_eq!(stored_events.len(), 1);
	let raw_event_json = stored_events[0].data.to_string();
	assert!(!raw_event_json.contains("SECRET_ITEM_SUMMARY"));
	assert!(!raw_event_json.contains("SECRET_REVIEWER_FAIL"));
	assert!(!raw_event_json.contains("SECRET_PARTIAL_FAIL"));
	tx.commit().await.unwrap();

	// Alice sees full details including wrapped message-derived errors and history.
	let mut alice_access = Access::begin(&store, &alice).await.unwrap();
	let alice_page = history(
		&mut alice_access,
		card.id,
		HistoryQuery {
			cursor: None,
			limit: Some(50),
		},
	)
	.await;
	let alice_page = alice_access.finish(alice_page).await.unwrap();
	let alice_items = &alice_page.events[0].snapshot.work_queues[0].items;
	assert_eq!(
		alice_items[0].summary.as_deref(),
		Some("SECRET_ITEM_SUMMARY")
	);
	assert_eq!(
		alice_items[0].error.as_deref(),
		Some("Failed 2 times for infrastructure reasons: SECRET_REVIEWER_FAIL")
	);
	assert_eq!(
		alice_items[0].history[1].reason.as_deref(),
		Some("SECRET_ITEM_SUMMARY")
	);
	assert_eq!(
		alice_items[1].error.as_deref(),
		Some("Failed 1 times: SECRET_PARTIAL_FAIL")
	);

	// A later live placement can be shown to a viewer permitted to inspect
	// that participant. It must not alter a recorded Replay frame.
	use aidash_domain::run_state::{PlacementWait, RecoveryState, RunState, encode};
	let mut live_summary = summary.clone();
	live_summary.items[0].status = QueueItemStatus::Running;
	live_summary.items[0].wait_reason = None;
	live_summary.items[0].participants[1].wait_reason = None;
	let run_id = Uuid::new_v4();
	let mut wait = PlacementWait::blocked(
		None,
		run_id.to_string(),
		Uuid::new_v4(),
		Uuid::new_v4(),
		Utc::now(),
	);
	wait.collisions = 3;
	let pending = encode(
		&RunState::ToolCall(Box::default()),
		&RecoveryState {
			placement: Some(wait),
			..Default::default()
		},
	)
	.unwrap();
	let mut tx = store.pool.begin(&tenancy).await.unwrap();
	let home_node = format!("{}/{}", store.deployment, node);
	crate::database::lock_order::execute_fresh_row(
		tx.as_mut(),
		crate::database::lock_order::LockResource::TaskExecutions,
		crate::database::lock_order::LockKey::Uuid(run_id),
		None,
		|insert| {
			insert
				.columns([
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
				])
				.values_panic([
					Expr::value(run_id),
					Expr::value(tenant),
					Expr::value(reviewer_1.id),
					Expr::value(card.id),
					Expr::value(node.as_str()),
					Expr::value(home_node),
					Expr::value("reviewer"),
					Expr::value("1"),
					Expr::value("TOOL_CALL"),
					Expr::value("ACTIVE"),
					Expr::value(pending),
				]);
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	let mut before = Access::begin(&store, &bob).await.unwrap();
	let mut visible = [live_summary.clone()];
	super::filter_current_queues(&mut before, &mut visible)
		.await
		.unwrap();
	before.finish(Ok(())).await.unwrap();
	let placement = crate::apps::execution::repositories::placement::REASON;
	assert_eq!(visible[0].items[0].wait_reason.as_deref(), Some(placement));
	assert_eq!(
		visible[0].items[0].participants[1].wait_reason.as_deref(),
		Some(placement)
	);
	assert_eq!(
		alice_items[0].wait_reason.as_deref(),
		Some("Waiting for answer from reviewer")
	);

	// Revoke bob's task.read on participant reviewer_1 only (child_1 stays visible).
	let hide_reviewer_task = serde_json::from_value(json!({
		"tenant": tenant,
		"subjects": {"alice": {"kind": "user"}, "bob": {"kind": "user"}},
		"policies": [
			{
				"id": "all",
				"effect": "allow",
				"subjects": {"any": true},
				"actions": ["*"],
				"resources": {"kinds": ["*"]}
			},
			{
				"id": "hide-reviewer-task",
				"effect": "deny",
				"subjects": {"ids": ["bob"]},
				"actions": ["task.read"],
				"resources": {"kinds": ["task"], "ids": [reviewer_1.id.to_string()]}
			}
		]
	}))
	.unwrap();
	authorization
		.replace(tenant, 1, hide_reviewer_task, "fixture")
		.await
		.unwrap();

	let mut bob_access = Access::begin(&store, &bob).await.unwrap();
	let mut live = [live_summary];
	super::filter_current_queues(&mut bob_access, &mut live)
		.await
		.unwrap();
	let visible = &live[0].items[0];
	assert!(visible.summary.is_none() && visible.error.is_none());
	assert!(visible.history.is_empty() && visible.wait_reason.is_none());
	assert!(visible.acp.is_none());
	let bob_page = history(
		&mut bob_access,
		card.id,
		HistoryQuery {
			cursor: None,
			limit: Some(50),
		},
	)
	.await;
	let bob_page = bob_access.finish(bob_page).await.unwrap();
	let bob_p1 = &bob_page.events[0].snapshot.work_queues[0].items[0];
	assert_eq!(bob_p1.child_task_id, Some(child_1.id));
	assert_eq!(bob_p1.participants[0].task_id, Some(child_1.id));
	assert_eq!(bob_p1.participants[0].wait_reason, None);
	assert_eq!(bob_p1.participants[1].task_id, None);
	assert_eq!(bob_p1.participants[1].wait_reason, None);
	assert_eq!(bob_p1.wait_reason, None);
	assert_eq!(bob_p1.error, None);
	assert_eq!(bob_p1.acp, None);
	assert_eq!(bob_p1.summary, None);
	assert!(bob_p1.history.is_empty());

	// Restore reviewer_1 task.read, and revoke bob's message.read on participant/child messages.
	let hide_messages = serde_json::from_value(json!({
		"tenant": tenant,
		"subjects": {"alice": {"kind": "user"}, "bob": {"kind": "user"}},
		"policies": [
			{
				"id": "all",
				"effect": "allow",
				"subjects": {"any": true},
				"actions": ["*"],
				"resources": {"kinds": ["*"]}
			},
			{
				"id": "hide-msgs",
				"effect": "deny",
				"subjects": {"ids": ["bob"]},
				"actions": ["message.read"],
				"resources": {
					"kinds": ["message"],
					"ids": [
						child_msg.id.to_string(),
						rev_msg_2.id.to_string()
					]
				}
			}
		]
	}))
	.unwrap();
	authorization
		.replace(tenant, 2, hide_messages, "fixture")
		.await
		.unwrap();

	let mut bob_access = Access::begin(&store, &bob).await.unwrap();
	let mut live = [summary.clone()];
	super::filter_current_queues(&mut bob_access, &mut live)
		.await
		.unwrap();
	let visible = &live[0].items[0];
	assert!(visible.summary.is_none() && visible.error.is_none());
	assert!(visible.history.is_empty() && visible.wait_reason.is_none());
	assert!(visible.acp.is_none());
	let bob_page = history(
		&mut bob_access,
		card.id,
		HistoryQuery {
			cursor: None,
			limit: Some(50),
		},
	)
	.await;
	let bob_page = bob_access.finish(bob_page).await.unwrap();
	let bob_items = &bob_page.events[0].snapshot.work_queues[0].items;
	assert_eq!(bob_items[0].summary, None);
	assert_eq!(bob_items[0].error, None);
	assert_eq!(bob_items[0].acp, None);
	assert_eq!(bob_items[0].wait_reason, None);
	assert!(bob_items[0].history.is_empty());
	// Partial item (child_task_id = None, participant reviewer_2 message denied) is fully redacted too.
	assert_eq!(bob_items[1].error, None);
	assert_eq!(bob_items[1].acp, None);
	assert_eq!(bob_items[1].wait_reason, None);
	assert!(bob_items[1].history.is_empty());

	// Revoke only participant rev_msg_1 (leaving child_1 and child_msg allowed).
	let hide_participant_msg = serde_json::from_value(json!({
		"tenant": tenant,
		"subjects": {"alice": {"kind": "user"}, "bob": {"kind": "user"}},
		"policies": [
			{
				"id": "all",
				"effect": "allow",
				"subjects": {"any": true},
				"actions": ["*"],
				"resources": {"kinds": ["*"]}
			},
			{
				"id": "hide-rev-msg-1",
				"effect": "deny",
				"subjects": {"ids": ["bob"]},
				"actions": ["message.read"],
				"resources": {"kinds": ["message"], "ids": [rev_msg_1.id.to_string()]}
			}
		]
	}))
	.unwrap();
	authorization
		.replace(tenant, 3, hide_participant_msg, "fixture")
		.await
		.unwrap();

	let mut bob_access = Access::begin(&store, &bob).await.unwrap();
	let mut live = [summary.clone()];
	super::filter_current_queues(&mut bob_access, &mut live)
		.await
		.unwrap();
	let visible = &live[0].items[0];
	assert!(visible.summary.is_none() && visible.error.is_none());
	assert!(visible.history.is_empty() && visible.wait_reason.is_none());
	assert!(visible.acp.is_none());
	let bob_page = history(
		&mut bob_access,
		card.id,
		HistoryQuery {
			cursor: None,
			limit: Some(50),
		},
	)
	.await;
	let bob_page = bob_access.finish(bob_page).await.unwrap();
	let bob_p1 = &bob_page.events[0].snapshot.work_queues[0].items[0];
	assert_eq!(bob_p1.summary, None);
	assert_eq!(bob_p1.error, None);
	assert_eq!(bob_p1.acp, None);
	assert_eq!(bob_p1.wait_reason, None);
	assert!(bob_p1.history.is_empty());
}

#[rstest]
#[tokio::test]
async fn deliveries_capture_decision_only_deltas_and_enforce_current_task_source_and_recipient_checks(
	#[from(database)] database: DatabaseFuture,
) {
	let database = database.await;
	let tenant = "replay-wq-deliveries";
	let (tenancy, store, authorization, alice, bob) =
		setup_store_and_users(&database, tenant).await;
	let node = NodeName::derived(tenant);

	let mut tx = store.pool.begin(&tenancy).await.unwrap();
	let (card, root_task) = create_conducted_card(
		&store,
		&mut tx,
		tenant,
		&node,
		"Delivery Replay Card",
		"Coordinate deliveries",
		"alice",
	)
	.await;
	let t0 = card.created_at - Duration::seconds(10);
	set_task_created_at(&mut *tx, root_task.id, t0).await;

	let source_dep = create_task(
		&store,
		&mut tx,
		card.id,
		"source/input",
		"Source dependency",
		Some(root_task.id),
		"alice",
	)
	.await;
	set_task_created_at(&mut *tx, source_dep.id, t0).await;

	let child_1 = store
		.create_task_in(
			&mut tx,
			card.id,
			&NewTask {
				task_model: None,
				title: "ocr/p1".into(),
				description: "Process p1".into(),
				goal: None,
				requirements: json!({}),
				dependencies: vec![source_dep.id],
				parent_id: Some(root_task.id),
			},
			"alice",
			None,
		)
		.await
		.unwrap();
	set_task_created_at(&mut *tx, child_1.id, t0).await;

	let reviewer_1 = create_task(
		&store,
		&mut tx,
		card.id,
		"reviewer/p1",
		"Review p1",
		Some(child_1.id),
		"alice",
	)
	.await;
	set_task_created_at(&mut *tx, reviewer_1.id, t0).await;

	let translator_task = create_task(
		&store,
		&mut tx,
		card.id,
		"translator",
		"Translate results",
		Some(root_task.id),
		"alice",
	)
	.await;
	set_task_created_at(&mut *tx, translator_task.id, t0).await;
	let translator_run_id = Uuid::new_v4();
	insert_test_run(
		&mut *tx,
		translator_run_id,
		tenant,
		&store.deployment,
		translator_task.id,
		card.id,
		&node,
		t0,
	)
	.await;

	let collector_task = create_task(
		&store,
		&mut tx,
		card.id,
		"collector",
		"Collect results",
		Some(root_task.id),
		"alice",
	)
	.await;
	set_task_created_at(&mut *tx, collector_task.id, t0).await;
	let collector_run_id = Uuid::new_v4();
	insert_test_run(
		&mut *tx,
		collector_run_id,
		tenant,
		&store.deployment,
		collector_task.id,
		card.id,
		&node,
		t0,
	)
	.await;

	let completion_msg = MessageRecord::insert_completion_fixture(
		&mut *tx,
		&child_1,
		"reader",
		"ocr-p1-done",
		None,
		&Completion {
			message_id: Uuid::new_v4(),
			text: "SECRET_PAGE_OUTPUT".into(),
			report: vec![],
			verdict: None,
			outcome: Some(TaskOutcome::Done),
			outcome_reason: None,
			harness_failure: None,
			fold: None,
			external_agent_signal: None,
			attachments: vec![],
			deliverable: Deliverable::default(),
		},
		&DeploymentCapacity::default(),
	)
	.await
	.unwrap();

	let doc = json!({
		"participants": [
			{"id": "feeder", "agent": "feeder@1.0.0", "why": "Submits work"},
			{"id": "reader", "agent": "reader@1.0.0", "why": "Reads"},
			{"id": "reviewer", "agent": "reviewer@1.0.0", "why": "Reviews"},
			{"id": "translator", "agent": "translator@1.0.0", "why": "Translates"},
			{"id": "collector", "agent": "collector@1.0.0", "why": "Collects"}
		],
		"threads": [
			{
				"id": "intake",
				"why": "Feeder enters queue",
				"participants": ["feeder", "reader"],
				"writers": ["feeder"],
				"ask": [],
				"pass": [["feeder", "reader"]]
			},
			{
				"id": "review",
				"why": "Reader passes to reviewer",
				"participants": ["reader", "reviewer"],
				"writers": ["reader", "reviewer"],
				"ask": [],
				"pass": [["reader", "reviewer"]]
			},
			{
				"id": "delivery",
				"why": "Reviewer passes to downstream recipients",
				"participants": ["reviewer", "translator", "collector"],
				"writers": ["reviewer"],
				"ask": [],
				"pass": [["reviewer", "translator"], ["reviewer", "collector"]]
			}
		],
		"load_balancing": [
			{
				"queue": "ocr",
				"why": "Isolate OCR pages",
				"members": ["reader", "reviewer"],
				"completion_criteria": "Accurate OCR"
			}
		],
		"entry_points": ["feeder"],
		"exit_points": ["translator", "collector"],
		"why_entry_exit": "Feeder submits and recipients decide."
	});
	// Replay checks the Run which authored the Topology before disclosing
	// deliveries. Use the Root Task's Run, as the Conductor does on apply.
	let conductor_run_id = Uuid::new_v4();
	insert_test_run(
		&mut *tx,
		conductor_run_id,
		tenant,
		&store.deployment,
		root_task.id,
		card.id,
		&node,
		t0,
	)
	.await;
	crate::apps::execution::models::event_records::append(
		&mut *tx,
		Some(card.id),
		"topology.updated",
		json!({
			"run_id": conductor_run_id,
			"revision": 1,
			"links": {},
			"reasons": [],
			"document": doc,
			"runs": {
				"translator": translator_run_id,
				"collector": collector_run_id,
			}
		}),
	)
	.await
	.unwrap();

	let d_trans: DeliveryView = serde_json::from_value(json!({
		"recipient": "translator",
		"state": "accepted",
		"version": 1,
		"evidence": "verified"
	}))
	.unwrap();
	let d_col_undecided: DeliveryView = serde_json::from_value(json!({
		"recipient": "collector",
		"state": "undecided",
		"version": 0,
		"evidence": "verified"
	}))
	.unwrap();
	let d_col_hold: DeliveryView = serde_json::from_value(json!({
		"recipient": "collector",
		"state": "on_hold",
		"version": 1,
		"reason": "unconfirmed_reply",
		"evidence": "verified"
	}))
	.unwrap();
	let d_col_rejected: DeliveryView = serde_json::from_value(json!({
		"recipient": "collector",
		"state": "rejected",
		"version": 2,
		"reason": "mismatch",
		"evidence": "verified"
	}))
	.unwrap();

	let mut summary = WorkQueueSummary {
		capacity_waiting: false,
		queue: "ocr".into(),
		current_wave: Some("wave-1".into()),
		total: 1,
		pending: 0,
		running: 0,
		waiting_outage: 0,
		completed: 1,
		failed: 0,
		fold_conflicts: 0,
		cancelled: 0,
		current_concurrency: 0,
		max_concurrency: Some(2),
		circuit_broken: false,
		intervention_hold: None,
		breaker_hold: None,
		pilot: None,
		sign_in_hold: None,
		outage_hold: None,
		profile_holds: Vec::new(),
		evidence_gates_retired: false,
		items: vec![ManifestEntry {
			wave_name: Some("Pages".into()),
			attempts: 1,
			wait_reason: None,
			revision: Some(1),
			participants: vec![
				QueueParticipant {
					id: "reader".into(),
					task_id: Some(child_1.id),
					status: "completed".into(),
					wait_reason: None,
				},
				QueueParticipant {
					id: "reviewer".into(),
					task_id: Some(reviewer_1.id),
					status: "completed".into(),
					wait_reason: None,
				},
			],
			deliveries: vec![d_trans.clone(), d_col_undecided.clone()],
			follow_ups: vec![],
			history: vec![QueueEvent {
				seq: 1,
				operation: "deliver".into(),
				from: Some("reviewer".into()),
				to: Some("translator,collector".into()),
				thread: Some("delivery".into()),
				round: None,
				request_id: None,
				reason: None,
			}],
			topology: None,
			item_id: "p1".into(),
			wave: "wave-1".into(),
			status: QueueItemStatus::Completed,
			output_dir: "/work/queues/ocr/p1/".into(),
			child_task_id: Some(child_1.id),
			summary: Some("SECRET_PAGE_OUTPUT".into()),
			error: None,
			acp: None,
		}],
	};

	record_queues(&mut *tx, card.id, vec![summary.clone()])
		.await
		.unwrap();

	// Only delivery decision changes -> must still emit historical delta!
	summary.items[0].deliveries = vec![d_trans.clone(), d_col_hold.clone()];
	record_queues(&mut *tx, card.id, vec![summary.clone()])
		.await
		.unwrap();
	// Identical repeat must be skipped.
	record_queues(&mut *tx, card.id, vec![summary.clone()])
		.await
		.unwrap();

	// Correction to rejected -> must emit another historical delta.
	summary.items[0].deliveries = vec![d_trans.clone(), d_col_rejected.clone()];
	record_queues(&mut *tx, card.id, vec![summary.clone()])
		.await
		.unwrap();

	tx.commit().await.unwrap();
	let mut tx = store.pool.begin(&tenancy).await.unwrap();
	let stored_events: Vec<Event> = crate::database::query_as(
		&Query::select()
			.column(ColumnRef::Asterisk)
			.from(Alias::new("events"))
			.and_where(Expr::col("thread_id").eq(Expr::value(card.id)))
			.and_where(Expr::col("kind").eq(work_queues::QUEUE_EVENT_KIND))
			.order_by(Alias::new("sequence"), Order::Asc)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(&mut *tx)
	.await
	.unwrap();
	assert_eq!(stored_events.len(), 3);
	for ev in &stored_events {
		let raw = ev.data.to_string();
		assert!(!raw.contains("SECRET_PAGE_OUTPUT"));
		assert!(!raw.contains("delivery_ref"));
		assert!(!raw.contains("explanation"));
	}
	tx.commit().await.unwrap();

	// Alice sees all historical frames with exact delivery states as of each frame.
	let mut alice_access = Access::begin(&store, &alice).await.unwrap();
	let alice_page = history(
		&mut alice_access,
		card.id,
		HistoryQuery {
			cursor: None,
			limit: Some(50),
		},
	)
	.await;
	let alice_page = alice_access.finish(alice_page).await.unwrap();
	let q_marks: Vec<_> = alice_page
		.events
		.iter()
		.filter(|m| m.kind != "topology_update")
		.collect();
	assert_eq!(q_marks.len(), 3);
	assert!(q_marks.iter().all(|mark| mark.snapshot.topology.is_some()));
	assert_eq!(
		q_marks[0].snapshot.work_queues[0].items[0].deliveries,
		vec![d_trans.clone(), d_col_undecided]
	);
	assert_eq!(
		q_marks[1].snapshot.work_queues[0].items[0].deliveries,
		vec![d_trans.clone(), d_col_hold]
	);
	assert_eq!(
		q_marks[2].snapshot.work_queues[0].items[0].deliveries,
		vec![d_trans.clone(), d_col_rejected.clone()]
	);

	// 1. Deny bob access to source_dep (source dependency of child_1): hide ALL deliveries.
	let hide_source_dep = serde_json::from_value(json!({
		"tenant": tenant,
		"subjects": {"alice": {"kind": "user"}, "bob": {"kind": "user"}},
		"policies": [
			{
				"id": "all",
				"effect": "allow",
				"subjects": {"any": true},
				"actions": ["*"],
				"resources": {"kinds": ["*"]}
			},
			{
				"id": "hide-source-dep",
				"effect": "deny",
				"subjects": {"ids": ["bob"]},
				"actions": ["task.read"],
				"resources": {"kinds": ["task"], "ids": [source_dep.id.to_string()]}
			}
		]
	}))
	.unwrap();
	authorization
		.replace(tenant, 1, hide_source_dep, "fixture")
		.await
		.unwrap();

	let mut bob_access = Access::begin(&store, &bob).await.unwrap();
	let mut live = [summary.clone()];
	super::filter_current_queues(&mut bob_access, &mut live)
		.await
		.unwrap();
	assert!(live[0].items[0].deliveries.is_empty());
	let bob_page = history(
		&mut bob_access,
		card.id,
		HistoryQuery {
			cursor: None,
			limit: Some(50),
		},
	)
	.await;
	let bob_page = bob_access.finish(bob_page).await.unwrap();
	for mark in bob_page
		.events
		.iter()
		.filter(|m| m.kind != "topology_update")
	{
		assert!(mark.snapshot.work_queues[0].items[0].deliveries.is_empty());
	}

	// 2. Deny bob access to completion_msg: hide ALL deliveries.
	let hide_completion = serde_json::from_value(json!({
		"tenant": tenant,
		"subjects": {"alice": {"kind": "user"}, "bob": {"kind": "user"}},
		"policies": [
			{
				"id": "all",
				"effect": "allow",
				"subjects": {"any": true},
				"actions": ["*"],
				"resources": {"kinds": ["*"]}
			},
			{
				"id": "hide-completion",
				"effect": "deny",
				"subjects": {"ids": ["bob"]},
				"actions": ["message.read"],
				"resources": {"kinds": ["message"], "ids": [completion_msg.id.to_string()]}
			}
		]
	}))
	.unwrap();
	authorization
		.replace(tenant, 2, hide_completion, "fixture")
		.await
		.unwrap();

	let mut bob_access = Access::begin(&store, &bob).await.unwrap();
	let mut live = [summary.clone()];
	super::filter_current_queues(&mut bob_access, &mut live)
		.await
		.unwrap();
	assert!(live[0].items[0].deliveries.is_empty());
	let bob_page = history(
		&mut bob_access,
		card.id,
		HistoryQuery {
			cursor: None,
			limit: Some(50),
		},
	)
	.await;
	let bob_page = bob_access.finish(bob_page).await.unwrap();
	assert!(
		bob_page.events.last().unwrap().snapshot.work_queues[0].items[0]
			.deliveries
			.is_empty()
	);

	// 3. Deny bob access only to recipient `collector`'s Task: hide `collector`, keep `translator`.
	let hide_collector = serde_json::from_value(json!({
		"tenant": tenant,
		"subjects": {"alice": {"kind": "user"}, "bob": {"kind": "user"}},
		"policies": [
			{
				"id": "all",
				"effect": "allow",
				"subjects": {"any": true},
				"actions": ["*"],
				"resources": {"kinds": ["*"]}
			},
			{
				"id": "hide-collector",
				"effect": "deny",
				"subjects": {"ids": ["bob"]},
				"actions": ["task.read"],
				"resources": {"kinds": ["task"], "ids": [collector_task.id.to_string()]}
			}
		]
	}))
	.unwrap();
	authorization
		.replace(tenant, 3, hide_collector, "fixture")
		.await
		.unwrap();

	let mut bob_access = Access::begin(&store, &bob).await.unwrap();
	let mut live = [summary.clone()];
	super::filter_current_queues(&mut bob_access, &mut live)
		.await
		.unwrap();
	assert_eq!(live[0].items[0].deliveries, vec![d_trans.clone()]);
	let bob_page = history(
		&mut bob_access,
		card.id,
		HistoryQuery {
			cursor: None,
			limit: Some(50),
		},
	)
	.await;
	let bob_page = bob_access.finish(bob_page).await.unwrap();
	for mark in bob_page
		.events
		.iter()
		.filter(|m| m.kind != "topology_update")
	{
		assert_eq!(
			mark.snapshot.work_queues[0].items[0].deliveries,
			vec![d_trans.clone()]
		);
	}

	// 4. Restore bob's access: current checks expose both deliveries again.
	let restore_all = serde_json::from_value(json!({
		"tenant": tenant,
		"subjects": {"alice": {"kind": "user"}, "bob": {"kind": "user"}},
		"policies": [
			{
				"id": "all",
				"effect": "allow",
				"subjects": {"any": true},
				"actions": ["*"],
				"resources": {"kinds": ["*"]}
			}
		]
	}))
	.unwrap();
	authorization
		.replace(tenant, 4, restore_all, "fixture")
		.await
		.unwrap();

	let mut bob_access = Access::begin(&store, &bob).await.unwrap();
	let mut live = [summary.clone()];
	work_queues::filter_current_queues_for_card(&mut bob_access, card.id, &mut live)
		.await
		.unwrap();
	assert_eq!(
		live[0].items[0].deliveries,
		vec![d_trans.clone(), d_col_rejected.clone()]
	);
	let bob_page = history(
		&mut bob_access,
		card.id,
		HistoryQuery {
			cursor: None,
			limit: Some(50),
		},
	)
	.await;
	let bob_page = bob_access.finish(bob_page).await.unwrap();
	assert_eq!(
		bob_page.events.last().unwrap().snapshot.work_queues[0].items[0].deliveries,
		vec![d_trans, d_col_rejected]
	);
}
