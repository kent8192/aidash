use super::*;
use serde_json::json;

fn task(id: &str) -> PlannedTask {
	PlannedTask {
		id: id.into(),
		parent: None,
		deliverable: format!("{id} report"),
		completion_criteria: "The report includes references.".into(),
		required_byproducts: vec![],
		approvals: vec![],
		topology: None,
		dependencies: vec![],
		fold_verification: None,
	}
}

fn wait(producer: &str, result: &str) -> TaskDependency {
	TaskDependency {
		producer: producer.into(),
		result: result.into(),
		confirmed_by: Confirmation::Conductor,
		version: None,
		consumed_deliverables: vec![],
	}
}

#[test]
fn an_indirect_wait_cycle_reports_the_path() {
	let mut extract = task("extract");
	let mut write = task("write");
	let mut verify = task("verify");
	extract.dependencies.push(wait("verify", "source approval"));
	write.dependencies.push(wait("extract", "source ledger"));
	verify.dependencies.push(wait("write", "draft"));
	let plan = TaskPlan {
		tasks: vec![extract, write, verify, task("independent")],
	};
	let violations = validate(&plan);
	assert_eq!(violations.len(), 1);
	assert_eq!(violations[0].code, "task_dependency_cycle");
	assert!(
		violations[0]
			.message
			.contains("extract → verify → write → extract")
	);
}

#[test]
fn dependencies_need_a_result_and_a_confirmer_in_the_producing_team() {
	let mut producer = task("produce");
	producer.topology = one_worker();
	let mut consumer = task("verify");
	consumer.dependencies = vec![TaskDependency {
		producer: "produce".into(),
		result: " ".into(),
		confirmed_by: Confirmation::ExitPoint("reviewer".into()),
		version: None,
		consumed_deliverables: vec![],
	}];
	let mut plan = TaskPlan {
		tasks: vec![producer, consumer],
	};

	let violations = validate(&plan);
	assert_eq!(
		violations.iter().map(|v| v.code).collect::<Vec<_>>(),
		vec!["required_result_missing", "unknown_confirmation_exit_point"]
	);

	let dependency = &mut plan.tasks[1].dependencies[0];
	dependency.result = "archive".into();
	dependency.confirmed_by = Confirmation::ExitPoint("author".into());
	assert!(validate(&plan).is_empty());

	let dependency = &mut plan.tasks[1].dependencies[0];
	dependency.confirmed_by = Confirmation::ExitPoint("outgoing-reviewer".into());
	dependency.version = Some(Uuid::from_u128(1));
	assert!(validate(&plan).is_empty());
}

fn one_worker() -> Option<Topology> {
	Some(
		serde_json::from_value(json!({
			"participants": [{"id": "author", "agent": "writer@1", "why": "Author"}],
			"threads": [],
			"entry_points": ["author"],
			"exit_points": ["author"],
			"why_entry_exit": "The author returns the result."
		}))
		.unwrap(),
	)
}

fn ready_task(id: &str) -> PlannedTask {
	let mut ready = task(id);
	ready.topology = one_worker();
	ready
}

#[test]
fn next_step_can_start_independent_work_and_rejects_unconfirmed_results_atomically() {
	let mut dependent = ready_task("dependent");
	dependent.dependencies.push(wait("log", "log archive"));
	let log = ready_task("log");
	let metrics = ready_task("metrics");
	let base = ActivePlan::default();
	let invalid = base.transition(Change {
		revision: 0,
		operations: vec![
			Operation::Append { task: log.clone() },
			Operation::Append {
				task: dependent.clone(),
			},
		],
	});
	assert_eq!(invalid.err().unwrap()[0].code, "task_result_unconfirmed");
	assert!(base.entries.is_empty());
	let mut committed = base
		.transition(Change {
			revision: 0,
			operations: vec![
				Operation::Append { task: log },
				Operation::Append { task: metrics },
			],
		})
		.ok()
		.unwrap();
	assert_eq!(
		committed.admit,
		BTreeSet::from(["log".into(), "metrics".into()])
	);
	committed.plan.entries.get_mut("log").unwrap().execution = Execution::Running;
	dependent.dependencies[0].version = Some(Uuid::from_u128(1));
	let next = committed
		.plan
		.transition(Change {
			revision: 1,
			operations: vec![Operation::Append { task: dependent }],
		})
		.ok()
		.unwrap();
	assert_eq!(next.plan.entries["log"].execution, Execution::Running);
	assert_eq!(next.plan.revision, 2);
}

#[test]
fn moving_a_descendant_out_of_a_stopped_subtree_preserves_its_work() {
	let parent = ready_task("parent");
	let mut child = ready_task("child");
	child.parent = Some(parent.id.clone());
	let mut base = ActivePlan::default()
		.transition(Change {
			revision: 0,
			operations: vec![
				Operation::Append { task: parent },
				Operation::Append {
					task: child.clone(),
				},
			],
		})
		.ok()
		.unwrap()
		.plan;
	for entry in base.entries.values_mut() {
		entry.execution = Execution::Running;
	}
	child.parent = None;
	let next = base
		.transition(Change {
			revision: 1,
			operations: vec![
				Operation::Stop {
					id: "parent".into(),
					reason: "obsolete".into(),
				},
				Operation::Edit { task: child },
			],
		})
		.ok()
		.unwrap();
	assert_eq!(next.stop, BTreeSet::from(["parent".into()]));
	assert_eq!(next.plan.entries["child"].execution, Execution::Running);
	assert_eq!(next.plan.entries["parent"].execution, Execution::Stopping);
}

#[test]
fn running_work_can_change_its_team_without_changing_its_input_contract() {
	let task = ready_task("audit");
	let mut base = ActivePlan::default()
		.transition(Change {
			revision: 0,
			operations: vec![Operation::Append { task: task.clone() }],
		})
		.ok()
		.unwrap()
		.plan;
	base.entries.get_mut("audit").unwrap().execution = Execution::Running;
	let mut revised = task;
	revised.topology.as_mut().unwrap().why_entry_exit =
		"Keep the current reviewer while reviewing.".into();
	let decision = |task| Change {
		revision: 1,
		operations: vec![Operation::Edit { task }],
	};
	let transition = base.transition(decision(revised.clone())).ok().unwrap();
	assert_eq!(transition.reconfigure, BTreeSet::from(["audit".into()]));
	assert!(transition.admit.is_empty());
	assert_eq!(
		transition.plan.entries["audit"].execution,
		Execution::Running
	);
	revised.deliverable = "Publish the audit".into();
	assert_eq!(
		base.transition(decision(revised)).err().unwrap()[0].code,
		"task_already_started"
	);
}

#[test]
fn replace_only_records_explicit_invalidate_deliverables_and_surfaces_finished_tainted_tasks() {
	use crate::settlement::{
		AttemptId, DeliverableId, DeliverableKind, LineageGraph, NonEmptyReason,
		ProducedDeliverable, Sha256Digest, TaintDispute,
	};
	use chrono::Utc;

	let d_good = DeliverableId::new();
	let d_bad = DeliverableId::new();
	let digest = Sha256Digest::parse(&"a".repeat(64)).unwrap();
	let now = Utc::now();
	let mut graph = LineageGraph::new();
	graph
		.record_produced(
			ProducedDeliverable::new(
				d_good,
				AttemptId::new(),
				"producer",
				DeliverableKind::DriveFile,
				Some(digest.clone()),
				Some(10),
			)
			.unwrap(),
		)
		.unwrap();
	graph
		.record_produced(
			ProducedDeliverable::new(
				d_bad,
				AttemptId::new(),
				"producer",
				DeliverableKind::DriveFile,
				Some(digest),
				Some(10),
			)
			.unwrap(),
		)
		.unwrap();

	let producer = ready_task("producer");
	let mut consumer_bad = ready_task("consumer_bad");
	consumer_bad.dependencies.push(TaskDependency {
		producer: "producer".into(),
		result: "bad".into(),
		confirmed_by: Confirmation::Conductor,
		version: Some(Uuid::from_u128(1)),
		consumed_deliverables: vec![d_bad],
	});
	let mut consumer_good = ready_task("consumer_good");
	consumer_good.dependencies.push(TaskDependency {
		producer: "producer".into(),
		result: "good".into(),
		confirmed_by: Confirmation::Conductor,
		version: Some(Uuid::from_u128(2)),
		consumed_deliverables: vec![d_good],
	});

	let mut plan = ActivePlan::default()
		.transition(Change {
			revision: 0,
			operations: vec![Operation::Append { task: producer }],
		})
		.ok()
		.unwrap()
		.plan;
	plan.entries.get_mut("producer").unwrap().execution = Execution::Finished;
	plan = plan
		.transition(Change {
			revision: 1,
			operations: vec![
				Operation::Append { task: consumer_bad },
				Operation::Append {
					task: consumer_good,
				},
			],
		})
		.ok()
		.unwrap()
		.plan;
	plan.entries.get_mut("consumer_bad").unwrap().execution = Execution::Finished;
	plan.entries.get_mut("consumer_good").unwrap().execution = Execution::Finished;

	// Ordinary Replace (empty invalidate_deliverables) produces zero taints.
	let ordinary = plan
		.transition(Change {
			revision: 2,
			operations: vec![Operation::Replace {
				id: "producer".into(),
				reason: "Plan improvement".into(),
				successor: None,
				invalidate_deliverables: vec![],
			}],
		})
		.ok()
		.unwrap();
	assert!(ordinary.invalidate_deliverables.is_empty());
	assert!(ordinary.plan.tainted_deliverables(&graph).is_empty());
	assert!(ordinary.plan.taint_affected_tasks(&graph).is_empty());

	// Explicit invalidate_deliverables raises confirmed taint only for d_bad.
	let invalidating = plan
		.transition(Change {
			revision: 2,
			operations: vec![Operation::Replace {
				id: "producer".into(),
				reason: "Source retracted".into(),
				successor: None,
				invalidate_deliverables: vec![d_bad],
			}],
		})
		.ok()
		.unwrap();
	assert_eq!(invalidating.invalidate_deliverables.len(), 1);
	let inv = &invalidating.invalidate_deliverables[0];
	graph
		.apply_replace(
			&inv.replaced_task_id,
			&inv.deliverable_ids,
			Uuid::from_u128(99),
			NonEmptyReason::parse(&inv.reason).unwrap(),
			now,
		)
		.unwrap();
	assert_eq!(
		invalidating.plan.tainted_deliverables(&graph),
		BTreeSet::from([d_bad])
	);
	assert_eq!(
		invalidating.plan.taint_affected_tasks(&graph),
		BTreeSet::from(["consumer_bad".to_owned()])
	);

	// Unconfirmed dispute shows in open_disputes without tainting consumer_good.
	let dispute_id = Uuid::from_u128(100);
	graph
		.record_dispute(TaintDispute {
			dispute_id,
			deliverable_id: d_good,
			reported_by_task: "consumer_good".into(),
			reported_by_attempt: AttemptId::new(),
			reason: NonEmptyReason::parse("stale").unwrap(),
			reported_at: now,
		})
		.unwrap();
	assert_eq!(invalidating.plan.open_disputes(&graph).len(), 1);
	assert_eq!(
		invalidating.plan.taint_affected_tasks(&graph),
		BTreeSet::from(["consumer_bad".to_owned()])
	);
	graph
		.confirm_dispute(
			Uuid::from_u128(101),
			dispute_id,
			"conductor",
			NonEmptyReason::parse("confirmed").unwrap(),
			now,
		)
		.unwrap();
	assert!(invalidating.plan.open_disputes(&graph).is_empty());
	assert_eq!(
		invalidating.plan.taint_affected_tasks(&graph),
		BTreeSet::from(["consumer_bad".to_owned(), "consumer_good".to_owned()])
	);
}
