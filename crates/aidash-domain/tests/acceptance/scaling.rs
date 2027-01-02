//! ADR 0287: demand that anyone can read while no Worker runs.
use crate::fixtures::*;
use aidash_domain::scaling::{
	ActionableUnits, QUEUE_AGE_LIMIT, RunDemand, SlotFacts, WorkerDemand,
};
use aidash_domain::task::{Leave, RunKind, TaskRun, WaitReason};
use rstest::rstest;
use serde_json::json;

const NO_WORKERS: SlotFacts = SlotFacts {
	effective_ready: 0,
	most: 40,
};

/// From zero Workers, each trigger alone brings one.
#[test]
fn wake_from_zero_all_5_triggers_test() {
	let task = task();
	let ready = TaskRun::ready(id(1), &task, RunKind::Participant, agent("reader"), at(0));
	let (lost, _) = working(&task, 2, at(0));
	let (mut waiting, authority) = working(&task, 3, at(0));
	let question = Leave::Wait(WaitReason::HumanQuestion);
	waiting.leave(&authority, question, at(1)).unwrap();
	let counted = |run: &TaskRun, resolved, minute| {
		let mut units = ActionableUnits::NONE;
		if let Some(demand) = RunDemand::of(run, resolved, at(minute)) {
			units.add(demand);
		}
		units
	};
	let triggers = [
		counted(&ready, false, 0),
		ActionableUnits {
			due_duties: 1,
			..ActionableUnits::NONE
		},
		counted(&waiting, true, 1),
		counted(&lost, false, 2),
		ActionableUnits {
			undelivered_outcomes: 1,
			..ActionableUnits::NONE
		},
	];
	for units in triggers {
		assert_eq!(
			WorkerDemand::calculate(units, NO_WORKERS).demand_slots,
			1,
			"{units:?}"
		);
	}
	// A wait nobody has answered brings none, and leaves the Run as it is.
	let idle = counted(&waiting, false, 1);
	assert_eq!(idle, ActionableUnits::NONE);
	assert_eq!(WorkerDemand::calculate(idle, NO_WORKERS).demand_slots, 0);
}

#[test]
fn a_run_is_counted_under_one_heading_and_an_active_one_keeps_its_slot() {
	let task = task();
	let (run, _) = working(&task, 1, at(0));
	assert_eq!(RunDemand::of(&run, true, at(1)), Some(RunDemand::Active));
	assert_eq!(
		RunDemand::of(&run, true, at(2)),
		Some(RunDemand::ExpiredLease)
	);
	let mut ended = run;
	ended.stop();
	assert_eq!(RunDemand::of(&ended, true, at(3)), None);

	let units = ActionableUnits {
		active_runs: 2,
		ready_runs: 3,
		..ActionableUnits::NONE
	};
	let demand = WorkerDemand::calculate(units, NO_WORKERS);
	assert_eq!(demand.demand_slots, 5);
}

#[rstest]
#[case::bounded_by_what_the_database_bears(100, 0, 0, 40)]
#[case::served(3, 5, 0, 3)]
#[case::looks_free_and_serves_nobody(3, 5, 60, 8)]
fn capacity_and_queue_age_shape_the_demand(
	#[case] ready_runs: u64,
	#[case] effective_ready: u64,
	#[case] waited_seconds: i64,
	#[case] expected: u64,
) {
	let units = ActionableUnits {
		ready_runs,
		oldest_wait: chrono::Duration::seconds(waited_seconds),
		..ActionableUnits::NONE
	};
	let slots = SlotFacts {
		effective_ready,
		most: 40,
	};
	assert_eq!(QUEUE_AGE_LIMIT, chrono::Duration::seconds(60));
	assert_eq!(WorkerDemand::calculate(units, slots).demand_slots, expected);
}

/// Regression (#2099): idle Slots went to every Workspace where something was at work.
#[test]
fn a_slot_is_only_wanted_for_what_it_can_take() {
	let nothing_to_take = ActionableUnits {
		active_runs: 20,
		due_duties: 2,
		undelivered_outcomes: 1,
		..ActionableUnits::NONE
	};
	assert_eq!(nothing_to_take.acquirable_runs(), 0);
	let to_take = ActionableUnits {
		ready_runs: 1,
		released_waits: 2,
		expired_leases: 5,
		leftovers: 1,
		..nothing_to_take
	};
	assert_eq!(to_take.acquirable_runs(), 7);
	let all = ActionableUnits {
		ready_runs: u64::MAX,
		..to_take
	};
	assert_eq!(all.acquirable_runs(), u64::MAX);
}

/// The Helm chart and KEDA read these names.
#[test]
fn the_demand_document_has_eight_plain_numbers() {
	let demand = WorkerDemand::calculate(
		ActionableUnits {
			ready_runs: 1,
			active_runs: 2,
			due_duties: 3,
			released_waits: 4,
			expired_leases: 5,
			leftovers: 2,
			undelivered_outcomes: 6,
			oldest_wait: chrono::Duration::zero(),
		},
		SlotFacts {
			effective_ready: 7,
			most: 100,
		},
	);
	assert_eq!(
		serde_json::to_value(demand).unwrap(),
		json!({
			"demand_slots": 21,
			"ready_runs": 1,
			"active_runs": 2,
			"due_duties": 3,
			"released_waits": 4,
			"expired_leases": 5,
			"undelivered_outcomes": 6,
			"effective_ready_slots": 7
		})
	);
}
