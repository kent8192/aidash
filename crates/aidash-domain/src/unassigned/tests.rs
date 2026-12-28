use super::*;
use crate::agent_result::CompletionNotice;

fn id(n: u128) -> Uuid {
	Uuid::from_u128(n)
}

fn child(n: u128, status: TaskStatus) -> PendingChild {
	PendingChild {
		id: id(n),
		title: format!("Task {n}"),
		status,
		dependencies: Vec::new(),
		abandonable: true,
		started: false,
	}
}

fn started(mut child: PendingChild) -> PendingChild {
	child.started = true;
	child
}

fn after(mut child: PendingChild, dependency: u128) -> PendingChild {
	child.dependencies.push(id(dependency));
	child
}

fn ids(tasks: &[UnassignedTask]) -> Vec<Uuid> {
	tasks.iter().map(|task| task.id).collect()
}

#[test]
fn a_chain_of_siblings_is_covered_whatever_the_order() {
	// 4 waits on 3 waits on 2 waits on 1; ids sort the other way round.
	let found = classify(&[
		after(child(1, TaskStatus::Claimed), 2),
		after(child(2, TaskStatus::Claimed), 3),
		after(child(3, TaskStatus::Claimed), 4),
		child(4, TaskStatus::Open),
	]);
	assert_eq!(ids(&found), [id(1), id(2), id(3), id(4)]);
	assert_eq!(
		found
			.iter()
			.map(|task| task.handed_over)
			.collect::<Vec<_>>(),
		[true, true, true, false]
	);
}

#[test]
fn a_cycle_of_waiting_tasks_stays_out() {
	let found = classify(&[
		after(child(1, TaskStatus::Claimed), 2),
		after(child(2, TaskStatus::Claimed), 1),
	]);
	assert!(found.is_empty());
}

fn unassigned(n: u128, abandonable: bool, handed_over: bool) -> UnassignedTask {
	UnassignedTask {
		id: id(n),
		title: format!("Task {n}"),
		abandonable,
		handed_over,
	}
}

fn summary(open: u64, failed: bool, unassigned: Vec<UnassignedTask>) -> ChildTaskSummary {
	ChildTaskSummary {
		has_pending: open > 0,
		has_failed: failed,
		open_tasks: open,
		unassigned,
		terminal_fingerprint: [0; 16],
		declared_outcomes: Vec::new(),
	}
}

fn none() -> BTreeSet<Uuid> {
	BTreeSet::new()
}

#[test]
fn a_refused_completion_cannot_retry_the_same_abandonment_or_name_an_unseen_child() {
	let visible = summary(1, false, vec![unassigned(1, true, false)]);
	let told = BTreeSet::from([id(1)]);
	assert!(matches!(
		decide_children(&visible, &told),
		ChildrenDecision::FinishAbandoning(_)
	));
	assert_eq!(
		after_refusal(&visible, &told),
		ChildrenDecision::AskAboutUnresolved
	);
	assert_eq!(
		after_refusal(&ChildTaskSummary::default(), &told),
		ChildrenDecision::AskAboutUnresolved
	);
	assert_eq!(
		after_refusal(&visible, &none()),
		ChildrenDecision::Tell(visible.unassigned)
	);
	assert_eq!(
		after_refusal(&summary(1, false, vec![]), &told),
		ChildrenDecision::Wait
	);
}

#[test]
fn a_handed_over_child_makes_the_parent_abandon_and_wait() {
	let summary = summary(
		2,
		false,
		vec![unassigned(1, true, false), unassigned(2, true, true)],
	);
	let told = BTreeSet::from([id(1), id(2)]);
	assert_eq!(
		decide_children(&summary, &told),
		ChildrenDecision::AbandonAndWait(vec![unassigned(1, true, false)])
	);
}

#[test]
fn the_report_names_32_tasks_then_counts_the_rest() {
	let many: Vec<_> = (1..=40).map(|n| unassigned(n, true, false)).collect();
	let Some(CompletionNotice::Abandoned { titles, more }) = abandoned_report(&many) else {
		panic!("40 abandoned tasks are reported");
	};
	assert_eq!(titles.len(), 32);
	assert_eq!(titles.last().unwrap(), "Task 32");
	assert_eq!(more, 8);
}
