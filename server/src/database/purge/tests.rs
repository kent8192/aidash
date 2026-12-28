use super::*;

fn reference(child: &str, parent: &str) -> Reference {
	through(child, parent, "id")
}

fn through(child: &str, parent: &str, column: &str) -> Reference {
	Reference {
		child: child.into(),
		parent: parent.into(),
		columns: vec!["tenant".into(), column.into()],
		parent_columns: vec!["tenant".into(), "id".into()],
		updates_child: false,
		cascades: false,
	}
}

#[test]
fn children_are_deleted_before_their_parents() {
	let references = [
		reference("messages", "tasks"),
		reference("tasks", "threads"),
		reference("messages", "threads"),
	];

	let order = deletion_order(["threads", "messages", "tasks"], &references, &[]).unwrap();

	assert_eq!(order, ["messages", "tasks", "threads"]);
}

#[test]
fn an_unlinked_column_breaks_a_cycle() {
	let references = [
		through("runs", "human_requests", "pending_request"),
		through("human_requests", "runs", "run_id"),
	];

	let order = deletion_order(
		["runs", "human_requests"],
		&references,
		&[("runs", "pending_request")],
	)
	.unwrap();

	// Only human_requests.run_id still orders them: its rows go first.
	assert_eq!(order, ["human_requests", "runs"]);
}
