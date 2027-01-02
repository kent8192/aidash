//! ADR 0285: every call is written down before it leaves and settled once, whoever holds its Run by
//! then. No amount stops one.
use crate::fixtures::*;
use aidash_domain::budgets::{
	AttemptRefusal, BudgetMonth, Charge, NewReservation, Payment, Purpose, Reservation,
	ReservationState, Reserved,
};
use aidash_domain::task::RunAuthority;
use chrono::{TimeZone, Utc};
use rstest::rstest;

fn call(n: u128, authority: RunAuthority, payment: Payment) -> NewReservation {
	NewReservation {
		attempt_id: id(n),
		tenant_id: shared_tenant().id,
		authority,
		purpose: Purpose::Participant,
		request_digest: format!("sha256:{n}"),
		payment,
	}
}

fn fresh(payment: Payment) -> Reservation {
	let (_, authority) = working(&task(), 1, at(0));
	match Reservation::take(None, call(0x90, authority, payment), at(0)) {
		Ok(Reserved::Fresh(attempt)) => attempt,
		other => panic!("nothing was written down before: {other:?}"),
	}
}

const FREE: Charge = Charge::Known { nanocredits: 0 };
const COST: Charge = Charge::Known { nanocredits: 450 };

/// What becomes of a call after it was written down.
#[derive(Debug, Clone, Copy)]
enum End {
	UnderWay,
	NeverLeft,
	AnswerLost,
	Answered(Option<i64>),
}

/// A cost that somebody told is always the cost. Without one, how the call is paid for decides
/// what is known. The turn of an External Agent is never counted beside its own requests.
#[rstest]
#[case::under_way(Payment::Metered, End::UnderWay, Charge::Pending)]
#[case::never_left(Payment::Metered, End::NeverLeft, FREE)]
#[case::priced(Payment::Metered, End::Answered(Some(450)), COST)]
#[case::free(Payment::Metered, End::Answered(Some(0)), FREE)]
#[case::without_a_price(Payment::Metered, End::Answered(None), Charge::Unknown)]
#[case::lost(Payment::Metered, End::AnswerLost, Charge::Unknown)]
#[case::plan_under_way(Payment::Included, End::UnderWay, Charge::Pending)]
#[case::plan_never_left(Payment::Included, End::NeverLeft, FREE)]
#[case::plan(Payment::Included, End::Answered(None), Charge::Included)]
#[case::plan_lost(Payment::Included, End::AnswerLost, Charge::Included)]
#[case::turn_under_way(Payment::PerRequest, End::UnderWay, Charge::Pending)]
#[case::turn(Payment::PerRequest, End::Answered(None), FREE)]
#[case::turn_lost(Payment::PerRequest, End::AnswerLost, FREE)]
fn what_is_known_of_a_cost_follows_from_the_receipt_and_who_pays(
	#[case] payment: Payment,
	#[case] end: End,
	#[case] expected: Charge,
) {
	let mut attempt = fresh(payment);
	match end {
		End::UnderWay => {}
		End::NeverLeft => assert!(attempt.release_unsent(at(1))),
		End::AnswerLost => attempt.mark_unknown(),
		End::Answered(cost) => assert!(attempt.settle(cost, at(1)).unwrap()),
	}
	assert_eq!(attempt.charge(), expected);
	assert_eq!(
		attempt.settled_at.is_some(),
		matches!(end, End::NeverLeft | End::Answered(_))
	);
	let stored = serde_json::from_value(serde_json::to_value(&attempt).unwrap()).unwrap();
	assert_eq!(attempt, stored, "nothing of it is lost on the way to a row");
}

/// A receipt that arrives after its Run has ended settles the original attempt, once.
#[test]
fn a_late_receipt_settles_the_original_attempt_once() {
	let (mut run, authority) = working(&task(), 1, at(0));
	let mut attempt = fresh(Payment::Metered);
	run.stop();
	attempt.mark_unknown();
	assert_eq!(attempt.charge(), Charge::Unknown);
	assert!(attempt.settle(Some(450), at(90)).unwrap());
	let settled = attempt.clone();
	assert_eq!((settled.charge(), settled.settled_at), (COST, Some(at(90))));
	assert_eq!(settled.month, BudgetMonth::of(at(0)));
	assert_eq!(settled.run_id, authority.run_id);
	assert_eq!(settled.execution_generation, authority.generation);

	for again in [Some(450), Some(9), None] {
		assert!(!attempt.settle(again, at(91)).unwrap());
	}
	attempt.mark_unknown();
	assert!(!attempt.release_unsent(at(92)));
	assert_eq!(attempt, settled);
}

/// Giving up on an answer says nothing about the cost. Proof that the call never left does, however
/// late it comes.
#[test]
fn a_lost_call_that_never_left_costs_nothing() {
	let mut attempt = fresh(Payment::Metered);
	attempt.mark_unknown();
	assert!(attempt.release_unsent(at(90)));
	assert_eq!((attempt.charge(), attempt.settled_at), (FREE, Some(at(90))));
	assert!(!attempt.release_unsent(at(91)));
	attempt.mark_unknown();
	assert_eq!(attempt.state, ReservationState::Rejected);
}

/// A receipt without a price closes the attempt too. None that comes later reopens it.
#[test]
fn an_unknown_price_stays_unknown() {
	let mut attempt = fresh(Payment::Metered);
	assert!(attempt.settle(None, at(1)).unwrap());
	let settled = attempt.clone();
	assert_eq!(settled.state, ReservationState::Completed);
	assert!(!attempt.settle(Some(450), at(2)).unwrap());
	assert_eq!(attempt, settled);
}

#[test]
fn a_charge_is_never_negative() {
	let mut attempt = fresh(Payment::Metered);
	assert!(attempt.settle(Some(-1), at(1)).is_err());
	assert_eq!(attempt.charge(), Charge::Pending);
}

#[test]
fn an_attempt_is_recovered_and_never_made_twice() {
	let (_, authority) = working(&task(), 1, at(0));
	let attempt = || call(0x90, authority, Payment::Metered);
	let mut first = fresh(Payment::Metered);
	let again = |existing: &Reservation, new| Reservation::take(Some(existing), new, at(1));
	assert_eq!(
		again(&first, attempt()).unwrap(),
		Reserved::Recovered(ReservationState::Dispatched)
	);
	let mut other = attempt();
	other.request_digest = "sha256:other".into();
	assert_eq!(
		again(&first, other).unwrap_err().work_refusal(),
		Some(&AttemptRefusal::OtherRequest.into())
	);
	let mut lost = first.clone();
	lost.mark_unknown();
	assert_eq!(
		again(&lost, attempt()).unwrap(),
		Reserved::Recovered(ReservationState::Unknown)
	);
	assert!(lost.release_unsent(at(2)));
	assert_eq!(
		again(&lost, attempt()).unwrap(),
		Reserved::Recovered(ReservationState::Rejected)
	);
	let mut misplaced = attempt();
	misplaced.authority.workspace_id = id(0xfe);
	assert!(again(&first, misplaced).is_err());
	let another_payer = NewReservation {
		tenant_id: id(0xfd),
		..attempt()
	};
	assert!(again(&first, another_payer).is_err());
	assert!(first.release_unsent(at(2)));
	assert!(!first.release_unsent(at(3)));
	// Money that was spent after all is recorded, whatever was believed before.
	assert!(first.settle(Some(450), at(4)).unwrap());
	assert_eq!(first.charge(), COST);
}

#[test]
fn a_charge_counts_for_the_month_its_attempt_began_in() {
	let new_year = Utc.with_ymd_and_hms(2027, 1, 1, 0, 0, 0).unwrap();
	let december = BudgetMonth::of(new_year - chrono::Duration::seconds(1));
	assert_eq!(december.to_string(), "2026-12");
	assert_eq!(december.ends_at(), new_year);
	assert_eq!(BudgetMonth::of(new_year).starts_at(), new_year);
	assert_eq!("2026-12".to_owned().try_into(), Ok(december));
	assert!(BudgetMonth::try_from("2026-13".to_owned()).is_err());
}
