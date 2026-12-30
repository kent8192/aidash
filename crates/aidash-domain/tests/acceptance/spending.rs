//! ADR 0285: one allowance for everyone on a Task, inside those of its Workspace and its Tenant,
//! and one settlement for each call.
use crate::fixtures::*;
use aidash_domain::budgets::{
	Allowance, BudgetMonth, BudgetRefusal, Budgets, NewReservation, Purpose, Reservation,
	ReservationState, Reserved, Room, TaskBudget, TenantBudget, WorkspaceBudget,
};
use aidash_domain::refusal::WorkRefusal;
use aidash_domain::task::{Leave, RunAuthority, Task, TaskLimits, WaitReason};
use chrono::{TimeZone, Utc};
use rstest::rstest;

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

/// The Budgets around a call of the Task, with a limit at every level.
fn around(tenant: Allowance, workspace: Allowance, task: Allowance) -> Budgets {
	Budgets {
		tenant: TenantBudget(tenant),
		workspace: Some(WorkspaceBudget(workspace)),
		task: Some(TaskBudget(task)),
	}
}

fn call(n: u128, authority: RunAuthority, purpose: Purpose, estimate: i64) -> NewReservation {
	NewReservation {
		attempt_id: id(n),
		tenant_id: shared_tenant().id,
		authority,
		purpose,
		request_digest: format!("sha256:{n}"),
		estimate_nanocredits: estimate,
	}
}

fn fresh(new: NewReservation, budgets: &Budgets) -> Result<Reservation, WorkRefusal> {
	match Reservation::take(None, new, budgets, at(0)) {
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
		call(0x90, participant, Purpose::Participant, 600),
		&around(plenty, plenty, allowance(1_000, 300, &[])),
	)
	.unwrap();
	// A second participant gets no allowance of its own: 1000 - 600 - 300 leaves 100.
	let taken = allowance(1_000, 300, &[&first]);
	let budgets = around(plenty, plenty, taken);
	let by_peer = |estimate| call(0x91, peer, Purpose::Participant, estimate);
	assert_eq!(
		fresh(by_peer(101), &budgets),
		Err(BudgetRefusal::TaskExhausted.into())
	);
	assert!(fresh(by_peer(100), &budgets).is_ok());
	assert!(fresh(call(0x92, judge, Purpose::GoalJudge, 400), &budgets).is_ok());
	// The Workspace's and the Tenant's limits hold beside the Task's, each with room for judging
	// every open Task in it.
	let tight = allowance(900, 300, &[&first]);
	for (budgets, refusal) in [
		(
			around(plenty, tight, taken),
			BudgetRefusal::WorkspaceExhausted,
		),
		(around(tight, plenty, taken), BudgetRefusal::TenantExhausted),
	] {
		assert_eq!(fresh(by_peer(1), &budgets), Err(refusal.into()));
		assert_eq!(
			Room::left(&budgets),
			Room {
				for_participants: false,
				for_judge: true
			}
		);
	}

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
	let attempt = || call(0x90, authority, Purpose::Participant, 600);
	let mut first = fresh(attempt(), &UNLIMITED).unwrap();
	let again =
		|existing: &Reservation, new| Reservation::take(Some(existing), new, &UNLIMITED, at(1));
	assert_eq!(
		again(&first, attempt()).unwrap(),
		Reserved::Recovered(ReservationState::Dispatched)
	);
	let mut other = attempt();
	other.request_digest = "sha256:other".into();
	assert_eq!(
		again(&first, other).unwrap_err().work_refusal(),
		Some(&BudgetRefusal::OtherRequest.into())
	);
	let mut lost = first.clone();
	lost.mark_unknown();
	assert_eq!(
		again(&lost, attempt()).unwrap(),
		Reserved::Recovered(ReservationState::Unknown)
	);
	assert!(!lost.release_unsent(at(2)));
	assert_eq!(lost.counts(), (0, 600));
	assert!(lost.settle(10, at(4)).unwrap());
	assert_eq!(lost.counts(), (10, 0));
	let mut misplaced = attempt();
	misplaced.authority.workspace_id = id(0xfe);
	assert!(again(&first, misplaced).is_err());
	let another_payer = NewReservation {
		tenant_id: id(0xfd),
		..attempt()
	};
	assert!(again(&first, another_payer).is_err());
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
		&Budgets {
			workspace: Some(WorkspaceBudget(allowance(100, 100, &[]))),
			..UNLIMITED
		},
		at(0),
	);
	assert_eq!(
		refused.unwrap_err().work_refusal(),
		Some(&BudgetRefusal::WorkspaceExhausted.into())
	);
}

/// What one level lacks, no other makes up for. The refusal names the outermost Budget that is
/// short: raising one inside it would help nobody.
#[rstest]
#[case::enough([100, 100, 100], Ok(()))]
#[case::tenant([99, 100, 100], Err(BudgetRefusal::TenantExhausted))]
#[case::workspace([100, 99, 100], Err(BudgetRefusal::WorkspaceExhausted))]
#[case::task([100, 100, 99], Err(BudgetRefusal::TaskExhausted))]
#[case::workspace_and_task([100, 99, 99], Err(BudgetRefusal::WorkspaceExhausted))]
#[case::all([99, 99, 99], Err(BudgetRefusal::TenantExhausted))]
fn every_budget_around_a_call_needs_room_for_it(
	#[case] limits: [i64; 3],
	#[case] expected: Result<(), BudgetRefusal>,
) {
	let [tenant, workspace, task] = limits.map(|limit| allowance(limit, 0, &[]));
	assert_eq!(
		around(tenant, workspace, task).admit(Purpose::Participant, 100),
		expected
	);
}

#[test]
fn what_is_kept_for_goal_judges_is_theirs_at_every_level() {
	let keeps = allowance(100, 40, &[]);
	let open = Allowance::UNLIMITED;
	for (level, budgets, for_learning) in [
		("Tenant", around(keeps, open, open), 60),
		("Workspace", around(open, keeps, open), 60),
		// Learning from a finished Task takes nothing from the Task.
		("Task", around(open, open, keeps), 101),
	] {
		let most = |purpose| (0..=101).rfind(|&amount| budgets.admit(purpose, amount).is_ok());
		assert_eq!(most(Purpose::Participant), Some(60), "{level}");
		assert_eq!(most(Purpose::GoalJudge), Some(100), "{level}");
		assert_eq!(most(Purpose::Dreaming), Some(for_learning), "{level}");
	}
}

#[test]
fn a_level_without_a_limit_of_its_own_still_draws_on_the_tenant() {
	let budgets = Budgets {
		tenant: TenantBudget(allowance(100, 0, &[])),
		..UNLIMITED
	};
	assert_eq!(budgets.admit(Purpose::Participant, 100), Ok(()));
	assert_eq!(
		budgets.admit(Purpose::Participant, 101),
		Err(BudgetRefusal::TenantExhausted)
	);
	assert_eq!(UNLIMITED.admit(Purpose::Participant, i64::MAX), Ok(()));
}

/// The Task's Budget stops a Run. The Run says that it waits for money, and goes on once somebody
/// raises the Budget.
#[test]
fn raising_a_tasks_budget_makes_room_for_the_run_that_waits_for_it() {
	let (mut task, _) = task_with(TaskLimits {
		budget_limit_nanocredits: Some(1_000),
		judge_headroom_nanocredits: Some(300),
		..TaskLimits::default()
	});
	let (mut run, authority) = working(&task, 1, at(0));
	let spent = fresh(call(0x90, authority, Purpose::Participant, 700), &UNLIMITED).unwrap();
	let next = |task: &Task| {
		let limit = task.budget_limit_nanocredits.unwrap();
		let of_task = allowance(limit, task.judge_headroom_nanocredits, &[&spent]);
		let open = Allowance::UNLIMITED;
		around(open, open, of_task).admit(Purpose::Participant, 100)
	};
	assert_eq!(next(&task), Err(BudgetRefusal::TaskExhausted));
	run.leave(&authority, Leave::Wait(WaitReason::Budget), at(1))
		.unwrap();

	task.update_budget_limit(Some(1_100), at(2)).unwrap();
	assert_eq!(next(&task), Ok(()));
	run.resume(at(2)).unwrap();
	assert_eq!(run.wait_reason, None);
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
