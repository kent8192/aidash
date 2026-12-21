//! PostgreSQL integration tests for viewer-scoped reporting projections,
//! QueueOutcomeCounts (#1902), retried-then-succeeded settlement accounting,
//! Conductor/Reports parity, visibility & ADR 0133 silent-Node isolation, and
//! Kanban CardState::column precedence parity (ADR 0238 Section 5.6, #1868).

use super::*;
use crate::apps::{
	execution::{
		models::subnode_journal::{Append, Stream},
		repositories::settlement as settlement_repo,
		test_database::{DatabaseFixture, database},
	},
	identity::services::{access::Access, execution::conductor::plan},
	workspaces::repositories::{kanban, lineage, topology::test_fixtures::FixtureEnv},
};
use aidash_domain::{
	NewTask, RunControl, TaskStatus,
	settlement::{
		AttemptId, BoundaryFailure, DeliverableId, DeliverableKind, ForbiddenReason,
		NonEmptyReason, ProducedDeliverable, ProviderFailureCode, QueueOutcomeCounts, RetryClass,
		RunDisposition, Sha256Digest,
	},
	threads::kanban::Cursors,
	topology::{
		ALL_PARTICIPANTS, QueueItemSpec,
		journal::{Change, Command, Outcome},
		task_plan::{ActivePlan, Execution, PlanEntry, PlannedTask},
	},
};
use chrono::Utc;
use reinhardt::query::IntoValue;
use rstest::rstest;
use serde_json::json;
use std::collections::BTreeMap;
use uuid::Uuid;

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
	let mut update = Query::update();
	update
		.table(Alias::new("tasks"))
		.value(Alias::new("status"), status.as_str())
		.and_where(Expr::col("id").eq(Expr::value(task_id)));
	if matches!(status, TaskStatus::Claimed | TaskStatus::Running) {
		update.value(Alias::new("owner"), "alice");
	}
	native::query(&update.to_string(PostgresQueryBuilder))
		.execute(&mut **tx)
		.await
		.unwrap();
}

async fn seed_child_task(
	env: &FixtureEnv,
	tx: &mut crate::database::native::Transaction,
	thread_id: Uuid,
	parent_id: Uuid,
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
				parent_id: Some(parent_id),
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
	native::query(
		&Query::update()
			.table(Alias::new("task_executions"))
			.value(Alias::new("phase"), phase)
			.value(Alias::new("control"), control_str)
			.value(Alias::new("pending"), pending)
			.and_where(Expr::col("id").eq(Expr::value(run_id)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut **tx)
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
			])
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut **tx)
	.await
	.unwrap();
	run_id
}

#[rstest]
#[tokio::test]
async fn queue_progress_and_report_separate_failed_fold_conflict_and_cancelled(
	#[future] database: DatabaseFixture,
) {
	let database = database.await;
	let env = FixtureEnv::new(&database, "reports-q1902").await;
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
				bindings: BTreeMap::new(),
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
			&env,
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
				budget_refused: false,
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
		&env,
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
			budget_refused: false,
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
	append_event(
		&stream,
		&mut tx,
		&mut seq,
		card_thread,
		now,
		"q1902:close",
		Change::QueuesClosed {
			reason: "Conductor stopped Task".into(),
		},
	)
	.await;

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
				duty_observation: None,
				topology: None,
				dependencies: vec![],
			},
			execution: Execution::Stopped,
			stop_reason: Some("Conductor stopped Task".into()),
			replaced_by: None,
			retired: None,
			started_at: Some(now),
			last_change_at: Some(now),
		},
	);
	native::query(
		&Query::update()
			.table(Alias::new("threads"))
			.value(
				Alias::new("task_plan"),
				json!({
					"plan": active_plan,
					"cards": {"ocr_task": subnode_thread.id},
					"results": [],
					"proposals": []
				}),
			)
			.and_where(Expr::col("id").eq(Expr::value(card_thread)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await
	.unwrap();
	tx.commit().await.unwrap();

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

	let report = node_report(&mut access, env.node.clone()).await.unwrap();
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
	access.finish(Ok::<(), crate::Error>(())).await.unwrap();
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
	settlement_repo::record_run_attempt_in(
		tx.as_mut(),
		&env.tenant,
		retried_task,
		retried_run,
		0,
		RunDisposition::Failed {
			failure: BoundaryFailure::Provider(ProviderFailureCode::ServiceUnavailable),
		},
		vec![],
		vec![],
		None,
	)
	.await
	.unwrap();
	settlement_repo::record_run_attempt_in(
		tx.as_mut(),
		&env.tenant,
		retried_task,
		retried_run,
		1,
		RunDisposition::Completed { verdict_ref: None },
		vec![],
		vec![],
		None,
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
	settlement_repo::record_run_attempt_in(
		tx.as_mut(),
		&env.tenant,
		failed_task,
		failed_run,
		0,
		RunDisposition::Failed {
			failure: BoundaryFailure::Authority(ForbiddenReason::ReadRecheckFailed),
		},
		vec![],
		vec![],
		None,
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

	assert_eq!(plan_snapshot.settlement_rollup, report.rollup);
	assert_eq!(report.rollup.total, 3); // root (running) + retried (completed) + failed (failed)
	assert_eq!(report.rollup.running, 1);
	assert_eq!(report.rollup.completed, 1);
	assert_eq!(report.rollup.failed, 1);
	assert_eq!(report.rollup.historical_failed_attempts, 2);
	assert_eq!(report.rollup.tainted, 2); // failed_task + root_task
	assert_eq!(report.stopped.len(), 1);
	assert_eq!(report.stopped[0].task_id, failed_task);
	assert_eq!(report.stopped[0].thread_id, card_thread);
	// ADR 0120/0238: authority reason collapses to public code only.
	assert_eq!(
		report.stopped[0].failure_public_code.as_deref(),
		Some("authority.denied")
	);
	assert_eq!(report.stopped[0].retry_class, RetryClass::RequiresHuman);
	assert!(report.stopped[0].tainted);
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
	native::query(
		&Query::update()
			.table(Alias::new("threads"))
			.value(Alias::new("node_readable"), false)
			.and_where(Expr::col("id").eq(Expr::value(secret_card)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await
	.unwrap();
	set_task_status(&mut tx, secret_root_run.task_id, TaskStatus::Failed).await;
	settlement_repo::record_run_attempt_in(
		tx.as_mut(),
		&env.tenant,
		secret_root_run.task_id,
		secret_root_run.id,
		0,
		RunDisposition::Failed {
			failure: BoundaryFailure::Authority(ForbiddenReason::PolicyDenied),
		},
		vec![],
		vec![],
		None,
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
	assert_eq!(alice_report.stopped[0].task_id, secret_root_run.task_id);

	let mut bob_access = Access::begin(&env.store, &env.bob).await.unwrap();
	let bob_report = node_report(&mut bob_access, env.node.clone())
		.await
		.unwrap();
	bob_access.finish(Ok::<(), crate::Error>(())).await.unwrap();
	assert_eq!(bob_report.scope.policy_revision, 2);
	assert_eq!(bob_report.rollup.total, 1);
	assert_eq!(bob_report.rollup.failed, 0);
	assert!(bob_report.stopped.is_empty());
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

#[rstest]
#[tokio::test]
async fn kanban_column_precedence_matches_report_snapshot(#[future] database: DatabaseFixture) {
	let database = database.await;
	let env = FixtureEnv::new(&database, "reports-kanban").await;
	let mut tx = env.begin().await;

	// 1. Planning: conducted, open, no team
	let (_planning, _planning_run) = env.seed_conducted_card(&mut tx, "Planning").await;

	// 2. YourTurn beats Stuck: failed root with waiting approval run
	let (_your_turn, your_turn_run) = env.seed_conducted_card(&mut tx, "YourTurn").await;
	set_task_status(&mut tx, your_turn_run.task_id, TaskStatus::Failed).await;
	update_run_state(&mut tx, your_turn_run.id, RunControl::Paused, true).await;

	// 3. Doing: direct thread (not conducted), running
	let (doing, doing_run) = env.seed_conducted_card(&mut tx, "Doing").await;
	native::query(
		&Query::update()
			.table(Alias::new("threads"))
			.value(Alias::new("conducted"), false)
			.and_where(Expr::col("id").eq(Expr::value(doing)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await
	.unwrap();
	set_task_status(&mut tx, doing_run.task_id, TaskStatus::Running).await;

	// 4. Stuck: conducted, paused root run
	let (_stuck, stuck_run) = env.seed_conducted_card(&mut tx, "Stuck").await;
	update_run_state(&mut tx, stuck_run.id, RunControl::Paused, false).await;

	// 5. Ended beats YourTurn and Stuck: closed thread
	let (ended, ended_run) = env.seed_conducted_card(&mut tx, "Ended").await;
	set_task_status(&mut tx, ended_run.task_id, TaskStatus::Failed).await;
	native::query(
		&Query::update()
			.table(Alias::new("threads"))
			.value(Alias::new("closed_at"), Utc::now())
			.and_where(Expr::col("id").eq(Expr::value(ended)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await
	.unwrap();
	tx.commit().await.unwrap();

	let mut k_access = Access::begin(&env.store, &env.alice).await.unwrap();
	let board = kanban::board(&mut k_access, env.node.clone(), &Cursors::default())
		.await
		.unwrap();
	k_access.finish(Ok::<(), crate::Error>(())).await.unwrap();

	let mut r_access = Access::begin(&env.store, &env.alice).await.unwrap();
	let report = node_report(&mut r_access, env.node.clone()).await.unwrap();
	r_access.finish(Ok::<(), crate::Error>(())).await.unwrap();

	assert_eq!(
		report.kanban_columns.planning,
		board.planning.cards.len() as u64
	);
	assert_eq!(
		report.kanban_columns.your_turn,
		board.your_turn.cards.len() as u64
	);
	assert_eq!(report.kanban_columns.doing, board.doing.cards.len() as u64);
	assert_eq!(report.kanban_columns.stuck, board.stuck.cards.len() as u64);
	assert_eq!(report.kanban_columns.ended, board.ended.cards.len() as u64);
	assert_eq!(report.kanban_columns.planning, 1);
	assert_eq!(report.kanban_columns.your_turn, 1);
	assert_eq!(report.kanban_columns.doing, 1);
	assert_eq!(report.kanban_columns.stuck, 1);
	assert_eq!(report.kanban_columns.ended, 1);
}
