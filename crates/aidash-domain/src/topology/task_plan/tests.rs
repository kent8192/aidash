use super::*;
use serde_json::json;

fn task(id: &str) -> PlannedTask {
	PlannedTask {
		id: id.into(),
		parent: None,
		deliverable: format!("{id} report"),
		completion_criteria: "The report includes references.".into(),
		topology: None,
		dependencies: vec![],
	}
}

fn wait(producer: &str, result: &str) -> TaskDependency {
	TaskDependency {
		producer: producer.into(),
		result: result.into(),
		confirmed_by: Confirmation::Conductor,
	}
}

#[test]
fn verification_can_use_its_parents_archive_before_the_parent_finishes() {
	let delivery = task("delivery");
	let mut verification = task("verify");
	verification.parent = Some("delivery".into());
	verification.dependencies.push(wait("delivery", "archive"));

	let plan = TaskPlan {
		tasks: vec![delivery, verification],
	};
	assert!(validate(&plan).is_empty());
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
fn reparenting_under_a_descendant_is_refused() {
	let mut parent = task("parent");
	parent.parent = Some("child".into());
	let mut child = task("child");
	child.parent = Some("parent".into());
	let plan = TaskPlan {
		tasks: vec![parent, child],
	};

	let violations = validate(&plan);
	assert_eq!(violations.len(), 1);
	assert_eq!(violations[0].code, "task_parent_cycle");
}

#[test]
fn dependencies_need_a_result_and_a_confirmer_in_the_producing_team() {
	let mut producer = task("produce");
	producer.topology = Some(
		serde_json::from_value(json!({
			"participants": [{"id": "author", "agent": "writer@1", "role": "Write", "why": "Author"}],
			"shape": {"one": "author", "why": "Solo"},
			"threads": [],
			"entry_points": ["author"],
			"exit_points": ["author"],
			"why_entry_exit": "The author returns the result."
		}))
		.unwrap(),
	);
	let mut consumer = task("verify");
	consumer.dependencies = vec![TaskDependency {
		producer: "produce".into(),
		result: " ".into(),
		confirmed_by: Confirmation::ExitPoint("reviewer".into()),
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
}
