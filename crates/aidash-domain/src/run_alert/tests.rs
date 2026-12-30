use super::*;
use crate::run_activity::ActivityUsage;
use serde_json::{Map, json};

const NOW: DateTime<Utc> = DateTime::UNIX_EPOCH;

fn at(minutes: i64) -> DateTime<Utc> {
	NOW + Duration::minutes(minutes)
}

fn call(tool: &str, arguments: Value, outcome: Value, failed: bool) -> CallNews {
	CallNews::Answered(CallOutcome::new(tool, &arguments, &outcome, failed))
}

fn found(tracker: &RunAlertTracker) -> Vec<(RunAlertKind, u32, DateTime<Utc>, DateTime<Utc>)> {
	tracker
		.streaks()
		.map(|trouble| {
			(
				trouble.kind,
				trouble.streak_count.unwrap(),
				trouble.started_at,
				trouble.detected_at,
			)
		})
		.collect()
}

#[test]
fn an_alert_has_one_id_for_its_run_and_kind() {
	let run = |id| RunId::from(Uuid::from_u128(id));
	let id = RunAlertKind::RunStalled.id(run(1));
	assert_eq!(id, RunAlertKind::RunStalled.id(run(1)));
	assert_ne!(id, RunAlertKind::RunStalled.id(run(2)));
	assert_ne!(id, RunAlertKind::RepeatedCall.id(run(1)));
}

#[test]
fn the_third_same_call_in_a_row_is_an_alert_until_another_one_comes() {
	let mut tracker = RunAlertTracker::default();
	let same = || call("file_read", json!({"path": "a"}), json!("text"), false);
	tracker.hear(same(), at(0));
	tracker.hear(same(), at(1));
	assert_eq!(found(&tracker), []);
	tracker.hear(same(), at(2));
	tracker.hear(same(), at(3));
	assert_eq!(
		found(&tracker),
		[(RunAlertKind::RepeatedCall, 4, at(0), at(2))]
	);
	// It is kept with the Run between two steps.
	let kept = serde_json::to_value(&tracker).unwrap();
	let kept: RunAlertTracker = serde_json::from_value(kept).unwrap();
	assert_eq!(kept, tracker);
	for other in [
		call("file_read", json!({"path": "a"}), json!("changed"), false),
		call("file_read", json!({"path": "b"}), json!("text"), false),
		call("shell", json!({"path": "a"}), json!("text"), false),
	] {
		let mut tracker = kept.clone();
		tracker.hear(other, at(4));
		assert_eq!(found(&tracker), []);
	}
}

#[test]
fn three_failures_in_a_row_are_an_alert_until_a_call_succeeds() {
	let mut tracker = RunAlertTracker::default();
	for minute in 0..3 {
		assert_eq!(found(&tracker), []);
		tracker.hear(call("shell", json!(minute), json!(1), true), at(minute));
	}
	let [trouble] = &tracker.streaks().collect::<Vec<_>>()[..] else {
		panic!("one alert");
	};
	assert_eq!(trouble.kind, RunAlertKind::ConsecutiveToolFailures);
	assert_eq!((trouble.started_at, trouble.detected_at), (at(0), at(2)));
	assert_eq!(trouble.subject.as_deref(), Some("shell"));
	tracker.hear(call("shell", json!(3), json!(0), false), at(3));
	assert_eq!(found(&tracker), []);
}

#[test]
fn an_acknowledged_alert_is_news_again_when_it_begins_anew() {
	let mut tracker = RunAlertTracker::default();
	let stalled_since = |started_at| RunTrouble {
		kind: RunAlertKind::RunStalled,
		started_at,
		detected_at: started_at,
		subject: None,
		streak_count: None,
	};
	assert!(!tracker.is_acknowledged(&stalled_since(at(0))));
	tracker.acknowledge(RunAlertKind::RunStalled, at(1));
	assert!(tracker.is_acknowledged(&stalled_since(at(0))));
	assert!(tracker.is_acknowledged(&stalled_since(at(1))));
	assert!(!tracker.is_acknowledged(&stalled_since(at(2))));
	assert!(!tracker.is_acknowledged(&RunTrouble {
		kind: RunAlertKind::RepeatedCall,
		..stalled_since(at(0))
	}));
}

#[test]
fn a_harness_waits_for_its_model_while_no_tool_of_its_own_runs() {
	let turn = |kind, minute| NewActivity {
		kind,
		label: "claude_code".into(),
		status: None,
		started_at: at(minute),
		finished_at: None,
		usage: ActivityUsage::default(),
		payload: Map::from_iter([("operation_id".into(), json!(Uuid::from_u128(7)))]),
	};
	let opened = |id: &str| CallNews::Opened { id: id.into() };
	let closed = |id: &str| CallNews::Closed {
		id: id.into(),
		outcome: None,
	};
	let mut tracker = RunAlertTracker::default();
	tracker.follow(&turn(RunActivityKind::AcpTurnStarted, 0), None);
	assert_eq!(tracker.open_turn(), Some(Uuid::from_u128(7)));
	assert_eq!(tracker.idle_since(), Some(at(0)));
	// The harness itself had to start first.
	assert_eq!(tracker.hear(opened("a"), at(1)), None);
	assert_eq!(tracker.hear(opened("b"), at(2)), None);
	assert_eq!(tracker.idle_since(), None);
	tracker.hear(closed("a"), at(3));
	assert_eq!(tracker.idle_since(), None);
	tracker.hear(closed("b"), at(4));
	assert_eq!(tracker.idle_since(), Some(at(4)));
	assert_eq!(tracker.hear(opened("d"), at(6)), Some(Duration::minutes(2)));
	assert_eq!(tracker.hear(closed("d"), at(7)), None);
	tracker.follow(&turn(RunActivityKind::AcpTurnFinished, 8), None);
	assert_eq!((tracker.open_turn(), tracker.idle_since()), (None, None));
	// News that comes after the turn opens nothing again.
	assert_eq!(tracker.hear(closed("c"), at(9)), None);
	assert_eq!(tracker.idle_since(), None);
}

#[test]
fn a_wait_is_overdue_after_five_minutes() {
	let kind = RunAlertKind::WaitingOverdue;
	let overdue = |now| RunTrouble::overdue(kind, Some("worker_slot"), at(0), now);
	assert_eq!(overdue(at(5) - Duration::milliseconds(1)), None);
	let trouble = overdue(at(5)).unwrap();
	assert_eq!((trouble.started_at, trouble.detected_at), (at(0), at(5)));
	assert_eq!(
		trouble.summary(),
		"The Run has waited 5 minutes for a free Worker slot."
	);
}
