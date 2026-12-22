//! PostgreSQL tests for Task Settlement persistence, RLS isolation,
//! prose-free AuthorizedResume (#1621), #1736 disclosure, and #1952 abandonment
//! reconciliation across crash windows.
use super::Store;
use super::targeted_leases::run_fixtures::{self, run};
use crate::apps::execution::models::{
	Run as Record,
	states::{RunControl, RunPhase},
};
use crate::apps::execution::repositories::settlement::SettlementRepository;
use crate::apps::execution::tests::native_database::{DatabaseFixture, database};
use crate::apps::workspaces::repositories::goals;
use crate::domain::{NewTask, RecoveryState, RunState, Task, TaskStatus, TerminalState};
use aidash_application::{
	ports::settlement::SettlementRepository as _, settlement_mappers::map_application_error,
	tenancy::TenancyScope,
};
use aidash_domain::settlement::{
	AttemptId, BoundaryFailure, CancelReason, ExternalEffectAcknowledgement, ForbiddenReason,
	NonEmptyReason, ProviderFailureCode, RetryClass, RunDisposition, SettlementId,
	SettlementOutcome, SettlementRecord, TerminalTransition, UnrecordedCallRecord,
};
use chrono::{Duration, Utc};
use reinhardt::db::orm::Model;
use rstest::rstest;
use serde_json::json;
use uuid::Uuid;

async fn setup_store(database: &DatabaseFixture) -> (Store, TenancyScope, tempfile::TempDir) {
	let acme = database.tenant("acme").await;
	let mut store = Store::from_pool(
		database.connection.clone().into_postgres().unwrap(),
		aidash_domain::nodes::DeploymentId::parse("aidash://settlements-test").unwrap(),
	)
	.await
	.unwrap();
	let blobs = tempfile::tempdir().unwrap();
	let mut profile = (*store.capabilities.0).clone();
	profile.storage = blobs.path().join("storage");
	store.capabilities = crate::capabilities::Runtime::new(profile)
		.unwrap()
		.with_blob_store(std::sync::Arc::new(
			aidash_integrations::blob_store::LocalBlobStore::new(blobs.path()).unwrap(),
		));
	sqlx::query(
		"INSERT INTO authorization_bundles (tenant, revision, document) VALUES ('acme', 1, '{}'::jsonb) ON CONFLICT DO NOTHING",
	)
	.execute(store.pool.fixture_driver())
	.await
	.unwrap();
	(store, acme, blobs)
}

fn new_task(title: &str, goal: Option<&str>, parent_id: Option<Uuid>) -> NewTask {
	serde_json::from_value(json!({
		"title": title,
		"description": "test task",
		"goal": goal,
		"parent_id": parent_id,
		"requirements": {},
		"dependencies": [],
	}))
	.unwrap()
}

async fn insert_running_run(
	database: &DatabaseFixture,
	store: &Store,
	run_template: Record,
	task: &Task,
	worker: Uuid,
) -> (Uuid, String) {
	let state = RunState::ToolCall(Box::default());
	let owner = format!("{}#agent/1", store.deployment.as_str());
	let record = Record {
		task_id: task.id,
		thread_id: task.thread_id,
		phase: serde_json::from_value::<RunPhase>(json!(state.phase())).unwrap(),
		control: RunControl::Active,
		pending: run_fixtures::pending(state, RecoveryState::default()).into(),
		lease_owner: Some(worker),
		lease_until: Some(Utc::now() + Duration::minutes(5)),
		..run_template
	};
	let mut db = database.lease.handle();
	Record::objects()
		.create_with_conn(&mut db, &record)
		.await
		.unwrap();
	sqlx::query(
		"UPDATE tasks SET status = 'RUNNING', owner = $1, revision = revision + 1 WHERE id = $2",
	)
	.bind(&owner)
	.bind(task.id)
	.execute(store.pool.fixture_driver())
	.await
	.unwrap();
	(record.id, owner)
}

#[rstest]
#[tokio::test]
async fn settlement_record_persists_with_rls_and_idempotent_replay_and_ack(
	#[future] database: DatabaseFixture,
) {
	let database = database.await;
	let (store, acme, _blobs) = setup_store(&database).await;
	let other = database.tenant("other").await;
	let repo = SettlementRepository {
		store: store.clone(),
	};

	let call = UnrecordedCallRecord {
		invocation_id: Uuid::now_v7(),
		tool: "workspace_write".into(),
		moved_on: false,
	};
	let attempt = AttemptId::new();
	let settlement_id = SettlementId::new();
	let record = SettlementRecord::new(
		settlement_id,
		SettlementOutcome::RunAttempt {
			task_id: Uuid::now_v7(),
			run_id: Uuid::now_v7(),
			attempt_id: attempt,
			disposition: RunDisposition::Failed {
				failure: BoundaryFailure::Provider(ProviderFailureCode::SummaryStageRejected),
			},
		},
		vec![],
		vec![],
		vec![call.clone()],
		None,
		Utc::now(),
	)
	.unwrap();
	let transition = TerminalTransition::from_settlement(record.clone()).unwrap();

	let saved = repo.record_transition(&acme, &transition).await.unwrap();
	assert_eq!(saved.id(), settlement_id);

	// Idempotent replay with the same attempt_id returns the original row.
	let duplicate = SettlementRecord::new(
		SettlementId::new(),
		record.outcome().clone(),
		vec![],
		vec![],
		vec![],
		None,
		Utc::now(),
	)
	.unwrap();
	let replayed = repo
		.record_transition(
			&acme,
			&TerminalTransition::from_settlement(duplicate).unwrap(),
		)
		.await
		.unwrap();
	assert_eq!(replayed.id(), settlement_id);
	assert_eq!(replayed.unrecorded_calls(), std::slice::from_ref(&call));

	// RLS isolates the record from another Tenant.
	assert!(repo.by_id(&other, settlement_id).await.unwrap().is_none());

	// Unknown invocation_id is rejected.
	let bogus_ack = ExternalEffectAcknowledgement {
		invocation_id: Uuid::now_v7(),
		acknowledged_by: "alice".into(),
		acknowledged_at: Utc::now(),
		note: NonEmptyReason::parse("checked external system").unwrap(),
	};
	assert!(
		repo.acknowledge_external_effect(&acme, settlement_id, &bogus_ack)
			.await
			.is_err()
	);

	// Valid acknowledgement appends separately without mutating unrecorded_calls.
	let ack = ExternalEffectAcknowledgement {
		invocation_id: call.invocation_id,
		acknowledged_by: "alice".into(),
		acknowledged_at: Utc::now(),
		note: NonEmptyReason::parse("Verified no duplicate write landed").unwrap(),
	};
	repo.acknowledge_external_effect(&acme, settlement_id, &ack)
		.await
		.unwrap();
	let stored = repo.by_id(&acme, settlement_id).await.unwrap().unwrap();
	assert_eq!(stored.unrecorded_calls(), std::slice::from_ref(&call));
	assert_eq!(
		stored.effective_retry_class(
			&repo
				.acknowledgements_for(&acme, settlement_id)
				.await
				.unwrap()
		),
		RetryClass::SameGoalEligible
	);

	// Conflicting re-acknowledgement is rejected.
	let conflict = ExternalEffectAcknowledgement {
		note: NonEmptyReason::parse("different note").unwrap(),
		..ack
	};
	assert!(matches!(
		repo.acknowledge_external_effect(&acme, settlement_id, &conflict)
			.await,
		Err(aidash_application::Error::Conflict(_))
	));
}

#[test]
fn boundary_failure_disclosure_and_forbidden_http_body_preserve_adr_0120() {
	let app_err = aidash_application::Error::ForbiddenBecause(ForbiddenReason::ReadRecheckFailed);
	assert_eq!(app_err.to_string(), "forbidden");
	let mapped = map_application_error(&app_err);
	assert_eq!(
		mapped,
		BoundaryFailure::Authority(ForbiddenReason::ReadRecheckFailed)
	);
	assert_eq!(mapped.public_code(), "authority.denied");

	// External/model tier exposes only public_code + retry_class.
	let ext = mapped.disclose_external_or_model();
	assert_eq!(ext.public_code, "authority.denied");
	assert!(ext.same_node_failure.is_none());

	// Same-node without reveal_authority_reason still hides ForbiddenReason.
	let redacted =
		mapped.disclose_same_node_authorized(Some(Uuid::nil()), Some("hidden".into()), false);
	assert!(redacted.same_node_failure.is_none());
	assert!(redacted.scoped_detail.is_none());

	// Outward HTTP body stays identical ("forbidden") per ADR 0120.
	let server_err: crate::Error = app_err.into();
	let resp = server_err.http_response();
	assert_eq!(resp.status, reinhardt::StatusCode::FORBIDDEN);
	let body: serde_json::Value = serde_json::from_slice(&resp.body).unwrap();
	assert_eq!(body, json!({"error": "forbidden"}));
}

#[rstest]
#[tokio::test]
async fn prose_free_technical_retry_under_same_goal_and_guardrails(
	#[future] database: DatabaseFixture,
	run: Record,
) {
	let database = database.await;
	let (store, acme, _blobs) = setup_store(&database).await;
	let thread = store
		.create_thread(&acme, "alice", "Settlements")
		.await
		.unwrap();
	let task = store
		.create_task(
			&acme,
			thread.id,
			&new_task("Report", Some("Produce quarterly report"), None),
			"alice",
			None,
		)
		.await
		.unwrap();
	let worker = Uuid::new_v4();
	let (run_id, _) = insert_running_run(&database, &store, run, &task, worker).await;

	let mut run_state = store.run(&acme, run_id).await.unwrap();
	store
		.invocation_start(
			&acme,
			&run_state,
			worker,
			&format!("{run_id}:write"),
			"workspace_write",
			&json!({}),
			false,
		)
		.await
		.unwrap();

	// Fail the Run with zero Completion Messages (#1621).
	run_state.state = RunState::Failed(TerminalState {});
	run_state.error = Some("summary stage rejected".into());
	store
		.save_run(&acme, &run_state, worker, "execution.failed")
		.await
		.unwrap();
	sqlx::query("UPDATE tasks SET status = 'FAILED', revision = revision + 1 WHERE id = $1")
		.bind(task.id)
		.execute(store.pool.fixture_driver())
		.await
		.unwrap();
	let failed_task = store.task(&acme, task.id).await.unwrap();

	let repo = SettlementRepository {
		store: store.clone(),
	};
	let settled = repo.latest_for_task(&acme, task.id).await.unwrap().unwrap();
	assert_eq!(settled.completion_message_id(), None);
	assert_eq!(settled.unrecorded_calls().len(), 1);
	let unrec_id = settled.unrecorded_calls()[0].invocation_id;
	assert_eq!(
		settled.outcome().retry_class(),
		RetryClass::SameGoalEligible
	);
	assert_eq!(
		settled.effective_retry_class(&[]),
		RetryClass::RequiresHuman
	);

	// 1. Rejected while unrecorded_calls remain unacknowledged.
	let mut tx = store.pool.begin(&acme).await.unwrap();
	let denied = goals::change(
		tx.as_mut(),
		&failed_task,
		"alice",
		goals::Change {
			goal: failed_task.goal.clone(),
			expected_revision: failed_task.revision,
			resume: true,
			operation_id: Some(Uuid::from_u128(100)),
		},
	)
	.await;
	assert!(matches!(denied, Err(crate::Error::Conflict(_))));
	tx.rollback().await.unwrap();

	// 2. Rejected for unauthorized actor with ForbiddenReason::PolicyDenied.
	let mut tx = store.pool.begin(&acme).await.unwrap();
	let unauth = goals::change(
		tx.as_mut(),
		&failed_task,
		"mallory",
		goals::Change {
			goal: failed_task.goal.clone(),
			expected_revision: failed_task.revision,
			resume: true,
			operation_id: Some(Uuid::from_u128(101)),
		},
	)
	.await;
	assert!(matches!(
		unauth,
		Err(crate::Error::ForbiddenBecause(
			ForbiddenReason::PolicyDenied
		))
	));
	tx.rollback().await.unwrap();

	// 3. Rejected for stale revision.
	let mut tx = store.pool.begin(&acme).await.unwrap();
	let stale = goals::change(
		tx.as_mut(),
		&failed_task,
		"alice",
		goals::Change {
			goal: failed_task.goal.clone(),
			expected_revision: failed_task.revision - 1,
			resume: true,
			operation_id: Some(Uuid::from_u128(102)),
		},
	)
	.await;
	assert!(matches!(stale, Err(crate::Error::Conflict(_))));
	tx.rollback().await.unwrap();

	// 4. Acknowledge the unrecorded call and resume under the SAME Goal with zero prose messages.
	repo.acknowledge_external_effect(
		&acme,
		settled.id(),
		&ExternalEffectAcknowledgement {
			invocation_id: unrec_id,
			acknowledged_by: "alice".into(),
			acknowledged_at: Utc::now(),
			note: NonEmptyReason::parse("confirmed safe to retry").unwrap(),
		},
	)
	.await
	.unwrap();
	let op_id = Uuid::from_u128(103);
	let mut tx = store.pool.begin(&acme).await.unwrap();
	goals::change(
		tx.as_mut(),
		&failed_task,
		"alice",
		goals::Change {
			goal: failed_task.goal.clone(),
			expected_revision: failed_task.revision,
			resume: true,
			operation_id: Some(op_id),
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();

	let resumed_task = store.task(&acme, task.id).await.unwrap();
	assert_eq!(resumed_task.status, TaskStatus::Running);
	assert_eq!(resumed_task.revision, failed_task.revision + 1);
	let resumed_run = store.run(&acme, run_id).await.unwrap();
	assert_eq!(resumed_run.phase(), aidash_domain::RunPhase::Thinking);
	assert_eq!(
		resumed_run.context.goal_resume_settlement,
		Some(settled.id().as_uuid())
	);
	assert_eq!(resumed_run.context.goal_resume_operation, Some(op_id));
	assert_eq!(resumed_run.context.completion_attempt, 1);

	// 5. Idempotent replay with the prior expected_revision succeeds without double-bumping.
	let mut tx = store.pool.begin(&acme).await.unwrap();
	goals::change(
		tx.as_mut(),
		&resumed_task,
		"alice",
		goals::Change {
			goal: resumed_task.goal.clone(),
			expected_revision: failed_task.revision,
			resume: true,
			operation_id: Some(op_id),
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	assert_eq!(
		store
			.run(&acme, run_id)
			.await
			.unwrap()
			.context
			.completion_attempt,
		1
	);

	// 6. Cancelled settlement is permanently non-retryable.
	let cancel_settlement = SettlementRecord::new(
		SettlementId::new(),
		SettlementOutcome::RunAttempt {
			task_id: task.id,
			run_id,
			attempt_id: AttemptId::new(),
			disposition: RunDisposition::Cancelled {
				reason: CancelReason::RequesterCancelled,
			},
		},
		vec![],
		vec![],
		vec![],
		None,
		Utc::now() + Duration::seconds(10),
	)
	.unwrap();
	repo.record_transition(
		&acme,
		&TerminalTransition::from_settlement(cancel_settlement).unwrap(),
	)
	.await
	.unwrap();
	sqlx::query("UPDATE tasks SET status = 'FAILED', revision = revision + 1 WHERE id = $1")
		.bind(task.id)
		.execute(store.pool.fixture_driver())
		.await
		.unwrap();
	sqlx::query("UPDATE task_executions SET phase = 'FAILED' WHERE id = $1")
		.bind(run_id)
		.execute(store.pool.fixture_driver())
		.await
		.unwrap();
	let cancelled_task = store.task(&acme, task.id).await.unwrap();
	let mut tx = store.pool.begin(&acme).await.unwrap();
	let cancelled_resume = goals::change(
		tx.as_mut(),
		&cancelled_task,
		"alice",
		goals::Change {
			goal: cancelled_task.goal.clone(),
			expected_revision: cancelled_task.revision,
			resume: true,
			operation_id: Some(Uuid::from_u128(104)),
		},
	)
	.await;
	assert!(matches!(cancelled_resume, Err(crate::Error::Conflict(_))));
	tx.rollback().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn early_abandonment_survives_crash_window_into_settlement_and_completion_message(
	#[future] database: DatabaseFixture,
	run: Record,
) {
	let database = database.await;
	// Run on a 16 MiB stack to avoid debug-mode stack overflow in nested async completion futures
	// (matching journal_hybrid_cache.rs / tool_batches.rs).
	std::thread::Builder::new()
		.stack_size(16 * 1024 * 1024)
		.spawn(move || {
			tokio::runtime::Builder::new_current_thread()
				.enable_all()
				.build()
				.unwrap()
				.block_on(async move {
	let (store, acme, _blobs) = setup_store(&database).await;
	let thread = store
		.create_thread(&acme, "alice", "CrashWindow")
		.await
		.unwrap();
	let parent = store
		.create_task(
			&acme,
			thread.id,
			&new_task("Parent", None, None),
			"alice",
			None,
		)
		.await
		.unwrap();
	let worker = Uuid::new_v4();
	let (run_id, owner) = insert_running_run(&database, &store, run, &parent, worker).await;

	let early = store
		.create_task(
			&acme,
			thread.id,
			&new_task("Early", None, Some(parent.id)),
			"alice",
			None,
		)
		.await
		.unwrap();
	let late = store
		.create_task(
			&acme,
			thread.id,
			&new_task("Late", None, Some(parent.id)),
			"alice",
			None,
		)
		.await
		.unwrap();
	for child_id in [early.id, late.id] {
		sqlx::query("INSERT INTO authorization_task_origins (task_id, tenant, source_run_id, root_subject, subject_chain) VALUES ($1, 'acme', $2, 'alice', ARRAY['alice','fixture-agent'])")
			.bind(child_id)
			.bind(run_id)
			.execute(store.pool.fixture_driver())
			.await
			.unwrap();
	}

	// Commit early abandonment in Home DB (simulating AbandonAndWait before a worker crash).
	let abandoned_early = store
		.abandon_unassigned_for_run(&acme, parent.id, &owner, run_id, &[early.id])
		.await
		.unwrap();
	assert_eq!(abandoned_early, vec![early.id]);

	// Worker crashes and loses early_abandoned_tasks; completion arrives with plain "Done."
	// and only `late.id` in the completion-time abandon list.
	let completion = aidash_domain::deliverable::Completion::new(
		parent.id,
		"parent:complete",
		"Done.".into(),
		None,
	);
	store
		.complete_from_run(
			&acme,
			parent.id,
			&owner,
			"parent:complete",
			&completion,
			crate::store::Publication::by(run_id, false),
			None,
			&[late.id],
		)
		.await
		.unwrap();

	// Both early and late children record abandoned_by_run_id = run_id in Home DB.
	for child_id in [early.id, late.id] {
		let recorded: Option<Uuid> =
			sqlx::query_scalar("SELECT abandoned_by_run_id FROM tasks WHERE id = $1")
				.bind(child_id)
				.fetch_one(store.pool.fixture_driver())
				.await
				.unwrap();
		assert_eq!(recorded, Some(run_id));
	}

	// Completion Message includes both Early and Late exactly once.
	let body: String = sqlx::query_scalar(
		"SELECT content FROM messages WHERE idempotency_key = 'parent:complete'",
	)
	.fetch_one(store.pool.fixture_driver())
	.await
	.unwrap();
	assert!(body.contains("\"Early\""), "{body}");
	assert!(body.contains("\"Late\""), "{body}");
	assert_eq!(body.matches("\"Early\"").count(), 1, "{body}");
	assert_eq!(body.matches("\"Late\"").count(), 1, "{body}");

	// SettlementRecord records both children with accurate early_abandonment flags.
	let repo = SettlementRepository {
		store: store.clone(),
	};
	let settled = repo
		.latest_for_task(&acme, parent.id)
		.await
		.unwrap()
		.unwrap();
	assert_eq!(settled.abandoned_children().len(), 2);
	let early_rec = settled
		.abandoned_children()
		.iter()
		.find(|c| c.task_id == early.id)
		.unwrap();
	let late_rec = settled
		.abandoned_children()
		.iter()
		.find(|c| c.task_id == late.id)
		.unwrap();
	assert!(early_rec.early_abandonment);
	assert!(!late_rec.early_abandonment);
				});
		})
		.unwrap()
		.join()
		.unwrap();
}
