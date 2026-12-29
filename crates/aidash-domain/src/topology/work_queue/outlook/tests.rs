use super::*;
use crate::topology::work_queue::{
	AcpProfileKey, BreakerHold, CONDUCTOR_BREAKER_RESUMES, SharedOutageHold, SignInHold,
};
use rstest::rstest;
use serde_json::{from_value, json};
use std::collections::BTreeSet;

const NOW: DateTime<Utc> = DateTime::UNIX_EPOCH;

/// `reader` works in the queue `pages`, `collector` takes its results and hands
/// them on to `writer`.
fn doc() -> Topology {
	let threads = [
		("feeder", "reader"),
		("reader", "collector"),
		("collector", "writer"),
		("feeder", "helper"),
	]
	.map(|(from, to)| {
		json!({
			"id": format!("{from}-{to}"), "participants": [from, to], "writers": [from, to],
			"ask": [], "pass": [[from, to]], "why": "Hand on"
		})
	});
	from_value(json!({
		"participants": [], "threads": threads, "entry_points": ["feeder"],
		"exit_points": ["writer"], "why_entry_exit": "One batch",
		"load_balancing": [{
			"queue": "pages", "members": ["reader"], "completion_criteria": "Read", "why": "Read"
		}]
	}))
	.unwrap()
}

/// A queue that runs up to two items at once, with these items pending.
fn queue(items: &[&str]) -> WorkQueueState {
	let mut q = WorkQueueState::new("pages", Some(2));
	let specs = items
		.iter()
		.map(|id| from_value(json!({"item_id": id, "instruction": "Read"})).unwrap())
		.collect();
	q.enqueue_wave("reader", None, specs).unwrap();
	q
}

/// `item_id` holds a slot, its execution is in `phase` and its seat in `seat`.
fn run(q: &mut WorkQueueState, item_id: &str, phase: &str, seat: &str) -> (String, ItemExecution) {
	q.items.get_mut(item_id).unwrap().status = QueueItemStatus::Running;
	let exec = from_value(json!({
		"item_id": item_id, "revision": 1, "phase": phase, "participants": {
			"reader": {"name": "reader", "kind": "agent", "task": Uuid::nil(), "status": seat}
		}
	}));
	(item_id.to_owned(), exec.unwrap())
}

fn outlook(q: &WorkQueueState, executions: &BTreeMap<String, ItemExecution>) -> QueueOutlook {
	QueueOutlook::new(None, &doc(), q, executions, NOW)
}

fn expected(starts: bool, under_way: &[&str], held: &[&str]) -> QueueOutlook {
	let nodes = |ids: &[&str]| {
		ids.iter()
			.map(|id| WaitNode::queue_item("pages", *id))
			.collect()
	};
	QueueOutlook {
		starts,
		under_way: nodes(under_way),
		held: nodes(held),
		behind: ["collector", "writer"].map(WaitNode::team).to_vec(),
		..Default::default()
	}
}

#[test]
fn a_free_slot_starts_an_item_and_a_full_window_waits_for_the_items_under_way() {
	let mut q = queue(&["a", "b", "c"]);
	assert_eq!(outlook(&q, &BTreeMap::new()), expected(true, &[], &[]));
	let mut executions = BTreeMap::from([run(&mut q, "a", "running", "working")]);
	assert_eq!(outlook(&q, &executions), expected(true, &["a"], &[]));
	executions.extend([run(&mut q, "b", "running", "working")]);
	assert_eq!(outlook(&q, &executions), expected(false, &["a", "b"], &[]));
	// A closed queue starts nothing more, and a settled item is no part of it.
	q.stopped = true;
	q.record_success("a", None, None);
	executions.remove("a");
	assert_eq!(outlook(&q, &executions), expected(false, &["b"], &[]));
}

#[rstest]
#[case::a_person_signs_in(|q: &mut WorkQueueState| q.sign_in_hold = Some(SignInHold {
	profile: AcpProfileKey { requester: "r".into(), harness: "h".into() },
	request_id: "request".into(),
}))]
#[case::an_outage_ends(|q: &mut WorkQueueState| q.outage_hold = Some(SharedOutageHold {
	dependency_scope: "provider".into(),
	reason: "outage".into(),
	reset_at: None,
	metered_fallback_forbidden: true,
	generation: 1,
}))]
#[case::a_person_clears_the_interventions(|q: &mut WorkQueueState| q.intervention_hold.held = true)]
#[case::a_timer_runs_out(|q: &mut WorkQueueState| {
	q.scaler.dispatch_hold_until = Some(NOW + chrono::Duration::seconds(1));
})]
fn a_queue_that_someone_else_lets_on_starts_by_itself(#[case] hold: fn(&mut WorkQueueState)) {
	let mut q = queue(&["a"]);
	hold(&mut q);
	assert_eq!(outlook(&q, &BTreeMap::new()), expected(true, &[], &[]));
}

#[test]
fn a_breaker_hold_is_the_conductors_until_it_has_used_its_resumes() {
	let mut q = queue(&["a", "b", "c"]);
	q.circuit_breaker.hold = Some(BreakerHold {
		reason: "five failures".into(),
		failed_items: BTreeSet::from(["a".into(), "b".into()]),
	});
	assert_eq!(outlook(&q, &BTreeMap::new()), expected(false, &[], &["a"]));
	q.circuit_breaker.conductor_resumes = CONDUCTOR_BREAKER_RESUMES;
	assert_eq!(outlook(&q, &BTreeMap::new()), expected(true, &[], &[]));
}

#[rstest]
#[case::the_judge_saw_too_little("waiting_for_recovery", "returned", true)]
#[case::the_host_restarts_a_lost_external_agent("waiting_for_recovery", "retry_pending", false)]
#[case::a_judge_pass_comes_next("ready_to_judge", "returned", false)]
#[case::a_fold_comes_next("awaiting_fold", "completed", false)]
fn only_an_observation_gap_holds_an_item_that_was_returned(
	#[case] phase: &str,
	#[case] seat: &str,
	#[case] held: bool,
) {
	let ids = ["a", "b"];
	let mut q = queue(&ids);
	let executions = BTreeMap::from(ids.map(|id| run(&mut q, id, phase, seat)));
	let expected = if held {
		expected(false, &[], &ids)
	} else {
		expected(false, &ids, &[])
	};
	assert_eq!(outlook(&q, &executions), expected);
}

#[test]
fn one_item_stands_for_all_with_a_tainted_input() {
	let mut q = queue(&["a", "b", "c"]);
	q.taint_held = BTreeSet::from(["a".into(), "b".into()]);
	assert_eq!(outlook(&q, &BTreeMap::new()), expected(true, &[], &["a"]));
}
