//! Every reachable state of small queues. The properties hold in all of them,
//! so a deadlock cannot hide behind an unlikely order of events.
//!
//! Two states are one when the reference model answers alike from both on.
//! Counters that only have to differ from earlier values are left out, and the
//! stale results they protect against are tried on every edge instead.

use super::{
	agree,
	queue::End,
	reference::{Exit, Reference, Setup, Step},
	view::{Verdict, ensure},
	world::{Ending, World, drain},
};
use crate::settlement::{GateOperatorKind, PilotInterventionReason};
use rstest::rstest;
use stateright::{Checker, Model, Property};
use std::{
	hash::{Hash, Hasher},
	time::{Duration, Instant},
};

const TIME_LIMIT: Duration = Duration::from_secs(600);

/// Steps that could go on forever and are therefore counted.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Limited {
	Return,
	TaintInput,
	TaintOutput,
	Redeliver,
	Reconfigure,
	Waive,
	Retry,
	PersonResume,
	Revoke,
	NameVerifier,
}

#[derive(Clone, Debug)]
struct SmallQueue {
	setup: Setup,
	budget: Vec<(Limited, u8)>,
}

#[derive(Clone, Debug, PartialEq)]
struct Node {
	world: World,
	reference: Reference,
	budget: Vec<(Limited, u8)>,
	broken: Option<String>,
}

impl Hash for Node {
	fn hash<H: Hasher>(&self, state: &mut H) {
		self.reference.fingerprint(state);
		self.budget.hash(state);
		self.broken.is_some().hash(state);
	}
}

impl Node {
	fn limit_of(&self, step: Step) -> Option<Limited> {
		match step {
			Step::Finish {
				end: End::Return, ..
			} => Some(Limited::Return),
			Step::TaintInput { .. } => Some(Limited::TaintInput),
			Step::TaintOutput { .. } => Some(Limited::TaintOutput),
			Step::Deliver { side, item }
				if self.world.sides[side].queue.items[item].version > 0 =>
			{
				Some(Limited::Redeliver)
			}
			Step::Reconfigure { .. } => Some(Limited::Reconfigure),
			Step::Operate {
				exit: Exit::Waive, ..
			} => Some(Limited::Waive),
			Step::Operate {
				exit: Exit::Retry, ..
			} => Some(Limited::Retry),
			Step::Resume { person: true, .. } => Some(Limited::PersonResume),
			Step::RevokeConsumer { .. } => Some(Limited::Revoke),
			Step::NameVerifier { .. } => Some(Limited::NameVerifier),
			_ => None,
		}
	}

	fn wants(&self, step: Step, setup: &Setup) -> bool {
		let useful = match step {
			Step::LateFinish { .. } | Step::LateConclude { .. } | Step::ForeignConclude { .. } => {
				false
			}
			// More time changes nothing without a deadline or after it.
			Step::Advance { secs } => {
				secs == 1
					&& self
						.reference
						.until_deadline(0)
						.is_some_and(|left| left > 0)
			}
			Step::Reconfigure {
				threshold, fresh, ..
			} => fresh && threshold == setup.threshold,
			Step::Operate {
				by,
				authority,
				fresh,
				..
			} => by == GateOperatorKind::Person && authority && fresh,
			_ => true,
		};
		useful
			&& self.limit_of(step).is_none_or(|limit| {
				self.budget
					.iter()
					.any(|&(kind, left)| kind == limit && left > 0)
			})
	}

	fn take(&mut self, step: Step) -> Result<bool, String> {
		if let Some(limit) = self.limit_of(step) {
			for (kind, left) in &mut self.budget {
				if *kind == limit {
					*left -= 1;
				}
			}
		}
		let accepted = self.world.step(step)?;
		let expected = self.reference.step(step);
		ensure(accepted == expected, || {
			format!("{step:?} was answered with {accepted}, not {expected}")
		})?;
		self.world.step(Step::LateConclude { side: 0 })?;
		agree(&self.world, &self.reference)?;
		Ok(accepted)
	}

	fn waits_with(&self, verdict: Verdict) -> bool {
		self.reference
			.view(0)
			.items
			.iter()
			.any(|item| item.verdict == verdict)
	}
}

impl Model for SmallQueue {
	type State = Node;
	type Action = Step;

	fn init_states(&self) -> Vec<Node> {
		vec![Node {
			world: World::new(&[self.setup]).without_journal(),
			reference: Reference::new(vec![self.setup]),
			budget: self.budget.clone(),
			broken: None,
		}]
	}

	fn actions(&self, state: &Node, actions: &mut Vec<Step>) {
		if state.broken.is_none() {
			actions.extend(
				state
					.reference
					.steps()
					.into_iter()
					.filter(|&step| state.wants(step, &self.setup)),
			);
		}
	}

	fn next_state(&self, last: &Node, step: Step) -> Option<Node> {
		let mut next = last.clone();
		match next.take(step) {
			Ok(true) => Some(next),
			Ok(false) => None,
			Err(broken) => {
				next.broken = Some(broken);
				Some(next)
			}
		}
	}

	fn properties(&self) -> Vec<Property<Self>> {
		vec![
			Property::<Self>::always("the gate keeps every invariant", |_, node| {
				node.broken.is_none()
			}),
			Property::<Self>::always("a healthy host finishes every item", |_, node| {
				node.broken.is_some() || drain(node.world.clone(), 0, Ending::Healthy).is_ok()
			}),
			Property::<Self>::sometimes("the repair budget runs out", |_, node| {
				node.waits_with(Verdict::Operator(
					PilotInterventionReason::RepairBudgetExhausted,
				))
			}),
			Property::<Self>::sometimes("the deadline passes", |_, node| {
				node.waits_with(Verdict::Operator(
					PilotInterventionReason::UnverifiableDeadlineExceeded,
				))
			}),
			Property::<Self>::sometimes("the Breaker holds", |_, node| node.reference.view(0).held),
			Property::<Self>::sometimes("a cleared gate admits bulk items", |_, node| {
				let view = node.reference.view(0);
				view.active && view.cleared && node.waits_with(Verdict::Go)
			}),
		]
	}
}

#[rstest]
#[case::operators_and_interruptions(
	2,
	1,
	&[
		(Limited::Return, 1),
		(Limited::TaintInput, 1),
		(Limited::Waive, 1),
		(Limited::Retry, 1),
		(Limited::PersonResume, 1),
	],
)]
#[case::changes_from_outside(
	2,
	1,
	&[
		(Limited::TaintOutput, 1),
		(Limited::Redeliver, 1),
		(Limited::Reconfigure, 1),
		(Limited::Revoke, 1),
		(Limited::Retry, 1),
	],
)]
#[case::three_items_on_two_slots(3, 2, &[(Limited::NameVerifier, 1), (Limited::Retry, 1)])]
fn every_state_of_a_small_queue_is_safe_and_drains(
	#[case] max_items: usize,
	#[case] slots: usize,
	#[case] budget: &[(Limited, u8)],
) {
	let started = Instant::now();
	let threads = std::thread::available_parallelism().map_or(1, |n| n.get().min(4));
	let checker = SmallQueue {
		setup: Setup {
			threshold: 1,
			max_repairs: max_items as u32 - 1,
			breaker_threshold: 2,
			slots,
			max_items,
		},
		budget: budget.to_vec(),
	}
	.checker()
	.threads(threads)
	.timeout(TIME_LIMIT)
	.spawn_bfs()
	.join();
	eprintln!(
		"Pilot Gate, {max_items} items: {} distinct states, {:?}",
		checker.unique_state_count(),
		started.elapsed()
	);
	checker.assert_properties();
	assert!(started.elapsed() < TIME_LIMIT, "the search did not finish");
}
