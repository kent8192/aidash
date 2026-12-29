use super::*;
use crate::topology::work_queue::{
	AcpProfileKey, BreakerHold, CONDUCTOR_BREAKER_RESUMES, SharedOutageHold, SignInHold,
	execution::PendingItemNotice,
};
use rstest::rstest;
use serde_json::{from_value, json};
use std::collections::BTreeSet;

const NOW: DateTime<Utc> = DateTime::UNIX_EPOCH;

/// `reader` works in the queue `pages`. `collector` takes its results, and may
/// return one or hand it on to `writer`.
fn doc() -> Topology {
	let mut threads = [
		("feeder", "reader"),
		("reader", "collector"),
		("collector", "writer"),
	]
	.map(|(from, to)| {
		json!({
			"id": format!("{from}-{to}"), "participants": [from, to], "writers": [from, to],
			"ask": [], "pass": [[from, to]], "why": "Hand on"
		})
	});
	let returned = ["collector", "reader"];
	threads[1]["pass"] = json!([["reader", "collector"], returned]);
	threads[1]["back"] = json!([{"pair": returned, "rounds": 2}]);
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

/// What to expect of `q` where one more item would start if one of its own does.
fn expected(q: &WorkQueueState, starts: bool, under_way: &[&str], held: &[&str]) -> QueueOutlook {
	let nodes = |ids: &[&str]| {
		ids.iter()
			.map(|id| WaitNode::queue_item("pages", *id))
			.collect()
	};
	let mut waiting = Vec::from_iter(q.items.keys().map(String::as_str));
	waiting.retain(|id| {
		let item = &q.items[*id];
		!item.status.is_terminal() && !item.holds_slot() && !under_way.contains(id)
	});
	QueueOutlook {
		awaited: false,
		starts,
		takes_more: starts,
		under_way: nodes(under_way),
		waiting: nodes(&waiting),
		held: nodes(held),
		members: vec![WaitNode::team("reader")],
		passes: vec![
			["collector", "writer"].map(WaitNode::team),
			["feeder", "reader"].map(WaitNode::team),
			["reader", "collector"].map(WaitNode::team),
		],
	}
}

#[test]
fn a_queue_starts_an_item_unless_its_window_is_full_at_the_persons_limit() {
	let mut q = queue(&["a", "b", "c"]);
	assert_eq!(outlook(&q, &BTreeMap::new()), expected(&q, true, &[], &[]));
	let mut executions = BTreeMap::from([run(&mut q, "a", "running", "working")]);
	assert_eq!(outlook(&q, &executions), expected(&q, true, &["a"], &[]));
	executions.extend([run(&mut q, "b", "running", "working")]);
	assert_eq!(
		outlook(&q, &executions),
		expected(&q, false, &["a", "b"], &[])
	);
	// Below that limit the host widens the window by itself.
	q.scaler.set_max_concurrency(None);
	assert_eq!(
		outlook(&q, &executions),
		expected(&q, true, &["a", "b"], &[])
	);
	// A closed queue starts nothing more, and a settled item is no part of it.
	q.stopped = true;
	q.record_success("a", None, None);
	executions.remove("a");
	assert_eq!(outlook(&q, &executions), expected(&q, false, &["b"], &[]));
}

fn needs_a_sign_in(q: &mut WorkQueueState) {
	q.sign_in_hold = Some(SignInHold {
		profile: AcpProfileKey {
			requester: "r".into(),
			harness: "h".into(),
		},
		request_id: "request".into(),
	});
}

#[test]
fn an_item_starts_only_once_each_hold_in_front_of_it_is_gone() {
	let mut q = queue(&["a", "b", "c"]);
	needs_a_sign_in(&mut q);
	// After the sign-in the inputs are still tainted.
	q.taint_held = q.items.keys().cloned().collect();
	assert_eq!(
		outlook(&q, &BTreeMap::new()),
		takes_more(expected(&q, false, &[], &["a"]))
	);
	// After the sign-in both slots are still taken.
	q.taint_held.clear();
	let ids = ["a", "b"];
	let executions = BTreeMap::from(ids.map(|id| run(&mut q, id, "running", "working")));
	assert_eq!(outlook(&q, &executions), expected(&q, false, &ids, &[]));
}

#[rstest]
#[case::a_person_signs_in(needs_a_sign_in)]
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
	assert_eq!(outlook(&q, &BTreeMap::new()), expected(&q, true, &[], &[]));
}

#[test]
fn a_breaker_hold_is_the_conductors_until_it_has_used_its_resumes() {
	let mut q = queue(&["a", "b", "c"]);
	q.circuit_breaker.hold = Some(BreakerHold {
		reason: "five failures".into(),
		failed_items: BTreeSet::from(["a".into(), "b".into()]),
	});
	assert_eq!(
		outlook(&q, &BTreeMap::new()),
		expected(&q, false, &[], &["a"])
	);
	q.circuit_breaker.conductor_resumes = CONDUCTOR_BREAKER_RESUMES;
	assert_eq!(outlook(&q, &BTreeMap::new()), expected(&q, true, &[], &[]));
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
		expected(&q, false, &[], &ids)
	} else {
		expected(&q, false, &ids, &[])
	};
	assert_eq!(outlook(&q, &executions), expected);
}

#[test]
fn one_item_stands_for_all_with_a_tainted_input() {
	let mut q = queue(&["a", "b", "c"]);
	q.taint_held = BTreeSet::from(["a".into(), "b".into()]);
	assert_eq!(
		outlook(&q, &BTreeMap::new()),
		expected(&q, true, &[], &["a"])
	);
}

fn takes_more(rest: QueueOutlook) -> QueueOutlook {
	QueueOutlook {
		takes_more: true,
		..rest
	}
}

fn breaker_hold(failed_item: &str) -> Option<BreakerHold> {
	Some(BreakerHold {
		reason: "five failures".into(),
		failed_items: BTreeSet::from([failed_item.into()]),
	})
}

#[test]
fn an_item_starts_again_once_its_correction_is_here() {
	let mut q = queue(&["a"]);
	let (id, mut exec) = run(&mut q, "a", "waiting_for_correction", "returned");
	let item = q.items.get_mut(&id).unwrap();
	(item.status, item.awaiting_correction) = (QueueItemStatus::Pending, true);
	let now = |q: &WorkQueueState, exec: &ItemExecution| {
		outlook(q, &BTreeMap::from([(id.clone(), exec.clone())]))
	};
	// The correction reaches the queue like any other result.
	assert_eq!(now(&q, &exec), takes_more(expected(&q, false, &[], &[])));
	exec.pending_notices = vec![PendingItemNotice {
		recipient: Some("reader".into()),
		messages: vec![],
		pieces: vec![],
	}];
	assert_eq!(now(&q, &exec), expected(&q, true, &[], &[]));
	q.circuit_breaker.hold = breaker_hold("b");
	assert_eq!(now(&q, &exec), expected(&q, false, &[], &["b"]));
	exec.pending_notices.clear();
	assert_eq!(now(&q, &exec), expected(&q, false, &[], &["b"]));
}

#[rstest]
#[case::a_sign_in(QueueItemStatus::WaitingSignIn)]
#[case::an_api_key(QueueItemStatus::WaitingApiKey)]
#[case::the_end_of_an_outage(QueueItemStatus::WaitingOutage)]
fn an_item_that_waits_for_something_else_needs_a_slot_after_it(#[case] status: QueueItemStatus) {
	let mut q = queue(&["a"]);
	let waits = |q: &mut WorkQueueState, keeps_slot| {
		let item = q.items.get_mut("a").unwrap();
		(item.status, item.keeps_slot) = (status, keeps_slot);
	};
	waits(&mut q, false);
	assert_eq!(
		outlook(&q, &BTreeMap::new()),
		takes_more(expected(&q, false, &["a"], &[]))
	);
	q.circuit_breaker.hold = breaker_hold("b");
	assert_eq!(
		outlook(&q, &BTreeMap::new()),
		expected(&q, false, &[], &["b"])
	);
	// Another of its seats still works, so it has its slot.
	waits(&mut q, true);
	assert_eq!(
		outlook(&q, &BTreeMap::new()),
		expected(&q, false, &["a"], &["b"])
	);
}

#[test]
fn a_queue_takes_more_items_than_it_has_to_start() {
	let empty = WorkQueueState::new("pages", Some(2));
	let now = outlook(&empty, &BTreeMap::new());
	assert_eq!(now, takes_more(expected(&empty, false, &[], &[])));
	// Neither an item under way nor one with a tainted input takes the free slot.
	let mut q = queue(&["a", "b"]);
	q.taint_held = BTreeSet::from(["b".into()]);
	let executions = BTreeMap::from([run(&mut q, "a", "running", "working")]);
	let now = outlook(&q, &executions);
	assert_eq!(now, takes_more(expected(&q, false, &["a"], &["b"])));
}
