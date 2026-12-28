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
