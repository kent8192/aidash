//! PostgreSQL integration tests for viewer-scoped reporting projections,
//! QueueOutcomeCounts (#1902), retried-then-succeeded settlement accounting,
//! Conductor/Reports parity, visibility & ADR 0133 silent-Node isolation, and
//! Kanban CardState::column precedence parity (ADR 0253 Section 5.6, #1868).

use super::*;
use crate::apps::{
	execution::{
		models::subnode_journal::{Append, Stream},
		repositories::settlement as settlement_repo,
		test_database::{DatabaseFixture, database},
	},
	identity::services::{
		access::{Access, RowVisibility},
		execution::conductor::plan,
	},
	workspaces::repositories::{kanban, lineage, topology::test_fixtures::FixtureEnv},
};
use crate::authorization::identity::SubjectIdentity;
use crate::database::fixture::AccessFixture as _;
use aidash_domain::{
	NewTask, RunControl, TaskStatus,
	settlement::{
		AttemptId, BoundaryFailure, DeliverableId, DeliverableKind, ExternalEffectAcknowledgement,
		ForbiddenReason, NonEmptyReason, PreStartTermination, ProducedDeliverable,
		ProviderFailureCode, QueueOutcomeCounts, RetryClass, RunDisposition, RunnerFailureCode,
		SettlementOutcome, SettlementRecord, Sha256Digest, TerminalTransition,
		UnrecordedCallRecord,
	},
	threads::kanban::{Card as KanbanCard, Column as BoardColumn, Cursors},
	topology::{
		ALL_PARTICIPANTS, QueueItemSpec,
		journal::{Change, Command, Outcome, ParticipantBinding},
		task_plan::{ActivePlan, Execution, PlanEntry, PlannedTask},
	},
};
use chrono::Utc;
use reinhardt::query::{ColumnRef, IntoValue};
use rstest::rstest;
use serde_json::json;
use std::collections::BTreeMap;
use uuid::Uuid;

// The egress tests load the same counter privately.
#[allow(clippy::duplicate_mod)]
#[path = "../../../execution/tests/support/statements.rs"]
mod statements;

fn queue_topology_doc(item_count: usize) -> serde_json::Value {
	let items: Vec<_> = (1..=item_count)
		.map(|i| {
			json!({
				"item_id": format!("item-{i}"),
				"instruction": format!("Process item {i}")
			})
		})
		.collect();
	json!({
		"participants": [
			{"id": "worker", "agent": "research@1.0.0", "why": "Runs queue items"},
			{"id": "collector", "agent": "research@1.0.0", "why": "Collects queue outputs"}
		],
		"threads": [
			{"id": "exit", "participants": ["worker", "collector"], "writers": ["worker", "collector"], "ask": [], "pass": [["worker", "collector"]], "why": "Deliver outputs."},
			{"id": "entry", "participants": ["worker", "collector"], "writers": ["worker", "collector"], "ask": [], "pass": [["collector", "worker"]], "back": [{"pair": ["collector", "worker"], "rounds": 1}], "why": "Collector feeds queue."}
		],
		"load_balancing": [{
			"queue": "ocr",
			"members": ["worker"],
			"source": {"items": items},
			"completion_criteria": "All items settled",
			"why": "PR 4 reporting test"
		}],
		"entry_points": ["worker"],
		"exit_points": ["collector"],
		"why_entry_exit": "Queue items flow from worker to collector."
	})
}

async fn set_task_status(
	tx: &mut crate::database::native::Transaction,
	task_id: Uuid,
	status: TaskStatus,
) {
	crate::database::lock_order::execute_row_update::<crate::domain::Task>(
		&mut **tx,
		crate::database::lock_order::LockResource::Tasks,
		task_id,
		|update| {
			update
				.value(Alias::new("status"), status.as_str())
				.and_where(Expr::col("id").eq(Expr::value(task_id)));
			if matches!(status, TaskStatus::Claimed | TaskStatus::Running) {
				update.value(Alias::new("owner"), "alice");
			}
		},
	)
	.await
	.unwrap()
	.unwrap();
}

async fn seed_child_task(
	env: &FixtureEnv,
	tx: &mut crate::database::native::Transaction,
	thread_id: Uuid,
	parent_id: impl Into<Option<Uuid>>,
	title: &str,
	status: TaskStatus,
) -> Uuid {
	let task = env
		.store
		.create_task_in(
			tx,
			thread_id,
			&NewTask {
				task_model: None,
				title: title.into(),
				description: title.into(),
				goal: Some("Complete".into()),
				requirements: json!({}),
				dependencies: vec![],
				parent_id: parent_id.into(),
			},
			"alice",
			None,
		)
		.await
		.unwrap();
	set_task_status(tx, task.id, status).await;
	task.id
}

async fn update_run_state(
	tx: &mut crate::database::native::Transaction,
	run_id: Uuid,
	control: RunControl,
	waiting_approval: bool,
) {
	let phase = if waiting_approval {
		"WAITING"
	} else {
		"THINKING"
	};
	let pending = if waiting_approval {
		json!({"state_version": 1, "data": {"reason": "approval"}, "recovery": {"retry": null, "lease_recoveries": 0}})
	} else {
		json!({"state_version": 1, "data": {}, "recovery": {"retry": null, "lease_recoveries": 0}})
	};
	let control_str = match control {
		RunControl::Active => "ACTIVE",
		RunControl::Paused => "PAUSED",
		RunControl::Cancelled => "CANCELLED",
	};
	crate::database::lock_order::execute_update_for_mode(
		&mut **tx,
		crate::database::lock_order::LockResource::TaskExecutions,
		vec![crate::database::lock_order::LockKey::Uuid(run_id)],
		crate::database::lock_order::LockMode::NoKeyUpdate,
		true,
		|update| {
			update
				.value(Alias::new("phase"), phase)
				.value(Alias::new("control"), control_str)
				.value_expr(
					Alias::new("control_source"),
					Expr::cust_with_values(
						"CASE WHEN control IS DISTINCT FROM ? THEN 'system' ELSE control_source END",
						[Expr::value(control_str)],
					),
				)
				.value_expr(
					Alias::new("control_revision"),
					Expr::cust_with_values(
						"CASE WHEN control IS DISTINCT FROM ? THEN control_revision + 1 ELSE control_revision END",
						[Expr::value(control_str)],
					),
				)
				.value(Alias::new("pending"), pending)
				.and_where(Expr::col("id").eq(Expr::value(run_id)));
		},
	)
	.await
	.unwrap();
}

async fn seed_run(
	env: &FixtureEnv,
	tx: &mut crate::database::native::Transaction,
	thread_id: Uuid,
	task_id: Uuid,
	control: RunControl,
	waiting_approval: bool,
) -> Uuid {
	let run_id = Uuid::new_v4();
	let home_node = env.store.deployment.node(env.node.clone()).to_string();
	let phase = if waiting_approval {
		"WAITING"
	} else {
		"THINKING"
	};
	let pending = if waiting_approval {
		json!({"state_version": 1, "data": {"reason": "approval"}, "recovery": {"retry": null, "lease_recoveries": 0}})
	} else {
		json!({"state_version": 1, "data": {}, "recovery": {"retry": null, "lease_recoveries": 0}})
	};
	let control_str = match control {
		RunControl::Active => "ACTIVE",
		RunControl::Paused => "PAUSED",
		RunControl::Cancelled => "CANCELLED",
	};
	crate::database::lock_order::execute_fresh_row(
		&mut **tx,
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
						"phase",
						"control",
						"pending",
						"created_at",
						"agent_id",
						"agent_version",
					]
					.map(Alias::new),
				)
				.values_panic([
					run_id.into_value(),
					env.tenant.clone().into_value(),
					task_id.into_value(),
					thread_id.into_value(),
					home_node.into_value(),
					env.node.as_str().to_owned().into_value(),
					phase.into_value(),
					control_str.into_value(),
					pending.into_value(),
					Utc::now().into_value(),
					"research".into_value(),
					"1.0.0".into_value(),
				]);
		},
	)
	.await
	.unwrap();
	run_id
}

async fn append_event(
	stream: &Stream,
	tx: &mut crate::database::native::Transaction,
	seq: &mut u64,
	card_thread: Uuid,
	now: chrono::DateTime<Utc>,
	key: &str,
	change: Change,
) {
	let expected = *seq;
	*seq += 1;
	let res = stream
		.append(
			&mut **tx,
			Command {
				sender_task: None,
				expected_sequence: expected,
				cause: None,
				dedup_key: key.into(),
				trace_id: card_thread,
				at: now,
				change,
			},
			None,
		)
		.await
		.unwrap();
	match res {
		Append::Written(ref ev, _, _) if !matches!(ev.change, Change::Refused(_)) => {}
		Append::Written(ref ev, _, _) => {
			panic!(
				"unexpected refused journal event for {key}: {:?}",
				ev.change
			);
		}
		Append::Replay(_) => panic!("unexpected journal replay for {key}"),
	}
}

/// What the Conductor binds to a seat. The host reads only bound members.
fn research_seat() -> ParticipantBinding {
	ParticipantBinding {
		agent: aidash_domain::registry::EntityRef {
			id: "research".into(),
			version: "1.0.0".into(),
		},
		model: None,
		allowance: Default::default(),
		role_prompt: None,
		external_agent: None,
	}
}

/// A Card whose plan runs one team with a six-item queue: four items failed,
/// one ended in a Fold conflict and one was cancelled before it started.
struct QueueCard {
	card: Uuid,
	team: Uuid,
	stream: Stream,
	sequence: u64,
}

async fn seed_queue_card(env: &FixtureEnv) -> QueueCard {
	let mut tx = env.begin().await;
	let (card_thread, root_run) = env.seed_conducted_card(&mut tx, "Queue 1902").await;
	let doc = queue_topology_doc(6);
	env.seed_saved_topology(&mut tx, card_thread, root_run.id, &doc, None)
		.await;

	let scratch_space_id = native::query_scalar(
		&Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("scratch_spaces"))
			.and_where(Expr::col("tenant").eq(env.tenant.as_str()))
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut *tx)
	.await
	.unwrap();
	let subnode_thread = env
		.store
		.create_thread_in(
			&mut tx,
			crate::store::ThreadInsert {
				card_thread_id: Some(card_thread),
				id: Uuid::new_v4(),
				tenant: &env.tenant,
				node: &env.node,
				title: "OCR Subnode",
				scratch_space_id,
				created_by: "alice",
				completion_review: None,
			},
		)
		.await
		.unwrap();
	env.store
		.record_thread_tenant_in(&mut tx, subnode_thread.id, &env.tenant, "alice")
		.await
		.unwrap();

	let parsed_doc = aidash_domain::topology::parse(&doc.to_string(), &ALL_PARTICIPANTS).unwrap();
	let stream = Stream {
		tenant: env.tenant.clone(),
		node: env.node.as_str().into(),
		card: card_thread,
		subnode: subnode_thread.id,
	};
	let now = Utc::now();
	let mut seq = 0_u64;
	append_event(
		&stream,
		&mut tx,
		&mut seq,
		card_thread,
		now,
		"q1902:apply",
		Change::TopologyApplied(Box::new(
			aidash_domain::topology::journal::AppliedTopology {
				document: parsed_doc,
				conductor: root_run.id,
				links: BTreeMap::new(),
				limits: BTreeMap::new(),
				bindings: ["worker", "collector"]
					.map(|seat| (seat.to_owned(), research_seat()))
					.into(),
				confirmed_inputs: vec![],
			},
		)),
	)
	.await;

	let specs: Vec<QueueItemSpec> = (1..=6)
		.map(|i| QueueItemSpec {
			item_id: format!("item-{i}"),
			instruction: format!("OCR page {i}"),
			inputs: vec![],
			completion_criteria: None,
			evidence_requirements: vec![],
		})
		.collect();
	append_event(
		&stream,
		&mut tx,
		&mut seq,
		card_thread,
		now,
		"q1902:enqueue",
		Change::Enqueued {
			queue: "ocr".into(),
			waiter: None,
			wave: Some("w1".into()),
			items: specs,
		},
	)
	.await;

	// Dispatch and settle sequentially so we stay within the initial AIMD concurrency limit (4).
	for i in 1..=4 {
		let item_id = format!("item-{i}");
		let tid = seed_child_task(
			env,
			&mut tx,
			card_thread,
			root_run.task_id,
			&item_id,
			TaskStatus::Running,
		)
		.await;
		append_event(
			&stream,
			&mut tx,
			&mut seq,
			card_thread,
			now,
			&format!("q1902:dispatch:{i}"),
			Change::ItemDispatched {
				queue: "ocr".into(),
				item: item_id.clone(),
				task: tid,
				investigate: false,
				budget_refused: false,
				thread: None,
			},
		)
		.await;
		append_event(
			&stream,
			&mut tx,
			&mut seq,
			card_thread,
			now,
			&format!("q1902:fail:{i}"),
			Change::Settled {
				queue: "ocr".into(),
				item: item_id,
				task: tid,
				outcome: Outcome::Failed(format!("Item {i} failed")),
			},
		)
		.await;
		set_task_status(&mut tx, tid, TaskStatus::Failed).await;
	}
	let fold_tid = seed_child_task(
		env,
		&mut tx,
		card_thread,
		root_run.task_id,
		"item-5",
		TaskStatus::Running,
	)
	.await;
	append_event(
		&stream,
		&mut tx,
		&mut seq,
		card_thread,
		now,
		"q1902:dispatch:5",
		Change::ItemDispatched {
			queue: "ocr".into(),
			item: "item-5".into(),
			task: fold_tid,
			investigate: false,
			budget_refused: false,
			thread: None,
		},
	)
	.await;
	append_event(
		&stream,
		&mut tx,
		&mut seq,
		card_thread,
		now,
		"q1902:fold-conflict",
		Change::Settled {
			queue: "ocr".into(),
			item: "item-5".into(),
			task: fold_tid,
			outcome: Outcome::Conflict("Task Layer fold conflict".into()),
		},
	)
	.await;
	set_task_status(&mut tx, fold_tid, TaskStatus::Failed).await;
	// The host's own path closes the queue, as a stop does.
	let mut team = crate::apps::identity::services::execution::conductor::journal::read(
		&mut *tx,
		subnode_thread.id,
	)
	.await
	.unwrap()
	.unwrap();
	team.change_in(
		&env.store,
		&mut *tx,
		Change::QueuesClosed {
			reason: "Conductor stopped Task".into(),
		},
		"q1902:close".into(),
	)
	.await
	.unwrap();
	seq = team.sequence();

	let mut active_plan = ActivePlan::default();
	active_plan.entries.insert(
		"ocr_task".into(),
		PlanEntry {
			task: PlannedTask {
				id: "ocr_task".into(),
				parent: None,
				deliverable: "OCR pages".into(),
				completion_criteria: "All pages".into(),
				required_byproducts: vec![],
				approvals: vec![],
				topology: None,
				dependencies: vec![],
				fold_verification: None,
			},
			execution: Execution::Stopped,
			stop_reason: Some("Conductor stopped Task".into()),
			replaced_by: None,
			retired: None,
			started_at: Some(now),
			last_change_at: Some(now),
		},
	);
	crate::database::lock_order::execute_row_update::<crate::domain::Thread>(
		tx.as_mut(),
		crate::database::lock_order::LockResource::Threads,
		card_thread,
		|update| {
			update
				.value(
					Alias::new("task_plan"),
					json!({
						"plan": active_plan,
						"cards": {"ocr_task": subnode_thread.id},
						"results": [],
						"proposals": []
					}),
				)
				.and_where(Expr::col("id").eq(Expr::value(card_thread)));
		},
	)
	.await
	.unwrap()
	.unwrap();
	tx.commit().await.unwrap();
	QueueCard {
		card: card_thread,
		team: subnode_thread.id,
		stream,
		sequence: seq,
	}
}

/// The report of the fixture's Node as `viewer` reads it.
async fn report_for(env: &FixtureEnv, viewer: &SubjectIdentity) -> ReportSnapshot {
	let mut access = Access::begin(&env.store, viewer).await.unwrap();
	access.lists = true;
	let report = node_report(&mut access, env.node.clone()).await;
	access.finish(report).await.unwrap()
}

/// The report of `viewer` with what an App Run would keep of its read.
async fn report_with_sources(
	env: &FixtureEnv,
	viewer: &SubjectIdentity,
) -> (ReportSnapshot, Sources) {
	let mut access = Access::begin(&env.store, viewer).await.unwrap();
	access.lists = true;
	access.use_node(env.node.clone()).await.unwrap();
	let read = report(&mut access, env.node.clone()).await;
	access.finish(read).await.unwrap()
}

/// Read the board and the report as `viewer` and check that they agree.
async fn report_matching_board(env: &FixtureEnv, viewer: &SubjectIdentity) -> ReportSnapshot {
	let mut access = Access::begin(&env.store, viewer).await.unwrap();
	access.lists = true;
	let board = kanban::board(&mut access, env.node.clone(), &Cursors::default()).await;
	let board = access.finish(board).await.unwrap();
	let report = report_for(env, viewer).await;
	for (counted, page) in [
		(report.kanban_columns.planning, &board.planning),
		(report.kanban_columns.your_turn, &board.your_turn),
		(report.kanban_columns.doing, &board.doing),
		(report.kanban_columns.stuck, &board.stuck),
		(report.kanban_columns.ended, &board.ended),
	] {
		assert_eq!(counted, page.cards.len() as u64);
	}
	report
}

/// Record how `run` ended for a Task that already has its final status.
async fn settle(
	env: &FixtureEnv,
	tx: &mut crate::database::native::Transaction,
	task: Uuid,
	run: Uuid,
	disposition: RunDisposition,
) {
	settlement_repo::seed_run_attempt_in(tx.as_mut(), &env.tenant, task, run, 0, disposition)
		.await
		.unwrap();
}

fn unavailable() -> RunDisposition {
	RunDisposition::Failed {
		failure: BoundaryFailure::Provider(ProviderFailureCode::ServiceUnavailable),
	}
}

#[rstest]
#[tokio::test]
async fn queue_progress_and_report_separate_failed_fold_conflict_and_cancelled(
	#[future] database: DatabaseFixture,
) {
	let database = database.await;
	let env = FixtureEnv::new(&database, "reports-q1902").await;
	let queue = seed_queue_card(&env).await;
	let card_thread = queue.card;

	let cache = crate::cache::JournalCache::in_memory_default();
	let mut access = Access::begin(&env.store, &env.alice).await.unwrap();
	let activity = plan::activity_cached(&mut **access.tx, card_thread, env.node.as_str(), &cache)
		.await
		.unwrap()
		.expect("plan activity present");
	let q = activity
		.tasks
		.iter()
		.find(|t| t.task == "ocr_task")
		.and_then(|t| t.queue)
		.expect("queue progress present");
	assert_eq!(q.done, 6);
	assert_eq!(q.completed, 0);
	assert_eq!(q.failed, 5);
	assert_eq!(q.cancelled, 1);
	assert_eq!(q.running, 0);
	assert_eq!(q.left, 0);

	let read = plan::view(&mut access, card_thread).await.unwrap();
	let wake = plan::wake_for_conductor(&mut access, card_thread)
		.await
		.unwrap()
		.expect("a Card with a plan has a wake summary");
	// `task_plan_read` and the wake show the same progress, beside the counts of
	// the same state.
	assert_eq!(wake.tasks[0].queue, Some(q));
	assert_eq!(
		json!(read)["activity"][0]["queue"],
		json!({"done":6,"completed":0,"failed":5,"cancelled":1,"running":0,"left":0})
	);
	let woken = wake
		.settlement
		.expect("a Card with a plan has a settlement summary");
	access.finish(Ok::<(), crate::Error>(())).await.unwrap();

	// Each item counts once by the queue's own state, its Item Task never beside
	// it. The item nothing ever ran is among them.
	let report = report_matching_board(&env, &env.alice).await;
	assert_eq!(report.rollup.total, 7);
	assert_eq!(report.rollup.failed, 5);
	assert_eq!(report.rollup.cancelled, 1);
	// Its end is on record too, once, and is not taken for the end of the Root.
	assert_eq!(report.outcomes.cancelled, 1);
	let mut tx = env.begin().await;
	let id = SettlementId::for_unstarted_item(queue.team, "ocr", "item-6");
	let record = settlement_repo::by_id_in(tx.as_mut(), &env.tenant, id)
		.await
		.unwrap()
		.unwrap();
	assert!(matches!(
		record.outcome(),
		SettlementOutcome::PreStartTermination {
			end: PreStartTermination::QueueItem { item_id, .. }
		} if item_id == "item-6"
	));
	let root = lineage::root_task_id_of_thread_in(tx.as_mut(), &env.tenant, card_thread)
		.await
		.unwrap()
		.unwrap();
	assert!(
		settlement_repo::latest_for_task_in(tx.as_mut(), root)
			.await
			.unwrap()
			.is_none()
	);
	tx.commit().await.unwrap();
	assert_eq!(report.failed.len(), 5);
	assert!(
		report
			.failed
			.iter()
			.all(|row| row.queue.as_deref() == Some("ocr") && row.item_id.is_some())
	);
	// The Conductor reads the same counts when it wakes and in its plan.
	assert_eq!(read.settlement_rollup.as_ref(), Some(&report.rollup));
	assert_eq!(read.deliverables, Some(report.deliverables));
	assert_eq!(woken.rollup, report.rollup);
	assert_eq!(woken.deliverables, report.deliverables);
	assert_eq!(
		report.queue_counts,
		Some(QueueOutcomeCounts {
			done: 6,
			completed: 0,
			failed: 5,
			cancelled: 1,
			running: 0,
			left: 0,
		})
	);
}

#[rstest]
#[tokio::test]
async fn retried_task_and_conductor_reports_parity_match_without_double_counting(
	#[future] database: DatabaseFixture,
) {
	let database = database.await;
	let env = FixtureEnv::new(&database, "reports-parity").await;
	let mut tx = env.begin().await;
	let (card_thread, root_run) = env.seed_conducted_card(&mut tx, "Parity Card").await;
	let root_task = root_run.task_id;
	let retried_task = seed_child_task(
		&env,
		&mut tx,
		card_thread,
		root_task,
		"Retried worker",
		TaskStatus::Completed,
	)
	.await;
	let failed_task = seed_child_task(
		&env,
		&mut tx,
		card_thread,
		root_task,
		"Auth failed worker",
		TaskStatus::Failed,
	)
	.await;

	// Attempt 1 failed, Attempt 2 succeeded: completed=1, failed=0, historical_failed=1.
	let retried_run = seed_run(
		&env,
		&mut tx,
		card_thread,
		retried_task,
		RunControl::Active,
		false,
	)
	.await;
	settlement_repo::seed_run_attempt_in(
		tx.as_mut(),
		&env.tenant,
		retried_task,
		retried_run,
		0,
		RunDisposition::Failed {
			failure: BoundaryFailure::Provider(ProviderFailureCode::ServiceUnavailable),
		},
	)
	.await
	.unwrap();
	settlement_repo::seed_run_attempt_in(
		tx.as_mut(),
		&env.tenant,
		retried_task,
		retried_run,
		1,
		RunDisposition::Completed { verdict_ref: None },
	)
	.await
	.unwrap();

	let failed_run = seed_run(
		&env,
		&mut tx,
		card_thread,
		failed_task,
		RunControl::Active,
		false,
	)
	.await;
	settlement_repo::seed_run_attempt_in(
		tx.as_mut(),
		&env.tenant,
		failed_task,
		failed_run,
		0,
		RunDisposition::Failed {
			failure: BoundaryFailure::Authority(ForbiddenReason::ReadRecheckFailed),
		},
	)
	.await
	.unwrap();

	let deliv = DeliverableId::new();
	lineage::record_produced_in(
		tx.as_mut(),
		&env.tenant,
		root_task,
		&ProducedDeliverable::new(
			deliv,
			AttemptId::new(),
			failed_task.to_string(),
			DeliverableKind::DriveFile,
			Some(Sha256Digest::parse(&"a".repeat(64)).unwrap()),
			Some(128),
		)
		.unwrap(),
	)
	.await
	.unwrap();
	lineage::apply_replace_in(
		tx.as_mut(),
		&env.tenant,
		root_task,
		&failed_task.to_string(),
		&[deliv],
		Uuid::new_v4(),
		&NonEmptyReason::parse("Corrected").unwrap(),
		Utc::now(),
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();

	let mut plan_access = Access::begin(&env.store, &env.alice).await.unwrap();
	let plan_snapshot = plan::view(&mut plan_access, card_thread).await.unwrap();
	plan_access
		.finish(Ok::<(), crate::Error>(()))
		.await
		.unwrap();

	let mut report_access = Access::begin(&env.store, &env.alice).await.unwrap();
	let report = node_report(&mut report_access, env.node.clone())
		.await
		.unwrap();
	report_access
		.finish(Ok::<(), crate::Error>(()))
		.await
		.unwrap();

	assert_eq!(
		plan_snapshot.settlement_rollup.as_ref(),
		Some(&report.rollup)
	);
	assert_eq!(plan_snapshot.deliverables, Some(report.deliverables));
	assert_eq!(report.deliverables.tainted, 1);
	assert_eq!(report.rollup.total, 3); // root (running) + retried (completed) + failed (failed)
	assert_eq!(report.rollup.running, 1);
	assert_eq!(report.rollup.completed, 1);
	assert_eq!(report.rollup.failed, 1);
	assert_eq!(report.rollup.historical_failed_attempts, 2);
	assert_eq!(report.rollup.tainted, 2); // failed_task + root_task
	// The Card itself goes on, so it is not stopped; only its Task failed.
	assert!(report.stopped.is_empty());
	let [failed] = report.failed.as_slice() else {
		panic!("one failed Task: {:?}", report.failed);
	};
	assert_eq!(failed.task_id, Some(failed_task));
	assert_eq!(failed.thread_id, card_thread);
	assert!(failed.tainted);
	let facts = failed.settlement.as_ref().unwrap();
	// ADR 0120/0253: authority reason collapses to public code only.
	assert_eq!(
		facts.failure_public_code.as_deref(),
		Some("authority.denied")
	);
	assert_eq!(facts.retry_class, RetryClass::RequiresHuman);
	assert_eq!(report.outcomes.completed_unjudged, 1);
	assert_eq!(report.outcomes.failed, 1);
}

#[rstest]
#[tokio::test]
async fn hidden_threads_are_excluded_and_silent_nodes_are_surfaced(
	#[future] database: DatabaseFixture,
) {
	let database = database.await;
	let env = FixtureEnv::new(&database, "reports-visibility").await;
	let mut tx = env.begin().await;
	let (visible_card, visible_root_run) = env.seed_conducted_card(&mut tx, "Visible Card").await;
	let (secret_card, secret_root_run) = env.seed_conducted_card(&mut tx, "Secret Card").await;
	crate::database::lock_order::execute_row_update::<crate::domain::Thread>(
		tx.as_mut(),
		crate::database::lock_order::LockResource::Threads,
		secret_card,
		|update| {
			update
				.value(Alias::new("node_readable"), false)
				.and_where(Expr::col("id").eq(Expr::value(secret_card)));
		},
	)
	.await
	.unwrap()
	.unwrap();
	set_task_status(&mut tx, secret_root_run.task_id, TaskStatus::Failed).await;
	settlement_repo::seed_run_attempt_in(
		tx.as_mut(),
		&env.tenant,
		secret_root_run.task_id,
		secret_root_run.id,
		0,
		RunDisposition::Failed {
			failure: BoundaryFailure::Authority(ForbiddenReason::PolicyDenied),
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();

	let restricted = serde_json::from_value(json!({
		"tenant": env.tenant,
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
				"id": "bob-visible-only",
				"effect": "allow",
				"subjects": {"ids": ["bob"]},
				"actions": ["node.use", "thread.read", "task.read", "run.read", "federation.discover"],
				"resources": {"kinds": ["node", "thread", "task", "run"]}
			},
			{
				"id": "bob-deny-secret-thread",
				"effect": "deny",
				"subjects": {"ids": ["bob"]},
				"actions": ["thread.read", "task.read", "run.read"],
				"resources": {"kinds": ["thread"], "ids": [secret_card.to_string()]}
			}
		]
	}))
	.unwrap();
	env.authorization
		.replace(&env.tenant, 1, restricted, "fixture")
		.await
		.unwrap();

	let mut alice_access = Access::begin(&env.store, &env.alice).await.unwrap();
	let alice_report = node_report(&mut alice_access, env.node.clone())
		.await
		.unwrap();
	alice_access
		.finish(Ok::<(), crate::Error>(()))
		.await
		.unwrap();
	assert_eq!(alice_report.rollup.total, 2);
	assert_eq!(alice_report.rollup.failed, 1);
	assert_eq!(alice_report.stopped.len(), 1);
	assert_eq!(
		alice_report.stopped[0].root_task_id,
		secret_root_run.task_id
	);
	assert_eq!(alice_report.stopped[0].reason, StopReason::Failed);
	assert!(alice_report.stopped[0].settlement.is_some());

	let mut bob_access = Access::begin(&env.store, &env.bob).await.unwrap();
	let bob_report = node_report(&mut bob_access, env.node.clone())
		.await
		.unwrap();
	bob_access.finish(Ok::<(), crate::Error>(())).await.unwrap();
	assert_eq!(bob_report.scope.policy_revision, 2);
	assert_eq!(bob_report.rollup.total, 1);
	assert_eq!(bob_report.rollup.failed, 0);
	assert!(bob_report.stopped.is_empty() && bob_report.failed.is_empty());
	assert_eq!(bob_report.kanban_columns.planning, 1);
	assert_eq!(bob_report.kanban_columns.stuck, 0);
	assert_ne!(visible_card, secret_card);
	assert_eq!(visible_root_run.thread_id, visible_card);

	// Verify ADR 0133 silent Node handling via classify_row on a silenced remote check.
	let mut silent_access = Access::begin(&env.store, &env.bob).await.unwrap();
	silent_access.row_silence = Some("peer-silent".into());
	let vis = silent_access
		.classify_row(Err(crate::Error::NodeUnreachable {
			node: "peer-silent".into(),
			after_effect: false,
		}))
		.await
		.unwrap();
	assert_eq!(vis, RowVisibility::Unconfirmed("peer-silent".into()));
	silent_access
		.finish(Ok::<(), crate::Error>(()))
		.await
		.unwrap();
}

/// App tasks need the same column as the board, without loading display fields.
async fn task_columns(env: &FixtureEnv, viewer: &SubjectIdentity) -> BTreeMap<Uuid, BoardColumn> {
	let mut access = Access::begin(&env.store, viewer).await.unwrap();
	access.lists = true;
	let (columns, sql) =
		statements::recorded(kanban::card_columns(&mut access, env.node.clone())).await;
	let columns = access.finish(columns).await.unwrap();
	assert!(!sql.is_empty(), "the recorder must observe the read");
	for query in sql {
		assert!(
			!query.contains("workspace_deliverable_lineage_events")
				&& !query.contains("execution_task_capacity_waits")
				&& !query.contains("task.abandoned"),
			"unexpected Card detail read: {query}"
		);
	}
	columns
}

#[rstest]
#[tokio::test]
async fn kanban_column_precedence_matches_report_snapshot(#[future] database: DatabaseFixture) {
	let database = database.await;
	let env = FixtureEnv::new(&database, "reports-kanban").await;
	let mut tx = env.begin().await;

	// 1. Planning: conducted, open, no team
	let (planning, _) = env.seed_conducted_card(&mut tx, "Planning").await;

	// 2. YourTurn beats Stuck: failed root whose Run asks a question
	let (your_turn, your_turn_run) = env.seed_conducted_card(&mut tx, "YourTurn").await;
	set_task_status(&mut tx, your_turn_run.task_id, TaskStatus::Failed).await;
	update_run_state(&mut tx, your_turn_run.id, RunControl::Paused, false).await;
	ask(&env, &mut tx, your_turn, your_turn_run.id).await;

	// 3. Doing: direct thread (not conducted), running
	let (doing, doing_run) = env.seed_conducted_card(&mut tx, "Doing").await;
	crate::database::lock_order::execute_row_update::<crate::domain::Thread>(
		tx.as_mut(),
		crate::database::lock_order::LockResource::Threads,
		doing,
		|update| {
			update
				.value(Alias::new("conducted"), false)
				.and_where(Expr::col("id").eq(Expr::value(doing)));
		},
	)
	.await
	.unwrap()
	.unwrap();
	set_task_status(&mut tx, doing_run.task_id, TaskStatus::Running).await;

	// 4. Stuck: conducted, paused root run
	let (stuck, stuck_run) = env.seed_conducted_card(&mut tx, "Stuck").await;
	update_run_state(&mut tx, stuck_run.id, RunControl::Paused, false).await;

	// 5. Ended beats YourTurn and Stuck: closed thread
	let (ended, ended_run) = env.seed_conducted_card(&mut tx, "Ended").await;
	set_task_status(&mut tx, ended_run.task_id, TaskStatus::Failed).await;
	crate::database::lock_order::execute_row_update::<crate::domain::Thread>(
		tx.as_mut(),
		crate::database::lock_order::LockResource::Threads,
		ended,
		|update| {
			update
				.value(Alias::new("closed_at"), Utc::now())
				.and_where(Expr::col("id").eq(Expr::value(ended)));
		},
	)
	.await
	.unwrap()
	.unwrap();
	tx.commit().await.unwrap();

	assert_eq!(
		task_columns(&env, &env.alice).await,
		BTreeMap::from([
			(planning, BoardColumn::Planning),
			(your_turn, BoardColumn::YourTurn),
			(doing, BoardColumn::Doing),
			(stuck, BoardColumn::Stuck),
			(ended, BoardColumn::Ended),
		])
	);
	let report = report_matching_board(&env, &env.alice).await;
	assert_eq!(report.kanban_columns.planning, 1);
	assert_eq!(report.kanban_columns.your_turn, 1);
	assert_eq!(report.kanban_columns.doing, 1);
	assert_eq!(report.kanban_columns.stuck, 1);
	assert_eq!(report.kanban_columns.ended, 1);
	let [stopped] = report.stopped.as_slice() else {
		panic!("one stopped Card: {:?}", report.stopped);
	};
	assert_eq!(stopped.root_task_id, stuck_run.task_id);
	assert_eq!(stopped.reason, StopReason::Paused);
}

/// A question the Run waits on, which any reader of the Thread may answer.
async fn ask(
	env: &FixtureEnv,
	tx: &mut crate::database::native::Transaction,
	thread: Uuid,
	run: Uuid,
) {
	use aidash_domain::run_state::{ResumeState, RunState, WaitingState};
	let id = Uuid::new_v4();
	native::query(
		&Query::insert()
			.into_table(Alias::new("human_requests"))
			.columns(
				[
					"id",
					"tenant",
					"thread_id",
					"run_id",
					"kind",
					"prompt",
					"request_key",
				]
				.map(Alias::new),
			)
			.values_panic([
				id.into_value(),
				env.tenant.clone().into_value(),
				thread.into_value(),
				run.into_value(),
				"QUESTION".into_value(),
				"Which edition?".into_value(),
				id.to_string().into_value(),
			])
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut **tx)
	.await
	.unwrap();
	// The database derives the Run's human request from what it waits on.
	let pending = aidash_domain::run_state::encode(
		&RunState::Waiting(Box::new(WaitingState::Human {
			request_id: id,
			answer_by: None,
			resume: ResumeState::Ready(Default::default()),
		})),
		&Default::default(),
	)
	.unwrap();
	crate::database::lock_order::execute_update_for_mode(
		&mut **tx,
		crate::database::lock_order::LockResource::TaskExecutions,
		vec![crate::database::lock_order::LockKey::Uuid(run)],
		crate::database::lock_order::LockMode::NoKeyUpdate,
		true,
		|update| {
			update
				.value(Alias::new("phase"), "WAITING")
				.value(Alias::new("pending"), pending)
				.and_where(Expr::col("id").eq(Expr::value(run)));
		},
	)
	.await
	.unwrap();
}

/// A team's queue opens only with a member's Task and the Run it works in, as in
/// the Conductor's plan. One without the other shows no item.
#[rstest]
#[tokio::test]
async fn a_queue_stays_hidden_from_a_viewer_who_cannot_read_a_members_run(
	#[future] database: DatabaseFixture,
) {
	let database = database.await;
	let env = FixtureEnv::new(&database, "reports-queue-sight").await;
	let mut queue = seed_queue_card(&env).await;
	let mut tx = env.begin().await;
	let task = seed_child_task(
		&env,
		&mut tx,
		queue.team,
		None,
		"Collector",
		TaskStatus::Running,
	)
	.await;
	let run = seed_run(&env, &mut tx, queue.team, task, RunControl::Active, false).await;
	for (key, change) in [
		(
			"sight:join",
			Change::ParticipantJoined {
				participant: "collector".into(),
				task,
			},
		),
		(
			"sight:bind",
			Change::RunBound {
				participant: "collector".into(),
				run,
			},
		),
	] {
		append_event(
			&queue.stream,
			&mut tx,
			&mut queue.sequence,
			queue.card,
			Utc::now(),
			key,
			change,
		)
		.await;
	}
	tx.commit().await.unwrap();

	let open = report_for(&env, &env.bob).await;
	assert_eq!(open.queue_counts.map(|counts| counts.done), Some(6));

	env.hide_run_from(1, "bob", run).await;
	let hidden = report_for(&env, &env.bob).await;
	// The Card's own team has a queue too, and no item in it.
	assert_eq!(hidden.queue_counts, Some(QueueOutcomeCounts::default()));
	assert!(hidden.failed.iter().all(|row| row.queue.is_none()));
	// The person who asked for the Card keeps the whole of it.
	let (owner, sources) = report_with_sources(&env, &env.alice).await;
	assert_eq!(owner.queue_counts, open.queue_counts);
	assert!(sources.records.contains(&(queue.team, "run", run)));
	assert!(!sources.owned, "others are judged by the member's rows");

	// With no member left to judge others by, the counts stay the owner's.
	env.hide_run_from(2, "alice", run).await;
	let (owner, sources) = report_with_sources(&env, &env.alice).await;
	assert_eq!(owner.queue_counts, open.queue_counts);
	assert!(!sources.records.contains(&(queue.team, "run", run)));
	assert!(sources.owned);
}

/// The Card `thread` on the board as `viewer` reads it.
async fn card_as(env: &FixtureEnv, viewer: &SubjectIdentity, thread: Uuid) -> KanbanCard {
	let mut access = Access::begin(&env.store, viewer).await.unwrap();
	access.lists = true;
	let board = kanban::board(&mut access, env.node.clone(), &Cursors::default()).await;
	let board = access.finish(board).await.unwrap();
	[
		board.planning,
		board.your_turn,
		board.doing,
		board.stuck,
		board.ended,
	]
	.into_iter()
	.flat_map(|page| page.cards)
	.find(|card| card.thread_id == thread)
	.expect("the Card itself stays readable")
}

/// A viewer may keep the Card and all its Runs while losing the only
/// Budget that covers it. Neither tier may retain the previous projection.
#[rstest]
#[tokio::test]
async fn card_spend_follows_the_viewers_budget_permission(#[future] database: DatabaseFixture) {
	let database = database.await;
	let env = FixtureEnv::new(&database, "card-budget").await;
	let mut tx = env.begin().await;
	let (card, _) = env.seed_conducted_card(&mut tx, "Budget").await;
	crate::apps::identity::repositories::budgets::insert(
		&mut *tx,
		&env.tenant,
		&aidash_domain::budgets::Definition {
			scope: aidash_domain::budgets::Scope::Tenant,
			period: Default::default(),
			soft_limit_nanocredits: None,
			hard_limit_nanocredits: Some(100_000),
			on_hard_limit: Default::default(),
			recipients: Vec::new(),
		},
		"alice",
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	for allowed in [true, false] {
		if !allowed {
			let bundle = serde_json::from_value(json!({
                "tenant":env.tenant, "subjects":{"alice":{"kind":"user"},"bob":{"kind":"user"}},
                "policies":[
                    {"id":"all","effect":"allow","subjects":{"any":true},"actions":["*"],"resources":{"kinds":["*"]}},
                    {"id":"hide-budget","effect":"deny","subjects":{"ids":["bob"]},"actions":["budget.manage"],"resources":{"kinds":["tenant"]}}
                ]
            })).unwrap();
			env.authorization
				.replace(&env.tenant, 1, bundle, "fixture")
				.await
				.unwrap();
		}
		let tile = card_as(&env, &env.bob, card).await;
		let mut access = Access::begin(&env.store, &env.bob).await.unwrap();
		let result = crate::apps::workspaces::repositories::outcome::detail(
			&mut access,
			card,
			Some(tile.number),
		)
		.await;
		let detail = access.finish(result).await.unwrap().unwrap();
		assert_eq!(tile.flow_spend_nanocredits, allowed.then_some(0));
		assert_eq!(tile.budget_limit_nanocredits, allowed.then_some(100_000));
		assert_eq!(detail.flow_spend_nanocredits, allowed.then_some(0));
		assert_eq!(detail.budget_limit_nanocredits, allowed.then_some(100_000));
		assert_eq!(detail.budget_scope.as_deref(), allowed.then_some("tenant"));
	}
}

/// The policy may hide the Thread of a team and still let its Tasks through. The
/// Card then shows neither those Tasks nor what waits in them, in both views.
#[rstest]
#[tokio::test]
async fn work_in_a_hidden_team_thread_does_not_reach_its_card(#[future] database: DatabaseFixture) {
	let database = database.await;
	let env = FixtureEnv::new(&database, "reports-hidden-team").await;
	let queue = seed_queue_card(&env).await;
	let mut tx = env.begin().await;
	let task = seed_child_task(
		&env,
		&mut tx,
		queue.team,
		None,
		"Secret work",
		TaskStatus::Running,
	)
	.await;
	let run = seed_run(&env, &mut tx, queue.team, task, RunControl::Paused, false).await;
	ask(&env, &mut tx, queue.team, run).await;
	tx.commit().await.unwrap();

	let open = card_as(&env, &env.bob, queue.card).await;
	assert_eq!(open.column, BoardColumn::YourTurn);
	assert_eq!(open.open_questions, 1);
	assert_eq!(
		open.your_turn_reason,
		Some(aidash_domain::threads::kanban::YourTurnReason::HumanRequest)
	);

	env.hide_from(1, "bob", "thread", queue.team).await;
	let hidden = card_as(&env, &env.bob, queue.card).await;
	assert_ne!(hidden.column, BoardColumn::YourTurn);
	assert_eq!(
		task_columns(&env, &env.bob).await[&queue.card],
		hidden.column
	);
	assert_eq!(hidden.open_questions, 0);
	assert_eq!(hidden.your_turn_reason, None);
	assert!(
		hidden.tasks_by_status.values().sum::<u64>() < open.tasks_by_status.values().sum::<u64>(),
		"no Task of the hidden Thread is counted"
	);
	let report = report_matching_board(&env, &env.bob).await;
	assert_eq!(report.kanban_columns.your_turn, 0);
	assert_eq!(report.queue_counts, Some(QueueOutcomeCounts::default()));
}

/// A readable Task keeps its own status, but what its hidden Run says about the
/// end stays hidden (P1 of the !2095 review).
#[rstest]
#[tokio::test]
async fn a_hidden_run_gives_no_failure_facts(#[future] database: DatabaseFixture) {
	let database = database.await;
	let env = FixtureEnv::new(&database, "reports-hidden-run").await;
	let mut tx = env.begin().await;
	let (card, root) = env.seed_conducted_card(&mut tx, "Hidden Run").await;
	let task = seed_child_task(
		&env,
		&mut tx,
		card,
		root.task_id,
		"Worker",
		TaskStatus::Failed,
	)
	.await;
	let run = seed_run(&env, &mut tx, card, task, RunControl::Active, false).await;
	settle(&env, &mut tx, task, run, unavailable()).await;
	tx.commit().await.unwrap();
	env.hide_run_from(1, "bob", run).await;

	let seen = report_for(&env, &env.alice).await;
	assert_eq!(seen.outcomes.failed, 1);
	assert_eq!(seen.rollup.historical_failed_attempts, 1);
	assert_eq!(
		seen.failed[0].settlement.as_ref().unwrap().retry_class,
		RetryClass::SameGoalEligible
	);

	let hidden = report_for(&env, &env.bob).await;
	assert_eq!(hidden.rollup.failed, 1);
	assert_eq!(hidden.failed[0].task_id, Some(task));
	assert_eq!(hidden.failed[0].settlement, None);
	assert_eq!(hidden.outcomes, SettledOutcomeCounts::default());
	assert_eq!(hidden.rollup.historical_failed_attempts, 0);
}

/// A Conductor that wakes learns which boundary failed each Task, even when the
/// Task could store no Completion Message (#1736). A Run it may not read tells
/// it nothing.
#[rstest]
#[tokio::test]
async fn a_wake_tells_a_provider_failure_from_a_runner_failure(
	#[future] database: DatabaseFixture,
) {
	let database = database.await;
	let env = FixtureEnv::new(&database, "reports-wake-causes").await;
	let queue = seed_queue_card(&env).await;
	let mut tx = env.begin().await;
	let mut ended = Vec::new();
	for (title, failure) in [
		(
			"Provider",
			BoundaryFailure::Provider(ProviderFailureCode::ServiceUnavailable),
		),
		(
			"Runner",
			BoundaryFailure::Runner(RunnerFailureCode::DiskFull),
		),
	] {
		let task =
			seed_child_task(&env, &mut tx, queue.team, None, title, TaskStatus::Failed).await;
		let run = seed_run(&env, &mut tx, queue.team, task, RunControl::Active, false).await;
		let disposition = RunDisposition::Failed {
			failure: failure.clone(),
		};
		settle(&env, &mut tx, task, run, disposition).await;
		ended.push((task, run, failure));
	}
	tx.commit().await.unwrap();
	env.hide_run_from(1, "bob", ended[1].1).await;

	let told = async |viewer: &SubjectIdentity| {
		let mut access = Access::begin(&env.store, viewer).await.unwrap();
		let wake = plan::wake_for_conductor(&mut access, queue.card).await;
		let settled = access.finish(wake).await.unwrap().unwrap().settlement;
		settled
			.unwrap()
			.failures
			.iter()
			.map(|failure| {
				assert_eq!(failure.thread_id, queue.team);
				let cause = failure.cause().same_node_failure().cloned().unwrap();
				(failure.task_id, cause)
			})
			.collect::<BTreeMap<_, _>>()
	};
	assert_eq!(
		told(&env.alice).await,
		ended
			.iter()
			.map(|(task, _, failure)| (*task, failure.clone()))
			.collect::<BTreeMap<_, _>>()
	);
	assert_eq!(
		told(&env.bob).await,
		BTreeMap::from([(ended[0].0, ended[0].2.clone())])
	);
}

/// A Card can run a team without a Task Plan. The team's journal is on the Card
/// and its members work in a nested Thread: the record names an item by the first
/// and the viewer is asked about the second. The Conductor hears how such work
/// failed as well, although it has no plan to read (#1902, #1736).
#[rstest]
#[tokio::test]
async fn a_team_without_a_plan_reports_its_items_and_wakes_with_causes(
	#[future] database: DatabaseFixture,
) {
	let database = database.await;
	let env = FixtureEnv::new(&database, "reports-direct-team").await;
	let mut tx = env.begin().await;
	let (card, root) = env.seed_conducted_card(&mut tx, "Direct team").await;
	let scratch_space_id = crate::apps::workspaces::repositories::scratch::thread_space_id(
		tx.as_mut(),
		&env.tenant,
		card,
	)
	.await
	.unwrap();
	let nested = env
		.store
		.create_thread_in(
			&mut tx,
			crate::store::ThreadInsert {
				card_thread_id: Some(card),
				id: Uuid::new_v4(),
				tenant: &env.tenant,
				node: &env.node,
				title: "Team",
				scratch_space_id,
				created_by: "alice",
				completion_review: None,
			},
		)
		.await
		.unwrap()
		.id;
	env.store
		.record_thread_tenant_in(&mut tx, nested, &env.tenant, "alice")
		.await
		.unwrap();
	let subnode = Uuid::new_v4();
	crate::database::lock_order::execute_fresh_row(
		tx.as_mut(),
		crate::database::lock_order::LockResource::Subnodes,
		crate::database::lock_order::LockKey::Uuid(subnode),
		None,
		|insert| {
			insert
				.columns(
					[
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
					]
					.map(Alias::new),
				)
				.values_panic([
					subnode.into_value(),
					env.tenant.clone().into_value(),
					env.store
						.deployment
						.node(env.node.clone())
						.to_string()
						.into_value(),
					root.id.into_value(),
					root.task_id.into_value(),
					root.agent_id.clone().into_value(),
					root.agent_version.clone().into_value(),
					root.agent_id.clone().into_value(),
					root.agent_version.clone().into_value(),
					json!({"tools": [], "secrets": []}).into_value(),
					nested.into_value(),
					"Team".into_value(),
					"active".into_value(),
					Utc::now().into_value(),
					"direct".into_value(),
					"direct".into_value(),
				]);
		},
	)
	.await
	.unwrap();

	let stream = Stream {
		tenant: env.tenant.clone(),
		node: env.node.as_str().into(),
		card,
		subnode: card,
	};
	let document =
		aidash_domain::topology::parse(&queue_topology_doc(2).to_string(), &ALL_PARTICIPANTS)
			.unwrap();
	let applied = stream
		.append(
			&mut *tx,
			Command {
				sender_task: None,
				expected_sequence: 0,
				cause: None,
				dedup_key: "direct:apply".into(),
				trace_id: card,
				at: Utc::now(),
				change: Change::TopologyApplied(Box::new(
					aidash_domain::topology::journal::AppliedTopology {
						document,
						conductor: root.id,
						links: BTreeMap::new(),
						limits: BTreeMap::new(),
						bindings: BTreeMap::new(),
						confirmed_inputs: vec![],
					},
				)),
			},
			Some(subnode),
		)
		.await
		.unwrap();
	assert!(matches!(
		applied,
		Append::Written(ref event, _, _) if !matches!(event.change, Change::Refused(_))
	));
	let item = seed_child_task(&env, &mut tx, nested, None, "item-1", TaskStatus::Running).await;
	let run = seed_run(&env, &mut tx, nested, item, RunControl::Active, false).await;
	let mut sequence = 1;
	for (key, change) in [
		(
			"direct:enqueue",
			Change::Enqueued {
				queue: "ocr".into(),
				waiter: None,
				wave: Some("w1".into()),
				items: ["item-1", "item-2"]
					.map(|id| QueueItemSpec {
						item_id: id.into(),
						instruction: id.into(),
						inputs: vec![],
						completion_criteria: None,
						evidence_requirements: vec![],
					})
					.into(),
			},
		),
		(
			"direct:dispatch",
			Change::ItemDispatched {
				queue: "ocr".into(),
				item: "item-1".into(),
				task: item,
				investigate: false,
				budget_refused: false,
				thread: Some(nested),
			},
		),
		(
			"direct:fail",
			Change::Settled {
				queue: "ocr".into(),
				item: "item-1".into(),
				task: item,
				outcome: Outcome::Failed("The provider is down".into()),
			},
		),
	] {
		append_event(
			&stream,
			&mut tx,
			&mut sequence,
			card,
			Utc::now(),
			key,
			change,
		)
		.await;
	}
	set_task_status(&mut tx, item, TaskStatus::Failed).await;
	settle(&env, &mut tx, item, run, unavailable()).await;
	// A Task of whoever works for the item, in the same nested Thread.
	let worker =
		seed_child_task(&env, &mut tx, nested, None, "Worker", TaskStatus::Completed).await;
	crate::database::lock_order::execute_row_update::<crate::domain::Task>(
		tx.as_mut(),
		crate::database::lock_order::LockResource::Tasks,
		worker,
		|update| {
			update
				.value(Alias::new("work_queue_item_task_id"), item)
				.and_where(Expr::col("id").eq(Expr::value(worker)));
		},
	)
	.await
	.unwrap()
	.unwrap();
	let mut team =
		crate::apps::identity::services::execution::conductor::journal::read(&mut *tx, card)
			.await
			.unwrap()
			.unwrap();
	team.change_in(
		&env.store,
		&mut *tx,
		Change::QueuesClosed {
			reason: "Not needed".into(),
		},
		"direct:close".into(),
	)
	.await
	.unwrap();
	let worker: Task = crate::database::query_as(
		&Query::select()
			.column(ColumnRef::Asterisk)
			.from(Alias::new("tasks"))
			.and_where(Expr::col("id").eq(Expr::value(worker)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(&mut *tx)
	.await
	.unwrap();
	assert_eq!(
		lineage::consumer_keys_in(tx.as_mut(), &env.tenant, root.task_id, &worker)
			.await
			.unwrap(),
		[
			worker.id.to_string(),
			lineage::work_queue_consumer_key(card, "ocr", "item-1"),
		]
	);
	tx.commit().await.unwrap();

	let report = report_for(&env, &env.alice).await;
	assert_eq!(
		report.queue_counts,
		Some(QueueOutcomeCounts {
			done: 2,
			completed: 0,
			failed: 1,
			cancelled: 1,
			running: 0,
			left: 0,
		})
	);
	assert_eq!(
		report.outcomes.cancelled, 1,
		"the end of the item that never started is found"
	);
	assert_eq!(report.outcomes.failed, 1);

	// Whoever may not read the nested Thread sees none of it.
	env.hide_from(1, "bob", "thread", nested).await;
	let hidden = report_for(&env, &env.bob).await;
	assert_eq!(hidden.queue_counts, None);
	assert_eq!(hidden.outcomes, SettledOutcomeCounts::default());

	// The Conductor reads under its own lease, which reaches its Card alone.
	let mut lease = Access::begin(&env.store, &env.alice).await.unwrap();
	lease.context = json!({"thread_id": card});
	let mut access = Access::under_lease(&lease).await.unwrap();
	let wake = plan::wake_for_conductor(&mut access, card).await;
	let wake = access
		.finish(wake)
		.await
		.unwrap()
		.expect("the team's work is told without a plan");
	lease.finish(Ok::<(), crate::Error>(())).await.unwrap();
	assert!(wake.tasks.is_empty() && wake.not_started.is_empty());
	let settled = wake.settlement.unwrap();
	assert_eq!(settled.rollup.failed, 1);
	let [failure] = settled.failures.as_slice() else {
		panic!("one failure: {:?}", settled.failures);
	};
	assert_eq!((failure.task_id, failure.thread_id), (item, nested));
	assert_eq!(
		failure.cause().same_node_failure(),
		Some(&BoundaryFailure::Provider(
			ProviderFailureCode::ServiceUnavailable
		))
	);
	assert_eq!(failure.retry_class(), RetryClass::SameGoalEligible);
}

/// A Work Queue settles its Item Task without naming a Run. The end still rests
/// on whoever worked for the item, so one hidden worker Run keeps it back even
/// where the queue itself is not shown.
#[rstest]
#[tokio::test]
async fn an_end_without_a_run_needs_every_worker_run(#[future] database: DatabaseFixture) {
	let database = database.await;
	let env = FixtureEnv::new(&database, "reports-hidden-worker").await;
	let mut tx = env.begin().await;
	let (card, root) = env.seed_conducted_card(&mut tx, "Hidden worker").await;
	let item = seed_child_task(
		&env,
		&mut tx,
		card,
		root.task_id,
		"Item",
		TaskStatus::Failed,
	)
	.await;
	let worker = seed_child_task(
		&env,
		&mut tx,
		card,
		root.task_id,
		"Worker",
		TaskStatus::Completed,
	)
	.await;
	crate::database::lock_order::execute_row_update::<crate::domain::Task>(
		tx.as_mut(),
		crate::database::lock_order::LockResource::Tasks,
		worker,
		|update| {
			update
				.value(Alias::new("work_queue_item_task_id"), item)
				.and_where(Expr::col("id").eq(Expr::value(worker)));
		},
	)
	.await
	.unwrap()
	.unwrap();
	let run = seed_run(&env, &mut tx, card, worker, RunControl::Active, false).await;
	let attempt = AttemptId::for_task(item, 0);
	let transition = TerminalTransition::from_settlement(
		SettlementRecord::new(
			SettlementId::for_attempt(attempt),
			SettlementOutcome::TaskAttempt {
				task_id: item,
				attempt_id: attempt,
				disposition: unavailable(),
			},
			Vec::new(),
			Vec::new(),
			Vec::new(),
			None,
			Utc::now(),
		)
		.unwrap(),
	)
	.unwrap();
	settlement_repo::seed_in(tx.as_mut(), &env.tenant, item, &transition)
		.await
		.unwrap();
	tx.commit().await.unwrap();

	let of_item = |report: &ReportSnapshot| {
		let row = report
			.failed
			.iter()
			.find(|row| row.task_id == Some(item))
			.expect("the readable Task keeps its status");
		row.settlement.is_some()
	};
	let open = report_for(&env, &env.bob).await;
	assert!(of_item(&open));
	assert_eq!(open.rollup.historical_failed_attempts, 1);

	env.hide_run_from(1, "bob", run).await;
	let hidden = report_for(&env, &env.bob).await;
	assert!(!of_item(&hidden));
	assert_eq!(hidden.outcomes, SettledOutcomeCounts::default());
	assert_eq!(hidden.rollup.historical_failed_attempts, 0);
}

/// An unanswered external call keeps a failure with a person until somebody
/// answers it, as in the Goal view.
#[rstest]
#[tokio::test]
async fn the_retry_class_follows_the_acknowledgements(#[future] database: DatabaseFixture) {
	let database = database.await;
	let env = FixtureEnv::new(&database, "reports-retry-class").await;
	let mut tx = env.begin().await;
	let (card, root) = env.seed_conducted_card(&mut tx, "Unrecorded call").await;
	seed_child_task(
		&env,
		&mut tx,
		card,
		root.task_id,
		"Earlier work",
		TaskStatus::Completed,
	)
	.await;
	set_task_status(&mut tx, root.task_id, TaskStatus::Failed).await;
	let attempt = AttemptId::for_run(root.id, 0);
	let invocation_id = Uuid::new_v4();
	let id = SettlementId::for_attempt(attempt);
	let transition = TerminalTransition::from_settlement(
		SettlementRecord::new(
			id,
			SettlementOutcome::RunAttempt {
				task_id: root.task_id,
				run_id: root.id,
				attempt_id: attempt,
				disposition: unavailable(),
			},
			Vec::new(),
			Vec::new(),
			vec![UnrecordedCallRecord {
				invocation_id,
				tool: "send_mail".into(),
				moved_on: false,
			}],
			None,
			Utc::now(),
		)
		.unwrap(),
	)
	.unwrap();
	settlement_repo::seed_in(tx.as_mut(), &env.tenant, root.task_id, &transition)
		.await
		.unwrap();
	tx.commit().await.unwrap();

	// The wake that the Conductor's worker logs says the same as the report.
	let class = async || {
		let report = report_for(&env, &env.alice).await;
		let [card] = report.stopped.as_slice() else {
			panic!("one stopped Card: {:?}", report.stopped);
		};
		let mut access = Access::begin(&env.store, &env.alice).await.unwrap();
		let wake = plan::wake_for_conductor(&mut access, card.thread_id).await;
		let wake = access.finish(wake).await.unwrap().unwrap();
		let failures = wake.settlement.unwrap().failures;
		let told = failures
			.iter()
			.find(|failure| failure.task_id == root.task_id)
			.expect("the failed Task is told")
			.retry_class();
		assert_eq!(told, card.settlement.as_ref().unwrap().retry_class);
		told
	};
	assert_eq!(class().await, RetryClass::RequiresHuman);
	let mut tx = env.begin().await;
	settlement_repo::acknowledge_in(
		tx.as_mut(),
		&env.tenant,
		id,
		&ExternalEffectAcknowledgement {
			invocation_id,
			acknowledged_by: "alice".into(),
			acknowledged_at: Utc::now(),
			note: NonEmptyReason::parse("The mail was not sent").unwrap(),
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	assert_eq!(class().await, RetryClass::SameGoalEligible);
}

/// The stopped list holds the Cards of the Stuck column and no others.
#[rstest]
#[tokio::test]
async fn a_blocked_card_is_stopped_and_a_failed_task_elsewhere_is_not(
	#[future] database: DatabaseFixture,
) {
	let database = database.await;
	let env = FixtureEnv::new(&database, "reports-stopped").await;
	let mut tx = env.begin().await;
	let (blocked, blocked_root) = env.seed_conducted_card(&mut tx, "Blocked").await;
	set_task_status(&mut tx, blocked_root.task_id, TaskStatus::Blocked).await;
	let (going, going_root) = env.seed_conducted_card(&mut tx, "Going").await;
	let failed = seed_child_task(
		&env,
		&mut tx,
		going,
		going_root.task_id,
		"Worker",
		TaskStatus::Failed,
	)
	.await;
	// An approval this viewer cannot give does not make it their turn, on the
	// board or here.
	let (_, waiting_root) = env.seed_conducted_card(&mut tx, "Waiting").await;
	update_run_state(&mut tx, waiting_root.id, RunControl::Active, true).await;
	tx.commit().await.unwrap();

	let report = report_matching_board(&env, &env.alice).await;
	assert_eq!(report.kanban_columns.your_turn, 0);
	assert_eq!(report.rollup.waiting_on_person, 1);
	let [stopped] = report.stopped.as_slice() else {
		panic!("one stopped Card: {:?}", report.stopped);
	};
	assert_eq!(stopped.thread_id, blocked);
	assert_eq!(stopped.reason, StopReason::Blocked);
	assert_eq!(stopped.settlement, None);
	let [row] = report.failed.as_slice() else {
		panic!("one failed Task: {:?}", report.failed);
	};
	assert_eq!((row.thread_id, row.task_id), (going, Some(failed)));
}

/// The lineage stays with the Thread's first Root. Work under a later Root adds
/// to it, and its taint shows on the board and in the report.
#[rstest]
#[tokio::test]
async fn a_taint_under_a_second_root_shows_in_both_views(#[future] database: DatabaseFixture) {
	let database = database.await;
	let env = FixtureEnv::new(&database, "reports-second-root").await;
	let mut tx = env.begin().await;
	let (card, first) = env.seed_conducted_card(&mut tx, "Two Roots").await;
	// Only a Thread without a Conductor takes a second Root, and one with a
	// Conductor closes with its Root Task.
	crate::database::lock_order::execute_row_update::<crate::domain::Thread>(
		tx.as_mut(),
		crate::database::lock_order::LockResource::Threads,
		card,
		|update| {
			update
				.value(Alias::new("conducted"), false)
				.and_where(Expr::col("id").eq(Expr::value(card)));
		},
	)
	.await
	.unwrap()
	.unwrap();
	set_task_status(&mut tx, first.task_id, TaskStatus::Completed).await;
	// The board shows the newest Root, and one transaction gives all its rows the
	// same time.
	tx.commit().await.unwrap();
	let mut tx = env.begin().await;
	let second = seed_child_task(
		&env,
		&mut tx,
		card,
		None,
		"Second request",
		TaskStatus::Running,
	)
	.await;
	let (tainted, sibling) = (
		seed_child_task(&env, &mut tx, card, second, "Wrong", TaskStatus::Completed).await,
		seed_child_task(&env, &mut tx, card, second, "Right", TaskStatus::Completed).await,
	);
	let mut made = Vec::new();
	for task in [tainted, sibling] {
		let id = DeliverableId::new();
		lineage::record_produced_in(
			tx.as_mut(),
			&env.tenant,
			first.task_id,
			&ProducedDeliverable::new(
				id,
				AttemptId::new(),
				task.to_string(),
				DeliverableKind::DriveFile,
				Some(Sha256Digest::parse(&"b".repeat(64)).unwrap()),
				Some(64),
			)
			.unwrap(),
		)
		.await
		.unwrap();
		made.push(id);
	}
	lineage::apply_replace_in(
		tx.as_mut(),
		&env.tenant,
		first.task_id,
		&tainted.to_string(),
		&made[..1],
		Uuid::new_v4(),
		&NonEmptyReason::parse("Wrong edition").unwrap(),
		Utc::now(),
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();

	let mut access = Access::begin(&env.store, &env.alice).await.unwrap();
	let board = kanban::board(&mut access, env.node.clone(), &Cursors::default()).await;
	let board = access.finish(board).await.unwrap();
	let report = report_for(&env, &env.alice).await;
	assert!(
		board
			.doing
			.cards
			.iter()
			.any(|shown| shown.thread_id == card && shown.has_tainted_deliverables)
	);
	assert_eq!(report.deliverables.produced, 2);
	assert_eq!(report.deliverables.tainted, 1);
	// The Task that made it and the Card's Root; not the sibling.
	assert_eq!(report.rollup.tainted, 2);
}

/// A Run that sleeps until an outage, a timer or a retry is over does not work,
/// although its Task is running and nobody paused it.
#[rstest]
#[tokio::test]
async fn a_sleeping_run_waits_on_the_system(#[future] database: DatabaseFixture) {
	use aidash_domain::run_state::{
		OutageCadence, ReadyState, RecoveryState, ResumeState, RetryState, RunState, WaitingState,
		encode,
	};
	let database = database.await;
	let env = FixtureEnv::new(&database, "reports-sleeping").await;
	let wake_at = Utc::now() + chrono::Duration::minutes(5);
	let resume = ResumeState::Ready(ReadyState {});
	let outage = RunState::Waiting(Box::new(WaitingState::Outage {
		service: "model".into(),
		started_at: Utc::now(),
		wake_at,
		cadence: OutageCadence::Service,
		cause: None,
		asked: None,
		outage_id: None,
		resume: resume.clone(),
	}));
	let timer = RunState::Waiting(Box::new(WaitingState::Timer { wake_at, resume }));
	let retry = RecoveryState {
		retry: Some(RetryState {
			count: 1,
			at: wake_at,
			waits: 0,
		}),
		..Default::default()
	};
	let mut tx = env.begin().await;
	let (card, root) = env.seed_conducted_card(&mut tx, "Sleeping").await;
	for (title, state, recovery) in [
		("Outage", outage, RecoveryState::default()),
		("Timer", timer, RecoveryState::default()),
		("Retry", RunState::Ready(ReadyState {}), retry),
		(
			"Works",
			RunState::Ready(ReadyState {}),
			RecoveryState::default(),
		),
	] {
		let task = seed_child_task(
			&env,
			&mut tx,
			card,
			root.task_id,
			title,
			TaskStatus::Running,
		)
		.await;
		let run = seed_run(&env, &mut tx, card, task, RunControl::Active, false).await;
		crate::database::lock_order::execute_update_for_mode(
			tx.as_mut(),
			crate::database::lock_order::LockResource::TaskExecutions,
			vec![crate::database::lock_order::LockKey::Uuid(run)],
			crate::database::lock_order::LockMode::NoKeyUpdate,
			true,
			|update| {
				update
					.value(Alias::new("phase"), state.phase().as_str())
					.value(Alias::new("pending"), encode(&state, &recovery).unwrap())
					.and_where(Expr::col("id").eq(Expr::value(run)));
			},
		)
		.await
		.unwrap();
	}
	tx.commit().await.unwrap();

	let report = report_for(&env, &env.alice).await;
	assert_eq!(report.rollup.waiting_on_system, 3);
	assert_eq!(report.rollup.waiting_on_person, 0);
}

/// A Card that ended before the board's window is history, not a column. It stays
/// history after the retention pass archived it, until it is deleted.
#[rstest]
#[tokio::test]
async fn a_card_that_ended_long_ago_is_counted_as_history(#[future] database: DatabaseFixture) {
	let database = database.await;
	let env = FixtureEnv::new(&database, "reports-history").await;
	let mut tx = env.begin().await;
	for (title, days) in [("Old", 40), ("Recent", 2)] {
		let (card, root) = env.seed_conducted_card(&mut tx, title).await;
		set_task_status(&mut tx, root.task_id, TaskStatus::Completed).await;
		crate::database::lock_order::execute_row_update::<crate::domain::Thread>(
			tx.as_mut(),
			crate::database::lock_order::LockResource::Threads,
			card,
			|update| {
				update
					.value(
						Alias::new("closed_at"),
						Utc::now() - chrono::Duration::days(days),
					)
					.and_where(Expr::col("id").eq(Expr::value(card)));
			},
		)
		.await
		.unwrap()
		.unwrap();
	}
	tx.commit().await.unwrap();

	for archived in [false, true] {
		if archived {
			crate::database::run_owner(crate::database::run_root(async |outside| {
				crate::apps::workspaces::services::thread_retention::sweep(outside, &env.store)
					.await
			}))
			.await
			.unwrap();
		}
		let report = report_matching_board(&env, &env.alice).await;
		assert_eq!(report.kanban_columns.ended, 1);
		assert_eq!(report.rollup.total, 1);
		assert_eq!(
			report.history,
			EndedCardHistory {
				completed: 1,
				..Default::default()
			},
			"archived: {archived}"
		);
	}
}

/// Settlements are read for the whole Node at once and only their latest rows
/// are loaded, so neither Cards nor earlier attempts add statements.
#[rstest]
#[tokio::test]
async fn settlement_statements_do_not_grow_with_cards_or_attempts(
	#[future] database: DatabaseFixture,
) {
	let database = database.await;
	let env = FixtureEnv::new(&database, "reports-cost").await;
	let mut counts = Vec::new();
	for (cards, attempts) in [(1, 1), (4, 6)] {
		let mut tx = env.begin().await;
		for card in 0..cards {
			let (thread, root) = env
				.seed_conducted_card(&mut tx, &format!("Card {card}"))
				.await;
			let task = seed_child_task(
				&env,
				&mut tx,
				thread,
				root.task_id,
				"Worker",
				TaskStatus::Failed,
			)
			.await;
			let run = seed_run(&env, &mut tx, thread, task, RunControl::Active, false).await;
			for attempt in 0..attempts {
				settlement_repo::seed_run_attempt_in(
					tx.as_mut(),
					&env.tenant,
					task,
					run,
					attempt,
					unavailable(),
				)
				.await
				.unwrap();
			}
		}
		tx.commit().await.unwrap();
		let (report, statements) = statements::recorded(report_for(&env, &env.alice)).await;
		assert!(report.rollup.historical_failed_attempts >= u64::from(attempts));
		counts.push(
			statements
				.iter()
				.filter(|sql| sql.contains("execution_task_settlements"))
				.count(),
		);
	}
	assert!(counts[0] > 0, "the recorder must observe the read");
	assert_eq!(counts[0], counts[1]);
}

/// A Node keeps every Card it ever ended. Dating them must not take a statement
/// for each.
#[rstest]
#[tokio::test]
async fn old_cards_are_dated_in_one_statement(#[future] database: DatabaseFixture) {
	let database = database.await;
	let env = FixtureEnv::new(&database, "reports-dating").await;
	let mut old = 0;
	for cards in [1, 4] {
		let mut tx = env.begin().await;
		for card in 0..cards {
			let (thread, root) = env
				.seed_conducted_card(&mut tx, &format!("Old {cards}-{card}"))
				.await;
			set_task_status(&mut tx, root.task_id, TaskStatus::Completed).await;
			crate::database::lock_order::execute_row_update::<crate::domain::Thread>(
				tx.as_mut(),
				crate::database::lock_order::LockResource::Threads,
				thread,
				|update| {
					update
						.value(Alias::new("conducted"), false)
						.and_where(Expr::col("id").eq(Expr::value(thread)));
				},
			)
			.await
			.unwrap()
			.unwrap();
		}
		tx.commit().await.unwrap();
		old += cards;
		let (report, statements) = statements::recorded(report_for(&env, &env.alice)).await;
		assert_eq!(report.history.completed, old);
		let dating = statements
			.iter()
			.filter(|sql| sql.contains("task.abandoned"))
			.count();
		assert_eq!(dating, 1, "{old} old Cards");
		let columns = task_columns(&env, &env.alice).await;
		assert_eq!(columns.len() as u64, old);
		assert!(columns.values().all(|column| *column == BoardColumn::Ended));
	}
}
