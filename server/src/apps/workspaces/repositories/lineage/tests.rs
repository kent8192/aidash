//! PostgreSQL tests for Deliverable lineage, Taint Disputes, scoped
//! TaintWaivers, explicit Replace invalidations, TaskPlanSnapshot/kanban taint
//! markers, closed-Root Correction Requests, Work Queue taint holds, RLS
//! isolation, and idempotent redelivery (ADR 0253 Sections 3 & 5.5, #1510).

use super::*;
use crate::apps::execution::test_database::{DatabaseFixture, database};
use crate::apps::identity::services::{
	access::Access,
	execution::conductor::{plan, taint},
};
use crate::apps::workspaces::models::Message;
use crate::apps::workspaces::repositories::{
	card_work::Silence, kanban, topology::test_fixtures::FixtureEnv,
};
use crate::database::fixture::AccessFixture as _;
use crate::database::test_root;
use aidash_domain::{
	NewTask,
	deliverable::{
		CLOSED_ROOT_CORRECTION, ClosedRootCorrectionRequest, Completion, CorrectionRequest,
		DriveVersionRef,
	},
	settlement::{
		AttemptId, ConfirmedResult, ConsumedInput, ConsumptionSource, DeliverableBinding,
		DeliverableId, DeliverableKind, NonEmptyReason, ProducedDeliverable, Sha256Digest,
		TaintDispute, TaintEvaluation,
	},
	threads::kanban::{Column, Cursors},
	topology::task_plan::{
		ActivePlan, Confirmation, Execution, PlanEntry, PlannedTask, TaskDependency,
	},
};
use chrono::Utc;
use rstest::rstest;
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

fn digest(ch: char) -> Sha256Digest {
	Sha256Digest::parse(&ch.to_string().repeat(64)).unwrap()
}

fn produced(
	producer_task: &str,
	attempt: AttemptId,
	ch: char,
) -> (DeliverableId, ProducedDeliverable) {
	let id = DeliverableId::new();
	let item = ProducedDeliverable::new(
		id,
		attempt,
		producer_task,
		DeliverableKind::DriveFile,
		Some(digest(ch)),
		Some(64),
	)
	.unwrap();
	(id, item)
}

fn planned_task(id: &str, deps: Vec<TaskDependency>) -> PlannedTask {
	PlannedTask {
		id: id.into(),
		parent: None,
		deliverable: format!("{id} deliverable"),
		completion_criteria: format!("{id} done"),
		required_byproducts: vec![],
		approvals: vec![],
		duty_observation: None,
		topology: None,
		dependencies: deps,
		fold_verification: None,
	}
}

async fn store_plan_json(
	tx: &mut crate::database::native::Transaction,
	thread_id: Uuid,
	plan: &ActivePlan,
) {
	let doc = json!({
		"plan": plan,
		"cards": {},
		"results": [],
		"proposals": [],
	});
	crate::database::lock_order::execute_row_update::<crate::domain::Thread>(
		&mut **tx,
		crate::database::lock_order::LockResource::Threads,
		thread_id,
		|update| {
			update
				.value(Alias::new("task_plan"), doc)
				.and_where(Expr::col("id").eq(Expr::value(thread_id)));
		},
	)
	.await
	.unwrap()
	.unwrap();
}

#[rstest]
#[tokio::test]
async fn multifile_correction_taints_only_targeted_file_consumer(
	#[future] database: DatabaseFixture,
) {
	let database = database.await;
	let env = FixtureEnv::new(&database, "lineage-multifile").await;
	let mut tx = env.begin().await;
	let (_card, root_run) = env.seed_conducted_card(&mut tx, "Multi-file").await;
	let root_task = root_run.task_id;
	let prod_attempt = AttemptId::new();
	let (d_a, p_a) = produced("producer", prod_attempt, 'a');
	let (d_b, p_b) = produced("producer", prod_attempt, 'b');
	record_produced_in(tx.as_mut(), &env.tenant, root_task, &p_a)
		.await
		.unwrap();
	record_produced_in(tx.as_mut(), &env.tenant, root_task, &p_b)
		.await
		.unwrap();

	let drive_id = Uuid::new_v4();
	record_binding_in(
		tx.as_mut(),
		&env.tenant,
		root_task,
		&DeliverableBinding::DriveVersion {
			deliverable_id: d_a,
			published_by: prod_attempt,
			drive_id,
			version: 1,
			normalized_path: "a.csv".into(),
			digest: digest('a'),
		},
	)
	.await
	.unwrap();
	record_binding_in(
		tx.as_mut(),
		&env.tenant,
		root_task,
		&DeliverableBinding::DriveVersion {
			deliverable_id: d_b,
			published_by: prod_attempt,
			drive_id,
			version: 1,
			normalized_path: "b.csv".into(),
			digest: digest('b'),
		},
	)
	.await
	.unwrap();

	// Single Message confirms both independently taintable deliverables.
	let msg_id = Uuid::new_v4();
	record_confirmed_result_in(
		tx.as_mut(),
		&env.tenant,
		root_task,
		&ConfirmedResult {
			message_id: msg_id,
			confirmed_by: "conductor".into(),
			deliverables: BTreeSet::from([d_a, d_b]),
		},
	)
	.await
	.unwrap();

	record_consumed_input_in(
		tx.as_mut(),
		&env.tenant,
		root_task,
		&ConsumedInput {
			consumer_attempt: AttemptId::new(),
			consumer_task: "consumer_a".into(),
			source: ConsumptionSource::TaskPlanDependency,
			deliverables: BTreeSet::from([d_a]),
		},
	)
	.await
	.unwrap();
	record_consumed_input_in(
		tx.as_mut(),
		&env.tenant,
		root_task,
		&ConsumedInput {
			consumer_attempt: AttemptId::new(),
			consumer_task: "consumer_b".into(),
			source: ConsumptionSource::TaskPlanDependency,
			deliverables: BTreeSet::from([d_b]),
		},
	)
	.await
	.unwrap();

	// Correction Request targeting only a.csv.
	let corr_task = Uuid::new_v4();
	let source_event = Uuid::new_v4();
	let created = apply_correction_request_in(
		tx.as_mut(),
		&env.tenant,
		source_event,
		corr_task,
		&[DriveVersionRef {
			drive_id,
			version: 1,
			paths: vec!["a.csv".into()],
		}],
		&[],
		&NonEmptyReason::parse("a.csv had corrupted header").unwrap(),
		Utc::now(),
	)
	.await
	.unwrap();
	assert_eq!(created.len(), 1);
	assert_eq!(created[0].1.deliverable_id, d_a);

	let eval_a = verify_unblocked_dispatch_in(
		tx.as_mut(),
		&env.tenant,
		root_task,
		"consumer_a",
		&BTreeSet::from([d_a]),
	)
	.await
	.unwrap();
	assert!(matches!(eval_a, TaintEvaluation::Blocked { .. }));

	let eval_b = verify_unblocked_dispatch_in(
		tx.as_mut(),
		&env.tenant,
		root_task,
		"consumer_b",
		&BTreeSet::from([d_b]),
	)
	.await
	.unwrap();
	assert_eq!(eval_b, TaintEvaluation::Clear);
	tx.commit().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn replace_empty_creates_zero_taints_and_explicit_taints_only_named(
	#[future] database: DatabaseFixture,
) {
	let database = database.await;
	let env = FixtureEnv::new(&database, "lineage-replace").await;
	let mut tx = env.begin().await;
	let (_card, root_run) = env.seed_conducted_card(&mut tx, "Replace").await;
	let root_task = root_run.task_id;
	let attempt = AttemptId::new();
	let (d1, p1) = produced("producer", attempt, '1');
	let (d2, p2) = produced("producer", attempt, '2');
	record_produced_in(tx.as_mut(), &env.tenant, root_task, &p1)
		.await
		.unwrap();
	record_produced_in(tx.as_mut(), &env.tenant, root_task, &p2)
		.await
		.unwrap();

	let reason = NonEmptyReason::parse("Plan refinement").unwrap();
	let none_created = apply_replace_in(
		tx.as_mut(),
		&env.tenant,
		root_task,
		"producer",
		&[],
		Uuid::new_v4(),
		&reason,
		Utc::now(),
	)
	.await
	.unwrap();
	assert!(none_created.is_empty());
	assert!(
		load_graph_in(tx.as_mut(), &env.tenant, root_task)
			.await
			.unwrap()
			.taints()
			.is_empty()
	);

	let explicit = apply_replace_in(
		tx.as_mut(),
		&env.tenant,
		root_task,
		"producer",
		&[d1],
		Uuid::new_v4(),
		&NonEmptyReason::parse("d1 superseded due to defect").unwrap(),
		Utc::now(),
	)
	.await
	.unwrap();
	assert_eq!(explicit.len(), 1);
	assert_eq!(explicit[0].deliverable_id, d1);

	let graph = load_graph_in(tx.as_mut(), &env.tenant, root_task)
		.await
		.unwrap();
	assert_eq!(graph.tainted_deliverables(), BTreeSet::from([d1]));
	assert!(!graph.tainted_deliverables().contains(&d2));
	tx.commit().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn dispute_wakes_without_blocking_and_scoped_waiver_does_not_hide_second_taint(
	#[future] database: DatabaseFixture,
) {
	let database = database.await;
	let env = FixtureEnv::new(&database, "lineage-dispute").await;
	let mut tx = env.begin().await;
	let (card, root_run) = env.seed_conducted_card(&mut tx, "Dispute").await;
	let root_task = root_run.task_id;
	let attempt = AttemptId::new();
	let (d1, p1) = produced("producer", attempt, 'c');
	record_produced_in(tx.as_mut(), &env.tenant, root_task, &p1)
		.await
		.unwrap();
	record_binding_in(
		tx.as_mut(),
		&env.tenant,
		root_task,
		&DeliverableBinding::DriveVersion {
			deliverable_id: d1,
			published_by: attempt,
			drive_id: Uuid::new_v4(),
			version: 1,
			normalized_path: "facts/input.csv".into(),
			digest: digest('c'),
		},
	)
	.await
	.unwrap();
	let reader = env
		.store
		.create_task_in(
			&mut tx,
			card,
			&NewTask {
				task_model: None,
				title: "Reader".into(),
				description: "Read the input".into(),
				goal: None,
				requirements: json!({}),
				dependencies: vec![],
				parent_id: Some(root_task),
			},
			"alice",
			None,
		)
		.await
		.unwrap();
	let reader_run = env
		.seed_agent_run(&mut tx, card, reader.id, "research")
		.await;
	record_consumed_input_in(
		tx.as_mut(),
		&env.tenant,
		root_task,
		&ConsumedInput {
			consumer_attempt: AttemptId::for_run(reader_run.id, 0),
			consumer_task: reader.id.to_string(),
			source: ConsumptionSource::TaskPlanDependency,
			deliverables: BTreeSet::from([d1]),
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	let conductor = crate::database::test_root(async |outside| {
		env.store.run(outside, &env.tenancy, root_run.id).await
	})
	.await
	.unwrap();
	let participant = crate::database::test_root(async |outside| {
		env.store.run(outside, &env.tenancy, reader_run.id).await
	})
	.await
	.unwrap();

	let mut access = Access::begin(&env.store, &env.alice).await.unwrap();
	// Only an input this Task was handed can be reported.
	let unknown = taint::report_invalid_input(
		&mut access,
		&env.store,
		&participant,
		&json!({"input": "facts/other.csv", "reason": "data appears outdated"}),
		"call-0",
	)
	.await
	.unwrap_err();
	assert!(unknown.words().contains("facts/input.csv"), "{unknown:?}");
	let mut reported = Vec::new();
	// The same call twice is one report.
	for _ in 0..2 {
		reported.push(
			taint::report_invalid_input(
				&mut access,
				&env.store,
				&participant,
				&json!({"input": "facts/input.csv", "reason": "data appears outdated"}),
				"call-1",
			)
			.await
			.unwrap(),
		);
	}
	assert_eq!(reported[0], reported[1]);
	assert_eq!(reported[0]["deliverable_id"], json!(d1));
	let dispute_id = reported[0]["dispute_id"].clone();
	// Dispute alone must NOT block sibling dispatch.
	let eval = verify_unblocked_dispatch_in(
		&mut **access.tx,
		&env.tenant,
		root_task,
		"sibling",
		&BTreeSet::from([d1]),
	)
	.await
	.unwrap();
	assert_eq!(eval, TaintEvaluation::Clear);
	let wake_count: i64 = native::query_scalar(
		&Query::select()
			.expr(reinhardt::query::Func::count(Expr::col("id").into()))
			.from(Alias::new("messages"))
			.and_where(Expr::col("idempotency_key").eq(format!(
				"{}taint-dispute:{}",
				aidash_domain::run_input::TEAM_NOTICE_PREFIX,
				dispute_id.as_str().unwrap()
			)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut **access.tx)
	.await
	.unwrap();
	assert_eq!(wake_count, 1);

	// Whoever is not the live Conductor of the Root decides nothing.
	let confirmation = json!({"dispute_id": dispute_id, "reason": "confirmed stale input"});
	assert!(
		taint::confirm(&mut access, &env.store, &participant, &confirmation)
			.await
			.unwrap_err()
			.is_forbidden()
	);
	let confirmed = taint::confirm(&mut access, &env.store, &conductor, &confirmation)
		.await
		.unwrap();
	assert_eq!(confirmed["deliverable_id"], json!(d1));
	assert!(matches!(
		verify_unblocked_dispatch_in(
			&mut **access.tx,
			&env.tenant,
			root_task,
			"sibling",
			&BTreeSet::from([d1]),
		)
		.await
		.unwrap(),
		TaintEvaluation::Blocked { .. }
	));

	// The waiver covers only (this taint, Task "sibling", Dispatch, d1).
	let waiver = json!({
		"reason": "accept snapshot for sibling",
		"uses": [{
			"taint_id": confirmed["taint_id"],
			"operation": "dispatch",
			"task": "sibling",
			"pinned_input": d1,
		}],
	});
	assert!(
		taint::waive(&mut access, &env.store, &participant, &waiver)
			.await
			.unwrap_err()
			.is_forbidden()
	);
	taint::waive(&mut access, &env.store, &conductor, &waiver)
		.await
		.unwrap();
	assert_eq!(
		verify_unblocked_dispatch_in(
			&mut **access.tx,
			&env.tenant,
			root_task,
			"sibling",
			&BTreeSet::from([d1]),
		)
		.await
		.unwrap(),
		TaintEvaluation::Clear
	);
	// Different operation (ReuseDeliverable) and different target stay blocked!
	assert!(matches!(
		verify_deliverable_reuse_in(
			&mut **access.tx,
			&env.tenant,
			root_task,
			"sibling",
			&BTreeSet::from([d1]),
		)
		.await
		.unwrap(),
		TaintEvaluation::Blocked { .. }
	));
	assert!(matches!(
		verify_unblocked_dispatch_in(
			&mut **access.tx,
			&env.tenant,
			root_task,
			"other_consumer",
			&BTreeSet::from([d1]),
		)
		.await
		.unwrap(),
		TaintEvaluation::Blocked { .. }
	));

	// A second taint event on d1 is NOT hidden by the waiver bound to source_1.
	let source_2 = Uuid::new_v4();
	apply_replace_in(
		&mut **access.tx,
		&env.tenant,
		root_task,
		"producer",
		&[d1],
		source_2,
		&NonEmptyReason::parse("second independent defect").unwrap(),
		Utc::now(),
	)
	.await
	.unwrap();
	assert!(matches!(
		verify_unblocked_dispatch_in(
			&mut **access.tx,
			&env.tenant,
			root_task,
			"sibling",
			&BTreeSet::from([d1]),
		)
		.await
		.unwrap(),
		TaintEvaluation::Blocked { .. }
	));
	access.finish(Ok::<_, Error>(())).await.unwrap();
}

#[rstest]
#[tokio::test]
async fn running_task_continues_while_parent_completion_blocked_and_snapshot_shows_finished_taint(
	#[future] database: DatabaseFixture,
) {
	let database = database.await;
	let env = FixtureEnv::new(&database, "lineage-lifecycle").await;
	let mut tx = env.begin().await;
	let (card, root_run) = env.seed_conducted_card(&mut tx, "Lifecycle").await;
	let root_task = root_run.task_id;
	let (d1, p1) = produced("producer", AttemptId::new(), 'd');
	record_produced_in(tx.as_mut(), &env.tenant, root_task, &p1)
		.await
		.unwrap();
	let active_plan = ActivePlan {
		revision: 1,
		entries: BTreeMap::from([
			(
				"running_task".into(),
				PlanEntry {
					task: planned_task("running_task", vec![]),
					execution: Execution::Running,
					stop_reason: None,
					replaced_by: None,
					retired: None,
					started_at: Some(Utc::now()),
					last_change_at: Some(Utc::now()),
				},
			),
			(
				"finished_consumer".into(),
				PlanEntry {
					task: planned_task(
						"finished_consumer",
						vec![TaskDependency {
							producer: "producer".into(),
							result: "report".into(),
							confirmed_by: Confirmation::Conductor,
							version: Some(Uuid::from_u128(1)),
							consumed_deliverables: vec![d1],
						}],
					),
					execution: Execution::Finished,
					stop_reason: None,
					replaced_by: None,
					retired: None,
					started_at: Some(Utc::now()),
					last_change_at: Some(Utc::now()),
				},
			),
		]),
	};
	store_plan_json(&mut tx, card, &active_plan).await;
	record_consumed_input_in(
		tx.as_mut(),
		&env.tenant,
		root_task,
		&ConsumedInput {
			consumer_attempt: AttemptId::new(),
			consumer_task: "finished_consumer".into(),
			source: ConsumptionSource::TaskPlanDependency,
			deliverables: BTreeSet::from([d1]),
		},
	)
	.await
	.unwrap();
	// Mark running_task finished only in a clean plan check after tainting? First taint!
	apply_replace_in(
		tx.as_mut(),
		&env.tenant,
		root_task,
		"producer",
		&[d1],
		Uuid::new_v4(),
		&NonEmptyReason::parse("upstream retracted").unwrap(),
		Utc::now(),
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();

	// 1. Running task is NEVER auto-cancelled.
	let mut access = Access::begin(&env.store, &env.alice).await.unwrap();
	let snapshot = plan::view(&mut access, card).await.unwrap();
	let snapshot_json = serde_json::to_value(&snapshot).unwrap();
	assert_eq!(
		snapshot_json["plan"]["entries"]["running_task"]["execution"],
		"running"
	);
	assert_eq!(snapshot_json["tainted_tasks"], json!(["finished_consumer"]));
	assert_eq!(
		snapshot_json["confirmed_taints"].as_array().unwrap().len(),
		1
	);

	// 2. Unstarted dispatch is blocked inside the write transaction.
	assert!(matches!(
		verify_unblocked_dispatch_in(
			&mut **access.tx,
			&env.tenant,
			root_task,
			"unstarted_consumer",
			&BTreeSet::from([d1]),
		)
		.await
		.unwrap(),
		TaintEvaluation::Blocked { .. }
	));

	// 3. Even once all entries finish, parent completion is blocked by confirmed taint.
	let mut all_finished = active_plan.clone();
	all_finished
		.entries
		.get_mut("running_task")
		.unwrap()
		.execution = Execution::Finished;
	store_plan_json(access.tx.native_mut(), card, &all_finished).await;
	let err = plan::require_finished(&mut **access.tx, card, &answer(root_task))
		.await
		.expect_err("parent completion must be blocked by unwaived taint");
	assert!(
		err.to_string().contains("Deliverable Taint"),
		"unexpected error: {err}"
	);
	access.finish(Ok::<_, Error>(())).await.unwrap();
}

/// Start the Thread that corrects a closed one, as its HTTP command does.
async fn correct_closed(
	env: &FixtureEnv,
	request: &ClosedRootCorrectionRequest,
) -> Result<(aidash_domain::Thread, aidash_domain::Task)> {
	let policy = crate::config::ScratchOperatorPolicy::default();
	let mut access = Access::begin(&env.store, &env.alice).await?;
	let result = {
		let mut scope = crate::bootstrap::thread_mutations(&mut access, &env.store);
		scope.scratch_policy = Some(&policy);
		aidash_application::threads::mutations::open_conducted(
			&mut scope,
			"Correct closed root output",
			&request.reason,
			None,
			json!({ CLOSED_ROOT_CORRECTION: request }),
		)
		.await
	};
	access.finish(result.map_err(Error::from)).await
}

#[rstest]
#[tokio::test]
async fn closed_root_correction_marks_card_without_reopening_closed_thread(
	#[future] database: DatabaseFixture,
) {
	let database = database.await;
	let env = FixtureEnv::new(&database, "lineage-closed-root").await;
	let mut tx = env.begin().await;
	let (card, root_run) = env.seed_conducted_card(&mut tx, "Closed Root").await;
	let root_task = root_run.task_id;
	let (d1, p1) = produced(&root_task.to_string(), AttemptId::new(), 'e');
	record_produced_in(tx.as_mut(), &env.tenant, root_task, &p1)
		.await
		.unwrap();

	let (unreadable, p2) = produced(&root_task.to_string(), AttemptId::new(), 'f');
	record_produced_in(tx.as_mut(), &env.tenant, root_task, &p2)
		.await
		.unwrap();
	record_binding_in(
		tx.as_mut(),
		&env.tenant,
		root_task,
		&DeliverableBinding::DriveVersion {
			deliverable_id: unreadable,
			published_by: p2.producer_attempt(),
			drive_id: Uuid::new_v4(),
			version: 1,
			normalized_path: "gone.csv".into(),
			digest: digest('f'),
		},
	)
	.await
	.unwrap();

	// An upload that no Message carries is not shown to who reads the Thread. The
	// other attachment came with a Message.
	let (unsent, p3) = produced(&root_task.to_string(), AttemptId::new(), 'a');
	record_produced_in(tx.as_mut(), &env.tenant, root_task, &p3)
		.await
		.unwrap();
	let sent = attachment_row(tx.as_mut(), &env.tenant, card, 'e').await;
	let draft = attachment_row(tx.as_mut(), &env.tenant, card, 'a').await;
	for (deliverable_id, attachment_id, content) in [(d1, sent, 'e'), (unsent, draft, 'a')] {
		record_binding_in(
			tx.as_mut(),
			&env.tenant,
			root_task,
			&DeliverableBinding::ThreadAttachment {
				deliverable_id,
				thread_id: card,
				attachment_id,
				digest: digest(content),
			},
		)
		.await
		.unwrap();
	}
	let carrying = Message::insert_fixture(tx.as_mut(), card, "research", "Done.", "sent", None)
		.await
		.unwrap();
	native::query(
		&Query::update()
			.table(Alias::new("channel_attachments"))
			.value(Alias::new("message_id"), carrying.id)
			.and_where(Expr::col("id").eq(Expr::value(sent)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await
	.unwrap();

	close_goal_met(&mut tx, card, root_task).await;
	tx.commit().await.unwrap();

	// Read baseline after commit because event_records::publication::Mode::Commit
	// flushes seed_conducted_card's creation events on commit.
	let mut before_tx = env.begin().await;
	let before_rev: i64 = native::query_scalar(
		&Query::select()
			.column(Alias::new("revision"))
			.from(Alias::new("threads"))
			.and_where(Expr::col("id").eq(Expr::value(card)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut *before_tx)
	.await
	.unwrap();
	let before_msgs: i64 = native::query_scalar(
		&Query::select()
			.expr(reinhardt::query::Func::count(Expr::col("id").into()))
			.from(Alias::new("messages"))
			.and_where(Expr::col("thread_id").eq(Expr::value(card)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut *before_tx)
	.await
	.unwrap();
	let before_events: i64 = native::query_scalar(
		&Query::select()
			.expr(reinhardt::query::Func::count(Expr::col("id").into()))
			.from(Alias::new("events"))
			.and_where(Expr::col("thread_id").eq(Expr::value(card)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut *before_tx)
	.await
	.unwrap();
	before_tx.commit().await.unwrap();

	let request = ClosedRootCorrectionRequest {
		root_thread_id: card,
		completion_message_id: None,
		deliverable_ids: vec![d1],
		drive_versions: vec![],
		reason: "Error found after Goal was met".into(),
	};
	// A Deliverable of nobody the caller can read is refused, and so is a
	// correction written into the closed Thread as an ordinary Task.
	// So is one whose file the caller cannot read, although its Task is visible.
	for refused in [DeliverableId::new(), unreadable, unsent] {
		let mut request = request.clone();
		request.deliverable_ids = vec![d1, refused];
		assert!(matches!(
			correct_closed(&env, &request).await,
			Err(Error::Invalid(_))
		));
	}
	let mut access = Access::begin(&env.store, &env.alice).await.unwrap();
	let ordinary = aidash_application::threads::mutations::create_task(
		&mut crate::bootstrap::thread_mutations(&mut access, &env.store),
		card,
		&NewTask {
			task_model: None,
			title: "Correct in place".into(),
			description: "Fix it here".into(),
			goal: None,
			requirements: json!({ CLOSED_ROOT_CORRECTION: request }),
			dependencies: vec![],
			parent_id: Some(root_task),
		},
		None,
	)
	.await;
	assert!(ordinary.is_err());
	access.finish(Ok::<_, Error>(())).await.unwrap();

	let (new_thread, corr_task) = correct_closed(&env, &request).await.unwrap();
	assert_ne!(new_thread.id, card);
	assert_eq!(corr_task.thread_id, new_thread.id);
	let mut access = Access::begin(&env.store, &env.alice).await.unwrap();
	let graph = load_graph_in(&mut **access.tx, &env.tenant, root_task)
		.await
		.unwrap();
	assert_eq!(graph.tainted_deliverables(), BTreeSet::from([d1]));

	// Closed Thread itself must remain completely untouched (ADR 0173).
	let after_closed: Option<chrono::DateTime<Utc>> = native::query_scalar(
		&Query::select()
			.column(Alias::new("closed_at"))
			.from(Alias::new("threads"))
			.and_where(Expr::col("id").eq(Expr::value(card)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut **access.tx)
	.await
	.unwrap();
	let after_rev: i64 = native::query_scalar(
		&Query::select()
			.column(Alias::new("revision"))
			.from(Alias::new("threads"))
			.and_where(Expr::col("id").eq(Expr::value(card)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut **access.tx)
	.await
	.unwrap();
	let after_msgs: i64 = native::query_scalar(
		&Query::select()
			.expr(reinhardt::query::Func::count(Expr::col("id").into()))
			.from(Alias::new("messages"))
			.and_where(Expr::col("thread_id").eq(Expr::value(card)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut **access.tx)
	.await
	.unwrap();
	let after_events: i64 = native::query_scalar(
		&Query::select()
			.expr(reinhardt::query::Func::count(Expr::col("id").into()))
			.from(Alias::new("events"))
			.and_where(Expr::col("thread_id").eq(Expr::value(card)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut **access.tx)
	.await
	.unwrap();
	assert!(after_closed.is_some());
	assert_eq!(after_rev, before_rev);
	assert_eq!(after_msgs, before_msgs);
	assert_eq!(after_events, before_events);

	// Kanban Card for the closed Root stays Ended and carries has_tainted_deliverables = true.
	let board = kanban::board(&mut access, env.node.clone(), &Cursors::default())
		.await
		.unwrap();
	let closed_card = board
		.ended
		.cards
		.iter()
		.find(|c| c.thread_id == card)
		.expect("closed root card must appear in Ended");
	assert_eq!(closed_card.column, Column::Ended);
	assert!(closed_card.has_tainted_deliverables);
	access.finish(Ok::<_, Error>(())).await.unwrap();
}

/// `task.read` says nothing about the Thread a Task is in. A viewer who lost only
/// that Thread sees neither an open dispute from it nor why one was confirmed.
#[rstest]
#[tokio::test]
async fn a_dispute_from_a_hidden_thread_keeps_its_source(#[future] database: DatabaseFixture) {
	let database = database.await;
	let env = FixtureEnv::new(&database, "lineage-hidden-dispute").await;
	let mut tx = env.begin().await;
	let (_, root) = env.seed_conducted_card(&mut tx, "Disputed").await;
	let (hidden, reporter) = env.seed_conducted_card(&mut tx, "Reporter").await;
	let (id, output) = produced("producer", AttemptId::new(), 'a');
	record_produced_in(tx.as_mut(), &env.tenant, root.task_id, &output)
		.await
		.unwrap();
	let [confirmed, open] =
		["The confirmed secret", "The open secret"].map(|reason| TaintDispute {
			dispute_id: Uuid::new_v4(),
			deliverable_id: id,
			reported_by_task: reporter.task_id.to_string(),
			reported_by_attempt: AttemptId::new(),
			reason: NonEmptyReason::parse(reason).unwrap(),
			reported_at: Utc::now(),
		});
	for dispute in [&confirmed, &open] {
		record_dispute_in(tx.as_mut(), &env.tenant, root.task_id, dispute)
			.await
			.unwrap();
	}
	confirm_dispute_in(
		tx.as_mut(),
		&env.tenant,
		root.task_id,
		Uuid::new_v4(),
		confirmed.dispute_id,
		"conductor:test",
		&confirmed.reason,
		Utc::now(),
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();

	for shown in [true, false] {
		if !shown {
			env.hide_from(1, "bob", "thread", hidden).await;
		}
		let mut access = Access::begin(&env.store, &env.bob).await.unwrap();
		let graph = load_graph_in(&mut **access.tx, &env.tenant, root.task_id)
			.await
			.unwrap();
		let mut silence = Silence::default();
		let taints = taint::taint_views(
			&mut access,
			&graph,
			graph.taints().values(),
			false,
			&mut silence,
		)
		.await
		.unwrap();
		let disputes = taint::visible_disputes(&mut access, vec![open.clone()], &mut silence)
			.await
			.unwrap();
		let task_only = access.task_read(reporter.task_id).await.is_ok();
		access.finish(Ok::<_, Error>(())).await.unwrap();
		assert!(task_only, "the Task itself stays readable");
		assert!(silence.is_empty());
		assert_eq!(disputes.len(), usize::from(shown));
		let taints = json!(taints);
		assert_eq!(taints.as_array().unwrap().len(), 1);
		assert_eq!(taints[0]["deliverable_id"], json!(id));
		assert_eq!(taints.to_string().contains("The confirmed secret"), shown);
		assert_eq!(
			taints
				.to_string()
				.contains(&confirmed.dispute_id.to_string()),
			shown
		);
	}
}

/// Close `card` as a Root that met its Goal leaves it. Its Run stays open, as in
/// the moment before the worker ends it.
async fn close_goal_met(
	tx: &mut crate::database::native::Transaction,
	card: Uuid,
	root_task: Uuid,
) {
	crate::database::lock_order::execute_row_update::<crate::domain::Thread>(
		&mut **tx,
		crate::database::lock_order::LockResource::Threads,
		card,
		|update| {
			update
				.value(Alias::new("closed_at"), Utc::now())
				.and_where(Expr::col("id").eq(Expr::value(card)));
		},
	)
	.await
	.unwrap()
	.unwrap();
	crate::database::lock_order::execute_row_update::<crate::domain::Task>(
		&mut **tx,
		crate::database::lock_order::LockResource::Tasks,
		root_task,
		|update| {
			update
				.value(Alias::new("status"), "COMPLETED")
				.and_where(Expr::col("id").eq(Expr::value(root_task)));
		},
	)
	.await
	.unwrap()
	.unwrap();
}

async fn count_messages(
	tx: &mut dyn TransactionExecutor,
	thread: Uuid,
	key: Option<String>,
) -> i64 {
	let mut query = Query::select();
	query
		.expr(reinhardt::query::Func::count(Expr::col("id").into()))
		.from(Alias::new("messages"))
		.and_where(Expr::col("thread_id").eq(Expr::value(thread)));
	if let Some(key) = key {
		query.and_where(Expr::col("idempotency_key").eq(key));
	}
	native::query_scalar(&query.to_string(PostgresQueryBuilder))
		.scalar_one(tx)
		.await
		.unwrap()
}

/// A completion of the Root that publishes and attaches nothing.
fn answer(root_task: Uuid) -> Completion {
	Completion::new(root_task, "done", "All done.".into(), None)
}

fn finished_entry(id: &str) -> PlanEntry {
	PlanEntry {
		task: planned_task(id, vec![]),
		execution: Execution::Finished,
		stop_reason: None,
		replaced_by: None,
		retired: None,
		started_at: Some(Utc::now()),
		last_change_at: Some(Utc::now()),
	}
}

/// A Task of `card` with the Run that works on it.
async fn producing_task(
	env: &FixtureEnv,
	tx: &mut crate::database::native::Transaction,
	card: Uuid,
	root_task: Uuid,
) -> (aidash_domain::Task, aidash_domain::RunMetadata) {
	let producer = env
		.store
		.create_task_in(
			tx,
			card,
			&NewTask {
				task_model: None,
				title: "Collect".into(),
				description: "Write both files".into(),
				goal: None,
				requirements: json!({}),
				dependencies: vec![],
				parent_id: Some(root_task),
			},
			"alice",
			None,
		)
		.await
		.unwrap();
	let run = env.seed_agent_run(tx, card, producer.id, "research").await;
	crate::database::lock_order::execute_row_update::<crate::domain::Task>(
		&mut **tx,
		crate::database::lock_order::LockResource::Tasks,
		producer.id,
		|update| {
			update
				.value(Alias::new("status"), "RUNNING")
				.value(Alias::new("owner"), "research")
				.and_where(Expr::col("id").eq(Expr::value(producer.id)));
		},
	)
	.await
	.unwrap()
	.unwrap();
	(producer, run)
}

/// A person's correction, from the files a Task published to the closed Root.
/// No lineage row is written by hand: the Drive commit, the completion, the
/// confirmation and the Correction Request each record their own.
#[rstest]
#[tokio::test]
async fn an_ordinary_result_is_corrected_from_its_publication_to_the_closed_root(
	#[future] database: DatabaseFixture,
) {
	let database = database.await;
	let env = FixtureEnv::new(&database, "lineage-lifecycle").await;
	let mut tx = env.begin().await;
	let (card, root_run) = env.seed_conducted_card(&mut tx, "Two files").await;
	let root_task = root_run.task_id;
	let (producer, run) = producing_task(&env, &mut tx, card, root_task).await;
	tx.commit().await.unwrap();

	// Ordinary output: one Drive version with two files, then the completion.
	let mut access = Access::begin(&env.store, &env.alice).await.unwrap();
	let published = crate::apps::drives::repository::publish_test_files(
		&mut access,
		Some((producer.id, run.id)),
		&[("a.csv", 'a'), ("b.csv", 'b')],
	)
	.await;
	access.finish(Ok::<_, Error>(())).await.unwrap();
	let key = Completion::run_key(run.id, 0);
	let mut completion = Completion::new(producer.id, &key, "Both files are ready.".into(), None);
	completion.deliverable.drive_versions = vec![published.clone()];
	env.store
		.complete_from_worker(
			&env.tenancy,
			producer.id,
			run.id,
			"research",
			&key,
			&completion,
			false,
			&[],
			None,
		)
		.await
		.unwrap();

	// The settlement and the confirmation name the same two Deliverables.
	let mut access = Access::begin(&env.store, &env.alice).await.unwrap();
	let settled = crate::apps::execution::repositories::settlement::latest_for_task_in(
		&mut **access.tx,
		producer.id,
	)
	.await
	.unwrap()
	.expect("the completion settles the attempt");
	let produced: BTreeSet<DeliverableId> = settled
		.produced_deliverables()
		.iter()
		.map(ProducedDeliverable::id)
		.collect();
	assert_eq!(produced.len(), 2);
	let message: aidash_domain::Message = serde_json::from_value(
		access
			.thread_record(card, "message", completion.message_id)
			.await
			.unwrap(),
	)
	.unwrap();
	outputs::confirm_in(&mut **access.tx, &env.tenant, &message, "conductor")
		.await
		.unwrap();
	let graph = load_graph_in(&mut **access.tx, &env.tenant, root_task)
		.await
		.unwrap();
	assert_eq!(
		graph.confirmed_result(message.id).unwrap().deliverables,
		produced
	);
	let of_path = |path: &str| {
		produced
			.iter()
			.copied()
			.find(|id| {
				graph.bindings_for(*id).iter().any(|binding| {
					matches!(
						binding,
						DeliverableBinding::DriveVersion { normalized_path, version, .. }
							if normalized_path == path && *version == published.version
					)
				})
			})
			.unwrap()
	};
	let (a, b) = (of_path("a.csv"), of_path("b.csv"));

	// Two plan entries take one file each, as admission pins them.
	let mut plan = ActivePlan {
		revision: 1,
		entries: BTreeMap::new(),
	};
	for (entry, input) in [("use_a", a), ("use_b", b)] {
		plan.entries.insert(entry.into(), finished_entry(entry));
		record_consumed_input_in(
			&mut **access.tx,
			&env.tenant,
			root_task,
			&ConsumedInput {
				consumer_attempt: AttemptId::for_plan_entry(Uuid::new_v4()),
				consumer_task: entry.into(),
				source: ConsumptionSource::TaskPlanDependency,
				deliverables: BTreeSet::from([input]),
			},
		)
		.await
		.unwrap();
	}
	store_plan_json(access.tx.native_mut(), card, &plan).await;
	plan::require_finished(&mut **access.tx, card, &answer(root_task))
		.await
		.expect("nothing is wrong yet");
	access.finish(Ok::<_, Error>(())).await.unwrap();

	// A person asks for `a.csv` only, through the Thread's own command.
	let only = |path: &str| DriveVersionRef {
		paths: vec![path.into()],
		..published.clone()
	};
	let mut access = Access::begin(&env.store, &env.alice).await.unwrap();
	let correction = aidash_application::threads::mutations::create_task(
		&mut crate::bootstrap::thread_mutations(&mut access, &env.store),
		card,
		&NewTask {
			task_model: None,
			title: "Correct a.csv".into(),
			description: "The second column is wrong".into(),
			goal: None,
			requirements: json!({"corrects_deliverable": CorrectionRequest {
				completion_message_id: completion.message_id,
				drive_versions: vec![only("a.csv")],
				deliverable_ids: vec![],
			}}),
			dependencies: vec![],
			parent_id: Some(root_task),
		},
		None,
	)
	.await
	.unwrap();
	access.finish(Ok::<_, Error>(())).await.unwrap();

	let mut access = Access::begin(&env.store, &env.alice).await.unwrap();
	let graph = load_graph_in(&mut **access.tx, &env.tenant, root_task)
		.await
		.unwrap();
	assert_eq!(graph.tainted_deliverables(), BTreeSet::from([a]));
	let wake = format!(
		"{}correction-taint:{root_task}:{}",
		aidash_domain::run_input::TEAM_NOTICE_PREFIX,
		correction.id
	);
	assert_eq!(
		count_messages(&mut **access.tx, card, Some(wake)).await,
		1,
		"the working Conductor hears of it once"
	);
	for (entry, input, clear) in [("use_a", a, false), ("use_b", b, true)] {
		let pinned = BTreeSet::from([input]);
		let dispatch =
			verify_unblocked_dispatch_in(&mut **access.tx, &env.tenant, root_task, entry, &pinned)
				.await
				.unwrap();
		let reuse =
			verify_deliverable_reuse_in(&mut **access.tx, &env.tenant, root_task, entry, &pinned)
				.await
				.unwrap();
		assert_eq!(
			(dispatch.is_clear(), reuse.is_clear()),
			(clear, clear),
			"{entry}"
		);
	}
	assert!(
		plan::require_finished(&mut **access.tx, card, &answer(root_task))
			.await
			.unwrap_err()
			.to_string()
			.contains("Deliverable Taint")
	);
	// Once the work on the wrong file has left the plan, the Root may complete.
	plan.entries.get_mut("use_a").unwrap().retired = Some("Uses the wrong file".into());
	store_plan_json(access.tx.native_mut(), card, &plan).await;
	plan::require_finished(&mut **access.tx, card, &answer(root_task))
		.await
		.unwrap();
	close_goal_met(access.tx.native_mut(), card, root_task).await;
	access.finish(Ok::<_, Error>(())).await.unwrap();

	// The closed Root takes the correction of `b.csv` from a Thread of its own.
	let mut access = Access::begin(&env.store, &env.alice).await.unwrap();
	let before = count_messages(&mut **access.tx, card, None).await;
	access.finish(Ok::<_, Error>(())).await.unwrap();
	let (correcting, asked) = correct_closed(
		&env,
		&ClosedRootCorrectionRequest {
			root_thread_id: card,
			completion_message_id: None,
			deliverable_ids: vec![b],
			drive_versions: vec![only("b.csv")],
			reason: "Its header is wrong too".into(),
		},
	)
	.await
	.unwrap();
	assert_ne!(correcting.id, card);
	let mut access = Access::begin(&env.store, &env.alice).await.unwrap();
	let graph = load_graph_in(&mut **access.tx, &env.tenant, root_task)
		.await
		.unwrap();
	assert_eq!(graph.tainted_deliverables(), produced);
	assert_eq!(
		count_messages(&mut **access.tx, card, None).await,
		before,
		"a closed Thread is never written, even while its Run is ending"
	);
	let plan_text = async |access: &mut Access| {
		serde_json::to_string(&plan::view(access, card).await.unwrap()).unwrap()
	};
	let open = plan_text(&mut access).await;
	assert!(open.contains("Its header is wrong too"));
	assert!(open.contains(&asked.id.to_string()));
	access.finish(Ok::<_, Error>(())).await.unwrap();

	// Who asked, where and why stays with the readers of the correcting Thread. The
	// Card still shows that both files are tainted.
	env.hide_from(1, "alice", "thread", correcting.id).await;
	let mut access = Access::begin(&env.store, &env.alice).await.unwrap();
	let hidden = plan_text(&mut access).await;
	access.finish(Ok::<_, Error>(())).await.unwrap();
	assert!(!hidden.contains("Its header is wrong too"));
	assert!(!hidden.contains(&asked.id.to_string()));
	assert!(!hidden.contains(&correcting.id.to_string()));
	let hidden: serde_json::Value = serde_json::from_str(&hidden).unwrap();
	let taints = hidden["confirmed_taints"].as_array().unwrap();
	assert_eq!(taints.len(), 2);
	assert!(taints.iter().any(|taint| {
		taint["deliverable_id"] == json!(b) && taint["source_hidden"] == json!(true)
	}));
	assert!(hidden.to_string().contains("The second column is wrong"));
}

#[rstest]
#[tokio::test]
async fn rls_isolates_tenants_and_taint_redelivery_and_wq_lineage_are_idempotent(
	#[future] database: DatabaseFixture,
) {
	let database = database.await;
	let env_a = FixtureEnv::new(&database, "lineage-rls-a").await;
	let env_b = FixtureEnv::new(&database, "lineage-rls-b").await;
	let repo = LineageRepository {
		store: env_a.store.clone(),
	};
	let root_a = Uuid::new_v4();
	let (d1, p1) = produced("wq-source-task", AttemptId::new(), 'f');
	let source_event = Uuid::new_v4();

	// Record produced + taint in tenant A.
	test_root(async |outside| {
		aidash_application::ports::lineage::LineageRepository::record_produced(
			&repo,
			outside,
			&env_a.tenancy,
			root_a,
			&p1,
		)
		.await
	})
	.await
	.unwrap();
	// Idempotent redelivery of produced.
	test_root(async |outside| {
		aidash_application::ports::lineage::LineageRepository::record_produced(
			&repo,
			outside,
			&env_a.tenancy,
			root_a,
			&p1,
		)
		.await
	})
	.await
	.unwrap();

	let reason = NonEmptyReason::parse("taint event").unwrap();
	let first = test_root(async |outside| {
		aidash_application::ports::lineage::LineageRepository::apply_replace(
			&repo,
			outside,
			&env_a.tenancy,
			root_a,
			"wq-source-task",
			&[d1],
			source_event,
			&reason,
			Utc::now(),
		)
		.await
	})
	.await
	.unwrap();
	let second = test_root(async |outside| {
		aidash_application::ports::lineage::LineageRepository::apply_replace(
			&repo,
			outside,
			&env_a.tenancy,
			root_a,
			"wq-source-task",
			&[d1],
			source_event,
			&reason,
			Utc::now(),
		)
		.await
	})
	.await
	.unwrap();
	assert_eq!(first[0].taint_id, second[0].taint_id);

	let mut tx_a = env_a.begin().await;
	let taint_rows: i64 = native::query_scalar(
		&Query::select()
			.expr(reinhardt::query::Func::count(Expr::col("id").into()))
			.from(Alias::new("workspace_deliverable_lineage_events"))
			.and_where(Expr::col("root_task_id").eq(Expr::value(root_a)))
			.and_where(Expr::col("event_kind").eq("taint"))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut *tx_a)
	.await
	.unwrap();
	assert_eq!(taint_rows, 1);

	// Work Queue cross-pass lineage records consumption and holds unstarted item.
	let source_task_uuid = Uuid::new_v4();
	let (d_wq, p_wq) = produced(&source_task_uuid.to_string(), AttemptId::new(), '9');
	record_produced_in(tx_a.as_mut(), &env_a.tenant, root_a, &p_wq)
		.await
		.unwrap();
	let queue_thread = Uuid::new_v4();
	let consumer_task = work_queue_consumer_key(queue_thread, "review", "pass-1");
	record_consumed_input_in(
		tx_a.as_mut(),
		&env_a.tenant,
		root_a,
		&ConsumedInput {
			consumer_attempt: AttemptId::for_item_inputs(&consumer_task, &BTreeSet::from([d_wq])),
			consumer_task,
			source: ConsumptionSource::WorkQueueCrossPass,
			deliverables: BTreeSet::from([d_wq]),
		},
	)
	.await
	.unwrap();
	apply_replace_in(
		tx_a.as_mut(),
		&env_a.tenant,
		root_a,
		&source_task_uuid.to_string(),
		&[d_wq],
		Uuid::new_v4(),
		&reason,
		Utc::now(),
	)
	.await
	.unwrap();
	let blocked = tainted_work_queue_items_in(
		tx_a.as_mut(),
		&env_a.tenant,
		root_a,
		queue_thread,
		"review",
		&["pass-1".into(), "clean-item".into()],
	)
	.await
	.unwrap();
	// Two teams may both own a queue of this name and an item of this ID.
	assert!(
		tainted_work_queue_items_in(
			tx_a.as_mut(),
			&env_a.tenant,
			root_a,
			Uuid::new_v4(),
			"review",
			&["pass-1".into()],
		)
		.await
		.unwrap()
		.is_empty()
	);
	assert!(blocked.contains_key("pass-1"));
	assert!(!blocked.contains_key("clean-item"));
	tx_a.commit().await.unwrap();

	// Tenant B cannot see Tenant A's lineage graph or taint markers.
	let graph_b = test_root(async |outside| {
		aidash_application::ports::lineage::LineageRepository::load_graph(
			&repo,
			outside,
			&env_b.tenancy,
			root_a,
		)
		.await
	})
	.await
	.unwrap();
	assert!(graph_b.produced().is_empty());
	assert!(graph_b.taints().is_empty());
	let tainted_b = test_root(async |outside| {
		aidash_application::ports::lineage::LineageRepository::roots_with_confirmed_taints(
			&repo,
			outside,
			&env_b.tenancy,
			&[root_a],
		)
		.await
	})
	.await
	.unwrap();
	assert!(tainted_b.is_empty());
}

/// A stored Thread Attachment whose bytes have the digest `content`.
async fn attachment_row(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	thread: Uuid,
	content: char,
) -> Uuid {
	let id = Uuid::new_v4();
	native::query(
		&Query::insert()
			.into_table(Alias::new("channel_attachments"))
			.columns(
				[
					"id",
					"tenant",
					"thread_id",
					"uploaded_by",
					"idempotency_key",
					"filename",
					"media_type",
					"sha256",
					"size_bytes",
					"content",
				]
				.map(Alias::new),
			)
			.values_panic([
				Expr::value(id),
				Expr::value(tenant),
				Expr::value(thread),
				Expr::value("research"),
				Expr::value(Uuid::new_v4()),
				Expr::value("e.txt"),
				Expr::value("text/plain"),
				Expr::value(content.to_string().repeat(64)),
				Expr::value(1_i64),
				Expr::value("a"),
			])
			.to_string(PostgresQueryBuilder),
	)
	.execute(tx)
	.await
	.unwrap();
	id
}

/// The Space Base that a Task takes now.
async fn space_base_of(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	space_id: Uuid,
) -> outputs::SpaceBaseAt {
	let seq = outputs::last_space_file_in(tx, tenant, space_id)
		.await
		.unwrap()
		.expect("a Fold published into the Space");
	outputs::SpaceBaseAt { space_id, seq }
}

/// Three Tasks publish X, then Y, then X again at one path of the Space Base. The
/// last X is a new file, and whoever leaves the path alone has the X of the Base it
/// started from.
#[rstest]
#[tokio::test]
async fn a_file_that_returns_to_the_space_base_is_another_deliverable(
	#[future] database: DatabaseFixture,
) {
	let database = database.await;
	let env = FixtureEnv::new(&database, "lineage-returns").await;
	let mut tx = env.begin().await;
	let (card, root_run) = env.seed_conducted_card(&mut tx, "X, Y, X").await;
	let (elsewhere, other_run) = env.seed_conducted_card(&mut tx, "Another Card").await;
	let space_id = Uuid::new_v4();
	let file = |place: outputs::Place, content: &str| outputs::Output {
		place,
		digest: Some(content.repeat(64)),
		bytes: Some(1),
	};
	let folded = || outputs::Place::SpaceBase {
		space_id,
		path: "out/a.csv".into(),
		unchanged_in: None,
	};
	let taken = |unchanged_in: Option<outputs::SpaceBaseAt>| outputs::Place::Sandbox {
		path: "out/a.csv".into(),
		attached: None,
		unchanged_in,
	};
	let mut folds = Vec::new();
	for (thread, root, content) in [
		(card, root_run.task_id, "a"),
		(card, root_run.task_id, "b"),
		(card, root_run.task_id, "a"),
		(elsewhere, other_run.task_id, "a"),
	] {
		let (task, run) = producing_task(&env, &mut tx, thread, root).await;
		// Its layer changed the path, so what it attaches is its own file, although
		// an earlier Base had the same one there.
		let own = outputs::record_in(
			tx.as_mut(),
			&env.tenant,
			task.id,
			Some(run.id),
			&[file(taken(None), content)],
		)
		.await
		.unwrap();
		let published = outputs::record_in(
			tx.as_mut(),
			&env.tenant,
			task.id,
			Some(run.id),
			&[file(folded(), content)],
		)
		.await
		.unwrap();
		assert_eq!(own, published);
		folds.push((
			published[0],
			space_base_of(tx.as_mut(), &env.tenant, space_id).await,
		));
	}
	let ids: BTreeSet<_> = folds.iter().map(|(id, _)| *id).collect();
	assert_eq!(ids.len(), folds.len());
	let graph = load_graph_in(tx.as_mut(), &env.tenant, root_run.task_id)
		.await
		.unwrap();
	assert_eq!(graph.derived_from(folds[2].0).count(), 0);

	let (reader, run) = producing_task(&env, &mut tx, card, root_run.task_id).await;
	let mut read = Vec::new();
	for fold in [0, 2, 3] {
		read.extend(
			outputs::record_in(
				tx.as_mut(),
				&env.tenant,
				reader.id,
				Some(run.id),
				&[file(taken(Some(folds[fold].1)), "a")],
			)
			.await
			.unwrap(),
		);
	}
	assert_eq!(read[..2], [folds[0].0, folds[2].0]);
	assert!(
		!ids.contains(&read[2]),
		"another Card's file has its own log"
	);
	tx.commit().await.unwrap();
}

/// The Root answers for a file it publishes or attaches although a Task that has
/// left the plan made it. One it only passed on in a Message is not its answer.
#[rstest]
#[tokio::test]
async fn the_root_answers_for_files_it_hands_on_from_a_retired_task(
	#[future] database: DatabaseFixture,
) {
	let database = database.await;
	let env = FixtureEnv::new(&database, "lineage-handed-on").await;
	let mut tx = env.begin().await;
	let (card, root_run) = env.seed_conducted_card(&mut tx, "Reused files").await;
	let root_task = root_run.task_id;
	let (earlier, earlier_run) = producing_task(&env, &mut tx, card, root_task).await;
	let space_id = crate::apps::workspaces::repositories::scratch::thread_space_id(
		tx.as_mut(),
		&env.tenant,
		card,
	)
	.await
	.unwrap();
	let folded = |path: &str, content: &str| outputs::Output {
		place: outputs::Place::SpaceBase {
			space_id,
			path: path.into(),
			unchanged_in: None,
		},
		digest: Some(content.repeat(64)),
		bytes: Some(1),
	};
	let theirs = outputs::record_in(
		tx.as_mut(),
		&env.tenant,
		earlier.id,
		Some(earlier_run.id),
		&[folded("out/a.csv", "a"), folded("out/b.csv", "b")],
	)
	.await
	.unwrap();
	let base = space_base_of(tx.as_mut(), &env.tenant, space_id).await;
	let retired = PlanEntry {
		retired: Some("No longer needed".into()),
		..finished_entry("collect")
	};
	let plan = ActivePlan {
		revision: 1,
		entries: BTreeMap::from([("collect".into(), retired)]),
	};
	store_plan_json(&mut tx, card, &plan).await;

	// The Root passes `b.csv` on in a Message.
	let attachment = attachment_row(tx.as_mut(), &env.tenant, card, 'b').await;
	outputs::record_attached_in(
		tx.as_mut(),
		&env.tenant,
		&outputs::AttachedFile {
			task: root_task,
			run: Some(root_run.id),
			path: "out/b.csv",
			digest: &"b".repeat(64),
			bytes: 1,
			unchanged_in: Some(base),
			thread: card,
			attachment,
		},
	)
	.await
	.unwrap();
	let note = Message::insert_fixture(
		tx.as_mut(),
		card,
		aidash_domain::tool::conductor::ID,
		"For your review.",
		"passed-on",
		Some(root_run.id),
	)
	.await
	.unwrap();
	outputs::hand_over_attachments_in(tx.as_mut(), &env.tenant, card, note.id, &[attachment])
		.await
		.unwrap();
	tx.commit().await.unwrap();

	// It publishes `a.csv` as it lies in the Space Base.
	let mut access = Access::begin(&env.store, &env.alice).await.unwrap();
	let published = crate::apps::drives::repository::publish_test_files_of(
		&mut access,
		Some((root_task, root_run.id)),
		&[("out/a.csv", 'a')],
		Some(base),
	)
	.await;
	let mut publishing = answer(root_task);
	publishing.deliverable.drive_versions = vec![published.clone()];
	let mut attaching = answer(root_task);
	attaching.attachments = vec![attachment];
	for completion in [&publishing, &attaching] {
		plan::require_finished(&mut **access.tx, card, completion)
			.await
			.expect("nothing is wrong yet");
	}

	apply_replace_in(
		&mut **access.tx,
		&env.tenant,
		root_task,
		"collect",
		&[theirs[1]],
		Uuid::new_v4(),
		&NonEmptyReason::parse("b.csv has the wrong month").unwrap(),
		Utc::now(),
	)
	.await
	.unwrap();
	plan::require_finished(&mut **access.tx, card, &publishing)
		.await
		.expect("the completion neither publishes nor attaches b.csv");
	assert!(
		plan::require_finished(&mut **access.tx, card, &attaching)
			.await
			.unwrap_err()
			.to_string()
			.contains("Deliverable Taint")
	);

	// A person corrects the version that the Root published.
	let tainted = apply_correction_request_in(
		&mut **access.tx,
		&env.tenant,
		Uuid::new_v4(),
		Uuid::new_v4(),
		std::slice::from_ref(&published),
		&[],
		&NonEmptyReason::parse("The second column is wrong").unwrap(),
		Utc::now(),
	)
	.await
	.unwrap();
	assert_eq!(
		tainted
			.iter()
			.map(|(root, record)| (*root, record.deliverable_id))
			.collect::<Vec<_>>(),
		[(root_task, theirs[0])],
		"the published file is the one the retired Task made"
	);
	assert!(
		plan::require_finished(&mut **access.tx, card, &publishing)
			.await
			.unwrap_err()
			.to_string()
			.contains("Deliverable Taint")
	);
	access.finish(Ok::<_, Error>(())).await.unwrap();
}

/// A Task publishes the file of another one to the path of that one's own file. A
/// Message still names what its author published there.
#[rstest]
#[tokio::test]
async fn a_message_names_what_its_own_author_published(#[future] database: DatabaseFixture) {
	let database = database.await;
	let env = FixtureEnv::new(&database, "lineage-publisher").await;
	let mut tx = env.begin().await;
	let (card, root_run) = env.seed_conducted_card(&mut tx, "Two publishers").await;
	let root_task = root_run.task_id;
	let (author, author_run) = producing_task(&env, &mut tx, card, root_task).await;
	let (other, other_run) = producing_task(&env, &mut tx, card, root_task).await;
	let attachment = attachment_row(tx.as_mut(), &env.tenant, card, 'a').await;
	outputs::record_attached_in(
		tx.as_mut(),
		&env.tenant,
		&outputs::AttachedFile {
			task: author.id,
			run: Some(author_run.id),
			path: "x.csv",
			digest: &"a".repeat(64),
			bytes: 1,
			unchanged_in: None,
			thread: card,
			attachment,
		},
	)
	.await
	.unwrap();
	let drive_id = Uuid::new_v4();
	let copy = outputs::Source::Attachment(attachment);
	let mut published = Vec::new();
	for (task, run, version, content, source) in [
		(author.id, author_run.id, 1, "b", None),
		(other.id, other_run.id, 2, "a", Some(copy)),
	] {
		let file = outputs::Output {
			place: outputs::Place::Drive {
				drive_id,
				version,
				path: "pub/a.csv".into(),
				source,
			},
			digest: Some(content.repeat(64)),
			bytes: Some(1),
		};
		published.extend(
			outputs::record_in(tx.as_mut(), &env.tenant, task, Some(run), &[file])
				.await
				.unwrap(),
		);
	}
	for (key, run, named) in [
		("author", author_run.id, published[0]),
		("other", other_run.id, published[1]),
	] {
		let note = Message::insert_fixture(
			tx.as_mut(),
			card,
			"research",
			"pub/a.csv is ready.",
			key,
			Some(run),
		)
		.await
		.unwrap();
		let graph = load_graph_in(tx.as_mut(), &env.tenant, root_task)
			.await
			.unwrap();
		assert_eq!(
			graph.produced()[&published[1]].producer_task(),
			author.id.to_string(),
			"the copy is still the author's file"
		);
		assert_eq!(graph.handed_over(note.id), BTreeSet::from([named]), "{key}");
	}
	tx.commit().await.unwrap();
}

/// Work that rests on one file of an attempt is held for that file only, wherever
/// the file was used.
#[rstest]
#[tokio::test]
async fn one_file_keeps_its_id_and_each_handover_names_only_its_own(
	#[future] database: DatabaseFixture,
) {
	let database = database.await;
	let env = FixtureEnv::new(&database, "lineage-handover").await;
	let mut tx = env.begin().await;
	let (card, root_run) = env.seed_conducted_card(&mut tx, "Several files").await;
	let root_task = root_run.task_id;
	let (producer, run) = producing_task(&env, &mut tx, card, root_task).await;
	tx.commit().await.unwrap();

	let publish = async |path: &str, content: char| {
		let mut access = Access::begin(&env.store, &env.alice).await.unwrap();
		crate::apps::drives::repository::publish_test_files(
			&mut access,
			Some((producer.id, run.id)),
			&[(path, content)],
		)
		.await;
		access.finish(Ok::<_, Error>(())).await.unwrap();
	};
	publish("out/a.csv", 'a').await;
	publish("out/b.csv", 'b').await;
	publish("報告.csv", '1').await;
	publish("最終報告.csv", '2').await;
	publish("最終 報告.csv", '3').await;
	publish("out/summary.csv", '4').await;
	publish("csv format", '5').await;

	// A note hands over the file it names, although the Run had made both.
	let mut tx = env.begin().await;
	let note = Message::insert_fixture(
		tx.as_mut(),
		card,
		"research",
		"out/a.csv is ready. more-out/b.csv is not from me.",
		"first-file",
		Some(run.id),
	)
	.await
	.unwrap();
	outputs::confirm_in(tx.as_mut(), &env.tenant, &note, "conductor")
		.await
		.unwrap();
	let graph = load_graph_in(tx.as_mut(), &env.tenant, root_task)
		.await
		.unwrap();
	let published = |path: &str| {
		graph
			.produced()
			.keys()
			.copied()
			.find(|id| {
				graph.bindings_for(*id).iter().any(|binding| {
					matches!(
						binding,
						DeliverableBinding::DriveVersion { normalized_path, .. }
							if normalized_path == path
					)
				})
			})
			.unwrap()
	};
	let a = published("out/a.csv");
	assert_eq!(
		graph.confirmed_result(note.id).unwrap().deliverables,
		BTreeSet::from([a])
	);

	// The name of one file ends with the whole name of another one. The longer one
	// is meant wherever it is written, even if the text goes on there, and a name
	// with a space is clear in quotes only.
	for (n, (text, files)) in [
		(
			"「最終報告.csv」を確認してください。",
			&["最終報告.csv"][..],
		),
		("成果物は最終 報告.csv。", &[][..]),
		("最終 報告.csv.bak は古いものです。", &[][..]),
		("「最終 報告.csv」です。", &["最終 報告.csv"][..]),
		(
			"`最終 報告.csv` と 報告.csv",
			&["最終 報告.csv", "報告.csv"][..],
		),
		// The other name only runs into this one.
		(
			"The out/summary.csv format is documented.",
			&["out/summary.csv"][..],
		),
	]
	.into_iter()
	.enumerate()
	{
		let named = Message::insert_fixture(
			tx.as_mut(),
			card,
			"research",
			text,
			&format!("longer-file-{n}"),
			Some(run.id),
		)
		.await
		.unwrap();
		let graph = load_graph_in(tx.as_mut(), &env.tenant, root_task)
			.await
			.unwrap();
		assert_eq!(
			graph.handed_over(named.id),
			files.iter().copied().map(published).collect(),
			"{text}"
		);
	}

	// The layer file that was published is the same Deliverable, because the
	// publisher names it. Equal content or a similar path is no reason.
	let at = |place: outputs::Place, content: &str| outputs::Output {
		place,
		digest: Some(content.repeat(64)),
		bytes: Some(1),
	};
	let layer = |path: &str| outputs::Place::TaskLayer { path: path.into() };
	let drive_id = Uuid::new_v4();
	let drive = |path: &str, from: &str, content: &str| outputs::Place::Drive {
		drive_id,
		version: 1,
		path: path.into(),
		source: Some(outputs::Source::Sandbox {
			path: from.into(),
			digest: content.repeat(64),
			bytes: Some(1),
			unchanged_in: None,
		}),
	};
	// A short path is attached first. The longer paths that end with it are other
	// files, although their content is the same.
	let attach = async |tx: &mut dyn TransactionExecutor, path: &str, attachment: Uuid| {
		outputs::record_attached_in(
			tx,
			&env.tenant,
			&outputs::AttachedFile {
				task: producer.id,
				run: Some(run.id),
				path,
				digest: &"e".repeat(64),
				bytes: 1,
				unchanged_in: None,
				thread: card,
				attachment,
			},
		)
		.await
		.unwrap();
	};
	let short = attachment_row(tx.as_mut(), &env.tenant, card, 'e').await;
	attach(tx.as_mut(), "e.txt", short).await;
	let ids = outputs::record_in(
		tx.as_mut(),
		&env.tenant,
		producer.id,
		Some(run.id),
		&[
			at(layer("a.csv"), "a"),
			at(layer("b.csv"), "c"),
			at(drive("pub/x/e.txt", "x/e.txt", "e"), "e"),
			at(drive("pub/y/e.txt", "y/e.txt", "e"), "e"),
			at(layer("y/e.txt"), "e"),
			at(layer("e.txt"), "e"),
			// A merge published other content than the file had.
			at(drive("pub/b.csv", "b.csv", "c"), "d"),
		],
	)
	.await
	.unwrap();
	assert_ne!(ids[0], a);
	assert_eq!(ids[4], ids[3]);
	assert_eq!(
		BTreeSet::from([ids[0], ids[1], ids[2], ids[3], ids[5], ids[6]]).len(),
		6
	);
	let graph = load_graph_in(tx.as_mut(), &env.tenant, root_task)
		.await
		.unwrap();
	assert!(graph.derived_from(ids[6]).any(|from| from == ids[1]));
	assert!(graph.bindings_for(ids[5]).iter().any(|binding| matches!(
		binding,
		DeliverableBinding::ThreadAttachment { attachment_id, .. } if *attachment_id == short
	)));

	// Two attachments with the same bytes, each taken from one of the two folders.
	// An attachment is a copy of the file at its path, not of every equal file.
	let mut attachments = Vec::new();
	for path in ["x/e.txt", "y/e.txt"] {
		let id = attachment_row(tx.as_mut(), &env.tenant, card, 'e').await;
		attach(tx.as_mut(), path, id).await;
		attachments.push(id);
	}
	// The Message carries the first of them and names no other file.
	let carrying = Message::insert_fixture(
		tx.as_mut(),
		card,
		"research",
		"Here it is.",
		"carrying",
		Some(run.id),
	)
	.await
	.unwrap();
	native::query(
		&Query::update()
			.table(Alias::new("channel_attachments"))
			.value(Alias::new("message_id"), carrying.id)
			.and_where(Expr::col("id").eq(Expr::value(attachments[0])))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await
	.unwrap();
	outputs::hand_over_attachments_in(
		tx.as_mut(),
		&env.tenant,
		card,
		carrying.id,
		&attachments[..1],
	)
	.await
	.unwrap();
	let graph = load_graph_in(tx.as_mut(), &env.tenant, root_task)
		.await
		.unwrap();
	assert_eq!(graph.handed_over(carrying.id), BTreeSet::from([ids[2]]));

	// A Pass pins what its Message hands over, and what its own attachments are.
	// A Message that names nothing adds nothing: the rest of the attempt is not
	// passed on in its place.
	let silent = Message::insert_fixture(
		tx.as_mut(),
		card,
		"research",
		"Please look.",
		"silent",
		Some(run.id),
	)
	.await
	.unwrap();
	let (team, queue) = (Uuid::new_v4(), "review");
	let uploaded = attachment_row(tx.as_mut(), &env.tenant, card, 'f').await;
	for (item, message, files) in [
		("one", note.id, &[][..]),
		("silent", silent.id, &[][..]),
		("three", carrying.id, &[uploaded][..]),
	] {
		record_work_queue_pass_in(
			tx.as_mut(),
			&env.tenant,
			root_task,
			&QueuePass {
				thread: team,
				queue,
				item,
				source_task: producer.id,
				attachments: files,
				messages: &[message],
				is_back: false,
			},
		)
		.await
		.unwrap();
	}
	let graph = load_graph_in(tx.as_mut(), &env.tenant, root_task)
		.await
		.unwrap();
	let pinned = |item: &str| graph.current_inputs(&work_queue_consumer_key(team, queue, item));
	assert_eq!(pinned("one"), BTreeSet::from([a]));
	assert!(pinned("silent").is_empty());
	let three = pinned("three");
	assert_eq!(
		three.len(),
		2,
		"the upload became an output of who passed it"
	);
	assert!(three.contains(&ids[2]) && !three.contains(&ids[3]));

	// The team works for a plan entry that took in `b.csv` with other content.
	record_consumed_input_in(
		tx.as_mut(),
		&env.tenant,
		root_task,
		&ConsumedInput {
			consumer_attempt: AttemptId::for_plan_entry(Uuid::new_v4()),
			consumer_task: "review_all".into(),
			source: ConsumptionSource::TaskPlanDependency,
			deliverables: BTreeSet::from([ids[1]]),
		},
	)
	.await
	.unwrap();
	let plan = json!({
		"plan": ActivePlan {
			revision: 1,
			entries: BTreeMap::from([("review_all".into(), finished_entry("review_all"))]),
		},
		"cards": {"review_all": team},
		"results": [],
	});
	crate::database::lock_order::execute_row_update::<crate::domain::Thread>(
		tx.as_mut(),
		crate::database::lock_order::LockResource::Threads,
		card,
		|update| {
			update
				.value(Alias::new("task_plan"), plan)
				.and_where(Expr::col("id").eq(Expr::value(card)));
		},
	)
	.await
	.unwrap()
	.unwrap();

	let mut held = Vec::new();
	// A file neither item took, the file the note named, and what the plan entry
	// took in.
	for wrong in [ids[2], a, ids[1]] {
		apply_replace_in(
			tx.as_mut(),
			&env.tenant,
			root_task,
			&producer.id.to_string(),
			&[wrong],
			Uuid::new_v4(),
			&NonEmptyReason::parse("wrong").unwrap(),
			Utc::now(),
		)
		.await
		.unwrap();
		held.push(
			tainted_work_queue_items_in(
				tx.as_mut(),
				&env.tenant,
				root_task,
				team,
				queue,
				&["one".into(), "two".into()],
			)
			.await
			.unwrap()
			.into_keys()
			.collect::<Vec<_>>(),
		);
	}
	assert_eq!(held, [vec![], vec!["one"], vec!["one", "two"]]);

	// Accepting that input for one item covers that item only. For the plan entry
	// it covers every item of the team.
	let items = ["one", "two", "four"].map(str::to_owned);
	for (consumer, left) in [
		(
			work_queue_consumer_key(team, queue, "two"),
			vec!["four", "one"],
		),
		("review_all".to_owned(), vec!["one"]),
	] {
		let graph = load_graph_in(tx.as_mut(), &env.tenant, root_task)
			.await
			.unwrap();
		let inputs = work_queue_inputs_in(
			tx.as_mut(),
			&env.tenant,
			root_task,
			&graph,
			team,
			queue,
			&items,
		)
		.await
		.unwrap();
		assert_eq!(inputs["two"].ids(), BTreeSet::from([ids[1]]));
		let waivers: Vec<TaintWaiver> = graph
			.taints()
			.values()
			.filter(|taint| taint.deliverable_id == ids[1])
			.map(|taint| TaintWaiver {
				taint_id: taint.taint_id,
				target: TaintTarget::Task {
					task_id: consumer.clone(),
				},
				operation: WaiverOperation::Dispatch,
				pinned_input: ids[1],
				reason: NonEmptyReason::parse("good enough to review").unwrap(),
				waived_by: "conductor".into(),
				waived_at: Utc::now(),
			})
			.collect();
		assert_eq!(waivers.len(), 1);
		record_waivers_in(tx.as_mut(), &env.tenant, root_task, &waivers)
			.await
			.unwrap();
		let blocked =
			tainted_work_queue_items_in(tx.as_mut(), &env.tenant, root_task, team, queue, &items)
				.await
				.unwrap();
		assert_eq!(blocked.into_keys().collect::<Vec<_>>(), left);
	}
	tx.commit().await.unwrap();
}
