use super::*;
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
	NewTask,
	capacity::DeploymentCapacity,
	deliverable::{Completion, Deliverable},
	goal::TaskOutcome,
	nodes::{DeploymentId, NodeName},
	topology::work_queue::{
		AcpItemMetadata, FileDigest, ManifestEntry, QueueEvent, QueueItemStatus, QueueParticipant,
		WorkQueueSummary,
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
	let alice_cred = authorization
		.issue_credential(tenant, "alice", 3600, "fixture")
		.await
		.unwrap();
	let bob_cred = authorization
		.issue_credential(tenant, "bob", 3600, "fixture")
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

#[rstest]
#[tokio::test]
async fn record_queues_writes_safe_deltas_and_replay_reconstructs_with_live_access(
	#[from(database)] database: DatabaseFuture,
) {
	let database = database.await;
	let tenant = "replay-wq";
	let (tenancy, store, authorization, alice, bob) =
		setup_store_and_users(&database, tenant).await;
	let node = NodeName::derived(tenant);

	let mut tx = store.pool.begin(&tenancy).await.unwrap();
	let scratch_space_id: Uuid = native::query_scalar(
		&Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("scratch_spaces"))
			.and_where(Expr::col("tenant").eq(tenant))
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut *tx)
	.await
	.unwrap();

	let card = store
		.create_thread_in(
			&mut tx,
			ThreadInsert {
				card_thread_id: None,
				id: Uuid::new_v4(),
				tenant,
				node: &node,
				title: "OCR Card",
				scratch_space_id,
				created_by: "alice",
			},
		)
		.await
		.unwrap();
	native::query(
		&Query::update()
			.table(Alias::new("threads"))
			.value(Alias::new("conducted"), true)
			.and_where(Expr::col("id").eq(Expr::value(card.id)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await
	.unwrap();

	let root_task = store
		.create_task_in(
			&mut tx,
			card.id,
			&NewTask {
				task_model: None,
				title: "Conductor".into(),
				description: "Coordinate OCR".into(),
				goal: None,
				requirements: json!({}),
				dependencies: vec![],
				parent_id: None,
			},
			"alice",
			None,
		)
		.await
		.unwrap();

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
				dependencies: vec![],
				parent_id: Some(root_task.id),
			},
			"alice",
			None,
		)
		.await
		.unwrap();

	let child_2 = store
		.create_task_in(
			&mut tx,
			card.id,
			&NewTask {
				task_model: None,
				title: "ocr/p2".into(),
				description: "Process p2".into(),
				goal: None,
				requirements: json!({}),
				dependencies: vec![],
				parent_id: Some(root_task.id),
			},
			"alice",
			None,
		)
		.await
		.unwrap();

	let reviewer_1 = store
		.create_task_in(
			&mut tx,
			card.id,
			&NewTask {
				task_model: None,
				title: "reviewer/p1".into(),
				description: "Review p1".into(),
				goal: None,
				requirements: json!({}),
				dependencies: vec![],
				parent_id: Some(child_1.id),
			},
			"alice",
			None,
		)
		.await
		.unwrap();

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
		sign_in_hold: None,
		outage_hold: None,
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

	let completion_msg = MessageRecord::append_completion(
		&mut *tx,
		&child_1,
		"reader",
		"ocr-p1-done",
		None,
		&Completion {
			message_id: Uuid::new_v4(),
			text: "SECRET_OCR_PAGE_1_OUTPUT".into(),
			verdict: None,
			outcome: Some(TaskOutcome::Done),
			outcome_reason: None,
			harness_failure: None,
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
		sign_in_hold: None,
		outage_hold: None,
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
	let scratch_space_id: Uuid = native::query_scalar(
		&Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("scratch_spaces"))
			.and_where(Expr::col("tenant").eq(tenant))
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut *tx)
	.await
	.unwrap();

	let card = store
		.create_thread_in(
			&mut tx,
			ThreadInsert {
				card_thread_id: None,
				id: Uuid::new_v4(),
				tenant,
				node: &node,
				title: "Holds Card",
				scratch_space_id,
				created_by: "alice",
			},
		)
		.await
		.unwrap();
	native::query(
		&Query::update()
			.table(Alias::new("threads"))
			.value(Alias::new("conducted"), true)
			.and_where(Expr::col("id").eq(Expr::value(card.id)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await
	.unwrap();

	let failed_task = store
		.create_task_in(
			&mut tx,
			card.id,
			&NewTask {
				task_model: None,
				title: "ocr/p1".into(),
				description: "Process p1".into(),
				goal: None,
				requirements: json!({}),
				dependencies: vec![],
				parent_id: None,
			},
			"alice",
			None,
		)
		.await
		.unwrap();

	let err_msg = MessageRecord::append_completion(
		&mut *tx,
		&failed_task,
		"reader",
		"ocr-p1-fail",
		None,
		&Completion {
			message_id: Uuid::new_v4(),
			text: "PRIVATE_FAILURE_TRACE".into(),
			verdict: None,
			outcome: Some(TaskOutcome::CouldNot),
			outcome_reason: None,
			harness_failure: None,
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
		sign_in_hold: None,
		outage_hold: Some(aidash_domain::topology::work_queue::SharedOutageHold {
			dependency_scope: "acp:alice:claude_code".into(),
			reason: "quota window exhausted".into(),
			reset_at: None,
			metered_fallback_forbidden: true,
		}),
		items: vec![ManifestEntry {
			wave_name: None,
			attempts: 2,
			wait_reason: None,
			revision: Some(1),
			participants: vec![],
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

async fn insert_test_run(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	run_id: Uuid,
	tenant: &str,
	task_id: Uuid,
	thread_id: Uuid,
	node: &NodeName,
	created_at: chrono::DateTime<Utc>,
) {
	native::query(
		&Query::insert()
			.into_table(Alias::new("task_executions"))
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
				node.as_str().to_owned().into_value(),
				node.as_str().to_owned().into_value(),
				created_at.into_value(),
				"fixture".into_value(),
				"1.0.0".into_value(),
			])
			.to_string(PostgresQueryBuilder),
	)
	.execute(tx)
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
	let scratch_space_id: Uuid = native::query_scalar(
		&Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("scratch_spaces"))
			.and_where(Expr::col("tenant").eq(tenant))
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut *tx)
	.await
	.unwrap();

	let card = store
		.create_thread_in(
			&mut tx,
			ThreadInsert {
				card_thread_id: None,
				id: Uuid::new_v4(),
				tenant,
				node: &node,
				title: "Multi-Run Replay Card",
				scratch_space_id,
				created_by: "alice",
			},
		)
		.await
		.unwrap();
	native::query(
		&Query::update()
			.table(Alias::new("threads"))
			.value(Alias::new("conducted"), true)
			.and_where(Expr::col("id").eq(Expr::value(card.id)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await
	.unwrap();

	let root_task = store
		.create_task_in(
			&mut tx,
			card.id,
			&NewTask {
				task_model: None,
				title: "Conductor".into(),
				description: "Coordinate runs".into(),
				goal: None,
				requirements: json!({}),
				dependencies: vec![],
				parent_id: None,
			},
			"alice",
			None,
		)
		.await
		.unwrap();

	let child_2 = store
		.create_task_in(
			&mut tx,
			card.id,
			&NewTask {
				task_model: None,
				title: "ocr/p2".into(),
				description: "Process p2".into(),
				goal: None,
				requirements: json!({}),
				dependencies: vec![],
				parent_id: Some(root_task.id),
			},
			"alice",
			None,
		)
		.await
		.unwrap();

	let t0 = Utc::now();
	let run_1 = Uuid::new_v4();
	let run_2 = Uuid::new_v4();
	let run_3 = Uuid::new_v4();

	insert_test_run(&mut *tx, run_1, tenant, root_task.id, card.id, &node, t0).await;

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
		sign_in_hold: None,
		outage_hold: None,
		items: vec![ManifestEntry {
			wave_name: Some("Wave 1".into()),
			attempts: 1,
			wait_reason: None,
			revision: Some(1),
			participants: vec![],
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
	insert_test_run(
		&mut *tx,
		run_2,
		tenant,
		root_task.id,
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
		sign_in_hold: None,
		outage_hold: None,
		items: vec![ManifestEntry {
			wave_name: Some("Wave 2".into()),
			attempts: 0,
			wait_reason: None,
			revision: Some(2),
			participants: vec![],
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
	insert_test_run(
		&mut *tx,
		run_3,
		tenant,
		root_task.id,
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
	let scratch_space_id: Uuid = native::query_scalar(
		&Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("scratch_spaces"))
			.and_where(Expr::col("tenant").eq(tenant))
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut *tx)
	.await
	.unwrap();

	let card = store
		.create_thread_in(
			&mut tx,
			ThreadInsert {
				card_thread_id: None,
				id: Uuid::new_v4(),
				tenant,
				node: &node,
				title: "Participant Revocation Card",
				scratch_space_id,
				created_by: "alice",
			},
		)
		.await
		.unwrap();
	native::query(
		&Query::update()
			.table(Alias::new("threads"))
			.value(Alias::new("conducted"), true)
			.and_where(Expr::col("id").eq(Expr::value(card.id)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await
	.unwrap();

	let root_task = store
		.create_task_in(
			&mut tx,
			card.id,
			&NewTask {
				task_model: None,
				title: "Conductor".into(),
				description: "Coordinate".into(),
				goal: None,
				requirements: json!({}),
				dependencies: vec![],
				parent_id: None,
			},
			"alice",
			None,
		)
		.await
		.unwrap();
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
				dependencies: vec![],
				parent_id: Some(root_task.id),
			},
			"alice",
			None,
		)
		.await
		.unwrap();
	let reviewer_1 = store
		.create_task_in(
			&mut tx,
			card.id,
			&NewTask {
				task_model: None,
				title: "reviewer/p1".into(),
				description: "Review p1".into(),
				goal: None,
				requirements: json!({}),
				dependencies: vec![],
				parent_id: Some(child_1.id),
			},
			"alice",
			None,
		)
		.await
		.unwrap();
	let reviewer_2 = store
		.create_task_in(
			&mut tx,
			card.id,
			&NewTask {
				task_model: None,
				title: "reviewer/p_partial".into(),
				description: "Review partial".into(),
				goal: None,
				requirements: json!({}),
				dependencies: vec![],
				parent_id: Some(root_task.id),
			},
			"alice",
			None,
		)
		.await
		.unwrap();

	let child_msg = MessageRecord::append_completion(
		&mut **tx,
		&child_1,
		"reader",
		"p1-done",
		None,
		&Completion {
			message_id: Uuid::new_v4(),
			text: "SECRET_ITEM_SUMMARY".into(),
			verdict: None,
			outcome: Some(TaskOutcome::Done),
			outcome_reason: None,
			harness_failure: None,
			attachments: vec![],
			deliverable: Deliverable::default(),
		},
		&DeploymentCapacity::default(),
	)
	.await
	.unwrap();
	let rev_msg_1 = MessageRecord::append_completion(
		&mut **tx,
		&reviewer_1,
		"reviewer",
		"rev-1-fail",
		None,
		&Completion {
			message_id: Uuid::new_v4(),
			text: "SECRET_REVIEWER_FAIL".into(),
			verdict: None,
			outcome: Some(TaskOutcome::CouldNot),
			outcome_reason: Some("SECRET_REVIEWER_FAIL".into()),
			harness_failure: None,
			attachments: vec![],
			deliverable: Deliverable::default(),
		},
		&DeploymentCapacity::default(),
	)
	.await
	.unwrap();
	let rev_msg_2 = MessageRecord::append_completion(
		&mut **tx,
		&reviewer_2,
		"reviewer",
		"rev-2-fail",
		None,
		&Completion {
			message_id: Uuid::new_v4(),
			text: "SECRET_PARTIAL_FAIL".into(),
			verdict: None,
			outcome: Some(TaskOutcome::CouldNot),
			outcome_reason: None,
			harness_failure: None,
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
		sign_in_hold: None,
		outage_hold: None,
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
	let stored_events: Vec<Event> = crate::database::query_as(
		&Query::select()
			.column(ColumnRef::Asterisk)
			.from(Alias::new("events"))
			.and_where(Expr::col("thread_id").eq(Expr::value(card.id)))
			.and_where(Expr::col("kind").eq(work_queues::QUEUE_EVENT_KIND))
			.order_by(Alias::new("sequence"), Order::Asc)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(&mut **tx)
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
