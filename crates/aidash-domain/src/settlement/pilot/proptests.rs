//! Model tests of the Pilot Gate (#2075, ADR 0253 Section 4).
//!
//! `queue` reduces the ADR 0244 Work Queue to items, slots and Breaker Hold.
//! `world` drives the production gate with it, `reference` answers the same
//! questions without calling gate code, and `view` holds the invariants both
//! must satisfy. The properties, by the number the checks report:
//!
//! 1. splitting a wave never gets bulk items past the threshold;
//! 2. no bulk item starts above it without a valid proof or waiver;
//! 3. the gate never stops the sample or the item that verifies it;
//! 4. a proof counts for exactly the queue, item, attempt, delivery and
//!    configuration it was given for;
//! 5. a change made while a check reads outside the transaction voids it;
//! 6. check numbers only rise, and the deadline and the repair budget do not
//!    start over when findings alternate;
//! 7. every wait ends at somebody who can act, so no wait is a cycle;
//! 8. a fair host brings the queue to rest, with every item finished or owned
//!    by an operator;
//! 9. a replayed journal reaches the live state, also from before the gate;
//! 10. repeated and stale inputs change nothing;
//! 11. a Breaker Hold comes before anything the gate says;
//! 12. the scheduler starts an item exactly when admission allows it.

mod exhaustive;
mod queue;
mod reference;
mod view;
mod world;

use super::{ActiveGateInput, QueueAdmissionInput, evaluate_queue_admission};
use crate::settlement::{
	ConsumerReceipt, DispatchRole, GateOperatorKind, PilotGateConfig, PilotInterventionReason,
	PilotVerificationOutcome, QueueAdmissionDecision, QueueConditions,
};
use proptest::{prelude::*, strategy::Union, test_runner::Config};
use proptest_state_machine::{ReferenceStateMachine, StateMachineTest, prop_state_machine};
use queue::{End, Phase};
use reference::{DEADLINE, Exit, Finding, Reference, Setup, Step};
use rstest::rstest;
use view::{Check, ItemView, Marks, Reset, Verdict, View, ensure};
use world::{Ending, World, at, drain, endpoints, item_id, queue_id};

/// The gate and the reference model see the same, and what they see is sound.
fn agree(world: &World, reference: &Reference) -> Check {
	for side in 0..world.sides.len() {
		let seen = world.view(side)?;
		seen.check()?;
		let expected = reference.view(side);
		ensure(seen == expected, || {
			format!("queue {side} is {seen:?}\nbut should be {expected:?}")
		})?;
	}
	Ok(())
}

fn holds<T>(result: Result<T, String>) -> T {
	result.unwrap_or_else(|broken| panic!("{broken}"))
}

fn weight(step: &Step) -> u32 {
	match step {
		Step::StartCheck { .. } => 12,
		Step::Activate { .. } => 10,
		Step::Conclude {
			finding: Finding::Readable | Finding::Unverifiable,
			..
		}
		| Step::Finish {
			end: End::Deliver, ..
		} => 8,
		Step::Dispatch { .. } => 6,
		Step::Conclude { .. }
		| Step::Finish { .. }
		| Step::Resume { .. }
		| Step::ClearInput { .. } => 4,
		Step::Wave { .. }
		| Step::Deliver { .. }
		| Step::LateConclude { .. }
		| Step::ForeignConclude { .. }
		| Step::Advance { .. }
		| Step::Operate {
			exit: Exit::Retry, ..
		} => 2,
		Step::Reconfigure { .. }
		| Step::LateFinish { .. }
		| Step::TaintInput { .. }
		| Step::TaintOutput { .. }
		| Step::NameVerifier { .. }
		| Step::RevokeConsumer { .. }
		| Step::Operate { .. } => 1,
	}
}

struct Plans;

impl ReferenceStateMachine for Plans {
	type State = Reference;
	type Transition = Step;

	fn init_state() -> BoxedStrategy<Reference> {
		let setup =
			(0_u32..=2, 1_u32..=3, 1_usize..=2).prop_map(|(threshold, max_repairs, slots)| Setup {
				threshold,
				max_repairs,
				breaker_threshold: 2,
				slots,
				max_items: 6,
			});
		prop::collection::vec(setup, 2)
			.prop_map(Reference::new)
			.boxed()
	}

	fn transitions(state: &Reference) -> BoxedStrategy<Step> {
		let steps: Vec<(u32, Just<Step>)> = state
			.steps()
			.into_iter()
			.map(|step| (weight(&step), Just(step)))
			.collect();
		Union::new_weighted(steps).boxed()
	}

	fn preconditions(state: &Reference, step: &Step) -> bool {
		state.steps().contains(step)
	}

	fn apply(mut state: Reference, step: &Step) -> Reference {
		state.step(*step);
		state
	}
}

struct Harness;

impl StateMachineTest for Harness {
	type SystemUnderTest = World;
	type Reference = Plans;

	fn init_test(reference: &Reference) -> World {
		World::new(&reference.setups)
	}

	fn apply(mut world: World, reference: &Reference, step: Step) -> World {
		let accepted = holds(world.step(step));
		assert_eq!(accepted, reference.accepted, "the answer to {step:?}");
		world
	}

	fn check_invariants(world: &World, reference: &Reference) {
		holds(agree(world, reference));
	}

	fn teardown(world: World, _reference: Reference) {
		for side in 0..world.sides.len() {
			holds(world.check_replay(side));
			if world.sides[side].queue.closed {
				continue;
			}
			for ending in [
				Ending::Healthy,
				Ending::Unrepairable,
				Ending::Unreadable,
				Ending::AttemptsFail,
			] {
				holds(drain(world.clone(), side, ending));
			}
		}
	}
}

fn cases() -> u32 {
	std::env::var("PROPTEST_CASES")
		.ok()
		.and_then(|value| value.parse().ok())
		.unwrap_or(256)
}

prop_state_machine! {
	#![proptest_config(Config {
		cases: cases(),
		max_shrink_iters: 4_096,
		..Config::default()
	})]

	#[test]
	fn pilot_gate_matches_its_reference_model(sequential 1..100 => Harness);
}

/// Gate and reference model side by side, for the fixed scenarios.
struct Rig {
	world: World,
	reference: Reference,
}

impl Rig {
	fn new(setups: &[Setup]) -> Self {
		Self {
			world: World::new(setups),
			reference: Reference::new(setups.to_vec()),
		}
	}

	fn answer(&mut self, step: Step) -> bool {
		let accepted = holds(self.world.step(step));
		assert_eq!(
			accepted,
			self.reference.step(step),
			"the answer to {step:?}"
		);
		holds(agree(&self.world, &self.reference));
		accepted
	}

	fn accept(&mut self, steps: impl IntoIterator<Item = Step>) {
		for step in steps {
			assert!(self.answer(step), "{step:?} was refused");
		}
	}

	fn refuse(&mut self, step: Step) {
		assert!(!self.answer(step), "{step:?} was accepted");
	}

	fn view(&self) -> View {
		holds(self.world.view(0))
	}

	/// Run the sample to its delivered result and start its verification.
	fn read_sample(&mut self) {
		let item = self.view().sample.expect("a sample");
		self.accept([
			dispatch(item),
			finish(item, End::Deliver),
			Step::StartCheck { side: 0 },
		]);
	}
}

fn dispatch(item: usize) -> Step {
	Step::Dispatch { side: 0, item }
}

fn finish(item: usize, end: End) -> Step {
	Step::Finish { side: 0, item, end }
}

fn conclude(finding: Finding) -> Step {
	Step::Conclude { side: 0, finding }
}

fn person(exit: Exit) -> Step {
	Step::Operate {
		side: 0,
		by: GateOperatorKind::Person,
		authority: true,
		fresh: true,
		exit,
	}
}

/// The defaults of production on one slot.
const PRODUCTION: Setup = Setup {
	threshold: 10,
	max_repairs: 3,
	breaker_threshold: 5,
	slots: 1,
	max_items: 948,
};

const SMALL: Setup = Setup {
	threshold: 1,
	max_repairs: 2,
	breaker_threshold: 5,
	slots: 1,
	max_items: 6,
};

fn started(setup: Setup, waves: &[usize]) -> Rig {
	let mut rig = Rig::new(&[setup]);
	rig.accept([Step::Activate { side: 0 }]);
	rig.accept(waves.iter().map(|&items| Step::Wave { side: 0, items }));
	rig
}

/// ADR 0244 Decision 7 keeps the Breaker open for one failure of eleven items.
/// The gate must then name the next sample by itself, or all others wait for a
/// pilot that is gone.
#[rstest]
#[case::one_wave(&[11])]
#[case::two_waves(&[6, 5])]
#[case::one_item_at_a_time(&[1; 11])]
#[case::a_large_wave(&[948])]
fn a_failed_sample_hands_over_on_one_slot(#[case] waves: &[usize]) {
	let mut rig = started(PRODUCTION, waves);
	assert_eq!(rig.view().sample, Some(0));
	rig.refuse(dispatch(1));
	rig.accept([dispatch(0), finish(0, End::Fail)]);
	assert_eq!(rig.view().sample, Some(1));
	assert_eq!(rig.view().items[2].verdict, Verdict::Repairing(1));
	rig.refuse(dispatch(2));
	rig.read_sample();
	rig.refuse(dispatch(2));
	rig.accept([conclude(Finding::Readable), dispatch(2)]);
	holds(rig.world.check_replay(0));
	if rig.view().items.len() == 11 {
		holds(drain(rig.world, 0, Ending::Healthy));
	}
}

#[test]
fn a_wave_up_to_the_threshold_needs_no_sample() {
	let mut rig = started(PRODUCTION, &[10]);
	assert_eq!(rig.view().sample, None);
	rig.accept([dispatch(0), finish(0, End::Fail), dispatch(1)]);
	rig.accept([Step::Wave { side: 0, items: 1 }]);
	assert_eq!(rig.view().sample, Some(2));
	rig.refuse(dispatch(3));
}

/// The checks must see the deadlock itself: without the rotation the same
/// scenario fails on the wait graph and never drains.
#[test]
fn a_gate_without_rotation_is_reported_as_a_deadlock() {
	let mut world = World::new(&[PRODUCTION]);
	world.sides[0].forget_rotation = true;
	for step in [
		Step::Activate { side: 0 },
		Step::Wave { side: 0, items: 11 },
		dispatch(0),
		finish(0, End::Fail),
	] {
		assert!(holds(world.step(step)));
	}
	let view = holds(world.view(0));
	assert_eq!(view.pick, None);
	let broken = view.every_wait_has_an_owner().unwrap_err();
	assert!(broken.starts_with("P7"), "{broken}");
	assert!(drain(world, 0, Ending::Healthy).is_err());
}

fn waiting(verdict: Verdict) -> ItemView {
	ItemView {
		phase: Phase::Waiting,
		input_tainted: false,
		verdict,
	}
}

/// Three items over a threshold of one, with item 0 as the running sample.
fn sound_view() -> View {
	View {
		active: true,
		closed: false,
		held: false,
		threshold: 1,
		items: vec![
			ItemView {
				phase: Phase::Running,
				input_tainted: false,
				verdict: Verdict::NotWaiting,
			},
			waiting(Verdict::AwaitPilot),
			waiting(Verdict::AwaitPilot),
		],
		sample: Some(0),
		verifier: None,
		checking: false,
		cleared: false,
		repair_attempts_used: 0,
		check_sequence: 0,
		window: None,
		pick: None,
	}
}

/// Every check refuses a view that breaks exactly its rule.
#[rstest]
#[case::bulk_without_clearance("P1/P2", |view: &mut View| {
	view.items[1].verdict = Verdict::Go;
	view.pick = Some(1);
})]
#[case::blocked_sample("P3", |view: &mut View| view.items[0] = waiting(Verdict::Repairing(1)))]
#[case::missing_sample("P7", |view: &mut View| view.sample = None)]
#[case::dead_sample("P7", |view: &mut View| view.items[0].phase = Phase::Failed)]
#[case::ignored_breaker("P11", |view: &mut View| view.held = true)]
#[case::refused_pick("P12", |view: &mut View| view.pick = Some(1))]
#[case::overlooked_item("P12", |view: &mut View| view.items[0] = waiting(Verdict::Go))]
fn each_check_refuses_a_view_that_breaks_it(#[case] rule: &str, #[case] break_it: fn(&mut View)) {
	let mut view = sound_view();
	holds(view.check());
	break_it(&mut view);
	let broken = view.check().unwrap_err();
	assert!(broken.starts_with(rule), "{broken}");
}

/// Bulk items wait for the pilot, the finished pilot for its verifier, and the
/// verifier for the pilot again.
#[test]
fn a_verifier_behind_the_gate_is_reported_as_a_cycle() {
	let mut view = sound_view();
	view.items[0].phase = Phase::Done;
	view.verifier = Some(1);
	let broken = view.every_wait_has_an_owner().unwrap_err();
	assert!(broken.contains("cycle"), "{broken}");
}

#[test]
fn counters_that_start_over_are_reported() {
	let before = Marks {
		check_sequence: 4,
		config_generation: 2,
		epoch: 3,
		repair_attempts_used: 1,
		window: Some((10, 12)),
	};
	let changed = |change: fn(&mut Marks)| {
		let mut after = before.clone();
		change(&mut after);
		after
	};
	let moved = changed(|marks| marks.window = Some((11, 13)));
	let refilled = changed(|marks| marks.repair_attempts_used = 0);
	let repeated = changed(|marks| marks.check_sequence = 3);
	holds(before.check_successor(&before, Reset::Nothing));
	assert!(before.check_successor(&moved, Reset::Nothing).is_err());
	assert!(before.check_successor(&refilled, Reset::Deadline).is_err());
	assert!(before.check_successor(&repeated, Reset::Round).is_err());
	holds(before.check_successor(&refilled, Reset::Round));
}

/// Neither a missing result nor a new sample moves the deadline that the first
/// unverifiable check set, and unverifiable checks use no repair attempt.
#[test]
fn alternating_findings_keep_the_first_deadline() {
	let mut rig = started(
		Setup {
			max_repairs: 3,
			..SMALL
		},
		&[6],
	);
	rig.read_sample();
	rig.accept([
		conclude(Finding::Unverifiable),
		Step::Advance { secs: 1 },
		Step::StartCheck { side: 0 },
		conclude(Finding::Missing),
	]);
	rig.read_sample();
	rig.accept([conclude(Finding::Unverifiable)]);
	let view = rig.view();
	assert_eq!(view.window, Some((0, DEADLINE)));
	assert_eq!(view.repair_attempts_used, 1);
	assert_eq!(view.check_sequence, 3);
	assert_eq!(view.items[5].verdict, Verdict::Unreadable);
	rig.accept([Step::Advance { secs: 1 }]);
	assert_eq!(
		rig.view().items[5].verdict,
		Verdict::Operator(PilotInterventionReason::UnverifiableDeadlineExceeded)
	);
}

/// A replacement that is still at work when the first deadline passes does not
/// put it off, and its late end finds the round over.
#[test]
fn a_running_replacement_does_not_outlive_the_first_deadline() {
	let mut rig = started(
		Setup {
			max_repairs: 3,
			..SMALL
		},
		&[6],
	);
	rig.read_sample();
	rig.accept([
		conclude(Finding::Unverifiable),
		Step::StartCheck { side: 0 },
		conclude(Finding::Missing),
	]);
	let replacement = rig.view().sample.expect("a second sample");
	rig.accept([dispatch(replacement), Step::Advance { secs: DEADLINE }]);
	let overdue = Verdict::Operator(PilotInterventionReason::UnverifiableDeadlineExceeded);
	assert_eq!(rig.view().sample, None);
	assert_eq!(rig.view().items[5].verdict, overdue);
	rig.accept([finish(replacement, End::Deliver)]);
	assert_eq!(rig.view().items[5].verdict, overdue);
	rig.accept([person(Exit::Retry)]);
	assert_eq!(rig.view().window, None);
}

/// An operator leaves an Intervention, and nothing else: without one the pilot
/// goes on, and a decision made before it opened is void.
#[rstest]
#[case(Exit::Retry)]
#[case(Exit::Waive)]
fn a_decision_needs_the_intervention_it_was_made_for(#[case] exit: Exit) {
	let mut rig = started(SMALL, &[6]);
	rig.refuse(person(exit));
	rig.refuse(dispatch(1));
	let before = rig.world.sides[0].gate.epoch().unwrap();
	rig.accept([
		dispatch(0),
		finish(0, End::Fail),
		dispatch(1),
		finish(1, End::Fail),
	]);
	assert_eq!(rig.world.sides[0].gate.epoch(), Some(before + 1));
	let stale = Step::Operate {
		side: 0,
		by: GateOperatorKind::Person,
		authority: true,
		fresh: false,
		exit,
	};
	rig.refuse(stale);
	rig.accept([person(exit)]);
}

/// The repair budget ends in an Intervention, and each exit leaves it.
#[rstest]
#[case(Exit::Retry)]
#[case(Exit::Waive)]
#[case(Exit::Close)]
fn an_exhausted_repair_budget_waits_for_an_operator(#[case] exit: Exit) {
	let mut rig = started(SMALL, &[6]);
	rig.accept([
		dispatch(0),
		finish(0, End::Fail),
		dispatch(1),
		finish(1, End::Fail),
	]);
	let exhausted = Verdict::Operator(PilotInterventionReason::RepairBudgetExhausted);
	assert_eq!(rig.view().sample, None);
	assert_eq!(rig.view().items[2].verdict, exhausted);
	rig.refuse(Step::Operate {
		side: 0,
		by: GateOperatorKind::Participant,
		authority: true,
		fresh: true,
		exit,
	});
	rig.accept([person(exit)]);
	let view = rig.view();
	match exit {
		Exit::Retry => {
			// The failed items are open again and go first.
			assert_eq!(view.sample, Some(0));
			assert_eq!(view.repair_attempts_used, 0);
		}
		Exit::Waive => assert_eq!(view.items[2].verdict, Verdict::Go),
		Exit::Close => assert!(
			view.items
				.iter()
				.all(|item| !matches!(item.phase, Phase::Waiting | Phase::Running))
		),
	}
	if exit != Exit::Close {
		holds(drain(rig.world, 0, Ending::Healthy));
	}
}

/// What changes while the consumer reads outside the transaction voids the
/// check, and what changes afterwards voids the proof.
#[rstest]
#[case::another_delivery(Step::Deliver { side: 0, item: 0 })]
#[case::tainted_output(Step::TaintOutput { side: 0, item: 0 })]
#[case::another_configuration(Step::Reconfigure { side: 0, threshold: 1, fresh: true })]
#[case::revoked_consumer(Step::RevokeConsumer { side: 0 })]
fn an_outside_change_voids_the_check_and_the_proof(#[case] change: Step) {
	let mut rig = started(SMALL, &[6]);
	rig.read_sample();
	rig.accept([change]);
	assert!(rig.world.sides[0].spent.is_some());
	rig.refuse(Step::LateConclude { side: 0 });
	rig.refuse(dispatch(5));

	let mut rig = started(SMALL, &[6]);
	rig.read_sample();
	rig.accept([conclude(Finding::Readable)]);
	assert_eq!(rig.view().items[5].verdict, Verdict::Go);
	rig.accept([change]);
	assert!(!rig.view().cleared);
	rig.refuse(dispatch(5));
}

/// A Breaker Hold stops the sample too. Ending it does not refill the repair
/// budget, and a retry of the gate does not end it.
#[test]
fn a_breaker_hold_comes_before_the_pilot() {
	let mut rig = started(
		Setup {
			max_repairs: 3,
			breaker_threshold: 2,
			..SMALL
		},
		&[6],
	);
	rig.accept([
		dispatch(0),
		finish(0, End::Fail),
		dispatch(1),
		finish(1, End::Fail),
	]);
	let sample = rig.view().sample.expect("a sample is ready for the resume");
	assert_eq!(rig.view().items[sample].verdict, Verdict::Breaker);
	rig.refuse(dispatch(sample));
	rig.refuse(person(Exit::Retry));
	rig.accept([Step::Resume {
		side: 0,
		person: false,
	}]);
	let view = rig.view();
	assert_eq!(view.sample, Some(0));
	assert_eq!(view.repair_attempts_used, 2);
}

/// The item that reads the sample runs on the only slot, and naming it opens
/// the gate for no second item.
#[test]
fn a_verifier_item_runs_on_the_only_slot() {
	let mut rig = started(SMALL, &[4]);
	rig.accept([
		dispatch(0),
		finish(0, End::Deliver),
		Step::NameVerifier { side: 0, item: 1 },
	]);
	rig.refuse(Step::NameVerifier { side: 0, item: 2 });
	rig.refuse(dispatch(2));
	rig.accept([
		dispatch(1),
		finish(1, End::Deliver),
		Step::StartCheck { side: 0 },
		conclude(Finding::Readable),
		dispatch(2),
	]);
}

/// Two queues with the same name in different Root Threads: the check and the
/// receipt of one are worthless in the other.
#[test]
fn a_receipt_opens_only_its_own_queue() {
	let mut rig = Rig::new(&[SMALL, SMALL]);
	for side in 0..2 {
		rig.accept([Step::Activate { side }, Step::Wave { side, items: 3 }]);
	}
	rig.read_sample();
	rig.refuse(Step::ForeignConclude { side: 1 });
	rig.accept([conclude(Finding::Readable)]);
	rig.refuse(Step::Dispatch { side: 1, item: 1 });

	let Some(PilotVerificationOutcome::Verified { receipt }) =
		rig.world.sides[0].gate.verification()
	else {
		panic!("the first queue is verified");
	};
	let decide = |queue: usize, receipt: &ConsumerReceipt| {
		evaluate_queue_admission(
			&QueueAdmissionInput {
				queue: &queue_id(queue),
				item_id: &item_id(1),
				role: DispatchRole::BulkItem,
				conditions: QueueConditions::default(),
				cumulative_submitted_items: 3,
				gate: Some(ActiveGateInput {
					config: PilotGateConfig {
						bulk_threshold: 1,
						..PilotGateConfig::default()
					},
					endpoints: &endpoints(1),
					config_generation: 1,
					delivery: Some(&receipt.binding().delivery),
					verification: &PilotVerificationOutcome::Verified {
						receipt: Box::new(receipt.clone()),
					},
				}),
			},
			at(0),
		)
	};
	assert!(matches!(
		decide(0, &receipt),
		QueueAdmissionDecision::Admit(_)
	));
	assert!(matches!(
		decide(1, &receipt),
		QueueAdmissionDecision::HoldWaitingForPilot { .. }
	));
}

#[test]
fn changing_endpoints_does_not_renew_a_deadline_or_clear_the_intervention() {
	let mut rig = started(SMALL, &[6]);
	rig.read_sample();
	let change = Step::Reconfigure {
		side: 0,
		threshold: 1,
		fresh: true,
	};
	rig.accept([
		conclude(Finding::Unverifiable),
		Step::Advance { secs: 1 },
		change,
	]);
	assert_eq!(rig.view().window, Some((0, DEADLINE)));
	rig.accept([Step::Advance { secs: 1 }, change]);
	assert_eq!(
		rig.view().items[5].verdict,
		Verdict::Operator(PilotInterventionReason::UnverifiableDeadlineExceeded)
	);
}
