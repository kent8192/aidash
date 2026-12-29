//! ADR 0282: one allowance for everyone on a Task, and one settlement for each call.
use crate::fixtures::*;
use aidash_domain::budgets::{
	Allowance, BudgetMonth, BudgetRefusal, NewReservation, Purpose, Reservation, ReservationState,
	Reserved, Room,
};
use aidash_domain::refusal::WorkRefusal;
use aidash_domain::task::RunAuthority;
use chrono::{TimeZone, Utc};

fn allowance(limit: i64, headroom: i64, taken: &[&Reservation]) -> Allowance {
	let (spent, reserved) = taken
		.iter()
		.map(|r| r.counts())
		.fold((0, 0), |(s, r), (spent, reserved)| {
			(s + spent, r + reserved)
		});
	Allowance {
		limit_nanocredits: Some(limit),
		spent_nanocredits: spent,
		reserved_nanocredits: reserved,
		judge_headroom_nanocredits: headroom,
	}
}

fn call(n: u128, authority: RunAuthority, purpose: Purpose, estimate: i64) -> NewReservation {
	NewReservation {
		attempt_id: id(n),
		authority,
		purpose,
		request_digest: format!("sha256:{n}"),
		estimate_nanocredits: estimate,
	}
}

fn fresh(
	new: NewReservation,
	workspace: &Allowance,
	task: &Allowance,
) -> Result<Reservation, WorkRefusal> {
	match Reservation::take(None, new, workspace, Some(task), at(0)) {
		Ok(Reserved::Fresh(reservation)) => Ok(reservation),
		Ok(Reserved::Recovered(_)) => panic!("nothing was reserved before"),
		Err(error) => Err(error.work_refusal().unwrap().clone()),
	}
}

/// Participants stop short of what the judge needs, and a receipt that arrives after its Run has
/// ended settles the original attempt, once.
#[test]
fn budget_judge_headroom_and_late_receipt_single_settlement() {
	let task = task();
	let (mut run, participant) = working(&task, 1, at(0));
	let (_, peer) = working(&task, 2, at(0));
	let (_, judge) = working(&task, 3, at(0));
	let plenty = allowance(10_000, 0, &[]);

	let mut first = fresh(
		call(0x90, participant, Purpose::Work, 600),
		&plenty,
		&allowance(1_000, 300, &[]),
	)
	.unwrap();
	// A second participant gets no allowance of its own: 1000 - 600 - 300 leaves 100.
	let taken = allowance(1_000, 300, &[&first]);
	assert_eq!(
		fresh(call(0x91, peer, Purpose::Work, 101), &plenty, &taken),
		Err(BudgetRefusal::TaskExhausted.into())
	);
	assert!(fresh(call(0x91, peer, Purpose::Work, 100), &plenty, &taken).is_ok());
	assert!(fresh(call(0x92, judge, Purpose::Judgment, 400), &plenty, &taken).is_ok());
	// The Workspace's limit holds beside the Task's, with room for judging every open Task.
	let tight = allowance(900, 300, &[&first]);
	assert_eq!(
		fresh(call(0x91, peer, Purpose::Work, 1), &tight, &taken),
		Err(BudgetRefusal::WorkspaceExhausted.into())
	);
	assert_eq!(
		Room::left(&tight, &taken),
		Room {
			for_participants: false,
			for_judge: true
		}
	);

	// The Run ends with its call unanswered. The money stays taken until the receipt.
	run.stop();
	assert_eq!(first.counts(), (0, 600));
	assert!(first.settle(450, at(90)).unwrap());
	assert!(!first.settle(450, at(91)).unwrap());
	assert_eq!(first.counts(), (450, 0));
	assert_eq!(first.actual_nanocredits, Some(450));
	assert_eq!(first.month, BudgetMonth::of(at(0)));
}

#[test]
fn an_attempt_is_recovered_and_never_reserved_twice() {
	let task = task();
	let (_, authority) = working(&task, 1, at(0));
	let unlimited = Allowance::UNLIMITED;
	let mut first = fresh(
		call(0x90, authority, Purpose::Work, 600),
		&unlimited,
		&unlimited,
	)
	.unwrap();
	let again = |existing: &Reservation, new| {
		Reservation::take(Some(existing), new, &unlimited, Some(&unlimited), at(1))
	};
	assert_eq!(
		again(&first, call(0x90, authority, Purpose::Work, 600)).unwrap(),
		Reserved::Recovered(ReservationState::Dispatched)
	);
	let mut other = call(0x90, authority, Purpose::Work, 600);
	other.request_digest = "sha256:other".into();
	assert_eq!(
		again(&first, other).unwrap_err().work_refusal(),
		Some(&BudgetRefusal::OtherRequest.into())
	);
	let mut lost = first.clone();
	lost.mark_unknown();
	assert_eq!(
		again(&lost, call(0x90, authority, Purpose::Work, 600)).unwrap(),
		Reserved::Recovered(ReservationState::Unknown)
	);
	assert!(!lost.release_unsent(at(2)));
	assert_eq!(lost.counts(), (0, 600));
	assert!(lost.settle(10, at(4)).unwrap());
	assert_eq!(lost.counts(), (10, 0));
	let mut misplaced = call(0x90, authority, Purpose::Work, 600);
	misplaced.authority.workspace_id = id(0xfe);
	assert!(again(&first, misplaced).is_err());
	assert!(first.release_unsent(at(2)));
	assert_eq!(first.actual_nanocredits, Some(0));
	assert_eq!(first.counts(), (0, 0));
	assert!(!first.release_unsent(at(3)));
	// Money that was spent after all is recorded, whatever was believed before.
	assert!(first.settle(10, at(4)).unwrap());
	assert_eq!(first.counts(), (10, 0));
}

#[test]
fn learning_is_deferred_when_the_workspace_has_no_room() {
	let task = task();
	let (_, authority) = working(&task, 1, at(0));
	let refused = Reservation::take(
		None,
		call(0x90, authority, Purpose::Dreaming, 1),
		&allowance(100, 100, &[]),
		None,
		at(0),
	);
	assert_eq!(
		refused.unwrap_err().work_refusal(),
		Some(&BudgetRefusal::WorkspaceExhausted.into())
	);
}

#[test]
fn a_charge_counts_against_the_month_its_attempt_began_in() {
	let new_year = Utc.with_ymd_and_hms(2027, 1, 1, 0, 0, 0).unwrap();
	let december = BudgetMonth::of(new_year - chrono::Duration::seconds(1));
	assert_eq!(december.to_string(), "2026-12");
	assert_eq!(december.ends_at(), new_year);
	assert_eq!(BudgetMonth::of(new_year).starts_at(), new_year);
	assert_eq!("2026-12".to_owned().try_into(), Ok(december));
	assert!(BudgetMonth::try_from("2026-13".to_owned()).is_err());
}
