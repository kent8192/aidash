use super::*;
use rstest::{fixture, rstest};
#[fixture]
fn snapshot() -> Snapshot {
	Snapshot {
		operation_id: Uuid::from_u128(1),
		digest: "immutable-intent".into(),
		runner_instance: Some("original-runner".into()),
		kind: "shell".into(),
		state: OperationState::Running,
		result: json!({}),
		epoch: 8,
		generation: 3,
		area_epoch: 8,
		area_generation: 3,
		area_state: "running".into(),
		pod: false,
	}
}
#[rstest]
#[case::prepared("prepared", true)]
#[case::submitted("submitted", true)]
#[case::running("running", true)]
#[case::cancelling("cancelling", true)]
#[case::completed("completed", false)]
#[case::failed("failed", false)]
#[case::cancelled("cancelled", false)]
#[case::withdrawn("withdrawn", false)]
#[case::uncertain("uncertain", false)]
fn withdrawal_touches_only_reconcilable_committed_operations(
	mut snapshot: Snapshot,
	#[case] state: &str,
	#[case] active: bool,
) {
	snapshot.state = state.parse().unwrap();
	assert_eq!(snapshot.active(), active);
}
#[rstest]
#[case::prepared("prepared", WriterStop::Confirmed, "withdrawn", false, "active")]
#[case::stopped("running", WriterStop::Confirmed, "withdrawn", true, "active")]
#[case::pending("submitted", WriterStop::Unconfirmed, "cancelling", true, "uncertain")]
fn dispatched_writers_keep_possible_effects_even_after_a_confirmed_stop(
	mut snapshot: Snapshot,
	#[case] state: &str,
	#[case] stop: WriterStop,
	#[case] status: &str,
	#[case] effects: bool,
	#[case] area: &str,
) {
	snapshot.state = state.parse().unwrap();
	let change = snapshot.change(stop).unwrap();
	assert_eq!(change.state.as_str(), status);
	assert_eq!(change.area_state, Some(area));
	let mut expected = json!({"termination_confirmed":stop != WriterStop::Unconfirmed,"effects_may_have_occurred":effects,"error":"AUTHORITY_WITHDRAWN"});
	if effects {
		expected["runner_acknowledged"] = json!(false);
	}
	assert_eq!(change.result, expected);
}
#[rstest]
#[case::epoch("epoch")]
#[case::generation("generation")]
#[case::state("state")]
fn an_old_operation_cannot_change_a_newer_area(mut snapshot: Snapshot, #[case] change: &str) {
	match change {
		"epoch" => snapshot.area_epoch += 1,
		"generation" => snapshot.area_generation += 1,
		"state" => snapshot.area_state = "active".into(),
		_ => unreachable!(),
	}
	assert_eq!(
		snapshot.change(WriterStop::Confirmed).unwrap().area_state,
		None
	);
	assert_eq!(
		snapshot.change(WriterStop::NeverRan).unwrap().area_state,
		None
	);
}

#[rstest]
#[case::absent(json!({"status":"absent"}), WriterStop::Unconfirmed)]
#[case::still_stopping(json!({"termination_confirmed":false,"executed":false}), WriterStop::Unconfirmed)]
#[case::stopped_without_saying(json!({"termination_confirmed":true}), WriterStop::Confirmed)]
#[case::stopped_after_running(json!({"termination_confirmed":true,"executed":true}), WriterStop::Confirmed)]
#[case::lost_track(json!({"status":"uncertain","termination_confirmed":true,"executed":false}), WriterStop::Confirmed)]
#[case::never_ran(json!({"status":"cancelled","termination_confirmed":true,"executed":false}), WriterStop::NeverRan)]
fn only_an_explicit_reply_proves_a_stop_or_that_nothing_ran(
	#[case] reply: Value,
	#[case] stop: WriterStop,
) {
	assert_eq!(WriterStop::from_reply(&reply), stop);
}

#[rstest]
#[case::confirmed("uncertain", json!({"termination_confirmed":true,"runner_acknowledged":true}), Some("runner"), true)]
#[case::ack_only("completed", json!({"runner_acknowledged":true}), Some("runner"), false)]
#[case::stop_only("completed", json!({"termination_confirmed":true}), Some("runner"), false)]
#[case::undispatched("withdrawn", json!({"effects_may_have_occurred":false}), None, true)]
#[case::uncertain_no_shortcut("uncertain", json!({"effects_may_have_occurred":false}), None, false)]
#[case::malformed("failed", json!({"termination_confirmed":"true","runner_acknowledged":true}), Some("runner"), false)]
fn deletion_requires_exact_physical_completion(
	#[case] state: &str,
	#[case] result: Value,
	#[case] instance: Option<&str>,
	#[case] expected: bool,
) {
	assert_eq!(
		safe_to_erase(state.parse().unwrap(), &result, instance),
		expected
	);
}
