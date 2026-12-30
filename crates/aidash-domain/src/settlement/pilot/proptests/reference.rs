//! An independent model of what the gate must answer. It calls no gate code:
//! instead of tracking a clearance through events it keeps the facts a proof was
//! given for and compares them with the live facts whenever it is asked.

use super::{
	queue::{End, Phase, Queue},
	view::{ItemView, Verdict, View},
};
use crate::settlement::{GateOperatorKind, PilotInterventionReason};
use std::hash::{Hash, Hasher};

/// Seconds from the first unverifiable check to an Intervention.
pub const DEADLINE: i64 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Setup {
	pub threshold: u32,
	pub max_repairs: u32,
	pub breaker_threshold: u32,
	pub slots: usize,
	pub max_items: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Finding {
	Readable,
	WrongContent,
	WrongReader,
	Missing,
	Unverifiable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Exit {
	Retry,
	Waive,
	Close,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Step {
	Wave {
		side: usize,
		items: usize,
	},
	Activate {
		side: usize,
	},
	Reconfigure {
		side: usize,
		threshold: u32,
		fresh: bool,
	},
	/// Also tried for items the gate refuses.
	Dispatch {
		side: usize,
		item: usize,
	},
	Finish {
		side: usize,
		item: usize,
		end: End,
	},
	/// The end of an attempt that a newer one replaced.
	LateFinish {
		side: usize,
		item: usize,
	},
	Deliver {
		side: usize,
		item: usize,
	},
	TaintInput {
		side: usize,
		item: usize,
	},
	ClearInput {
		side: usize,
		item: usize,
	},
	TaintOutput {
		side: usize,
		item: usize,
	},
	NameVerifier {
		side: usize,
		item: usize,
	},
	StartCheck {
		side: usize,
	},
	Conclude {
		side: usize,
		finding: Finding,
	},
	/// The result of a check that a change or a later check made void.
	LateConclude {
		side: usize,
	},
	/// The running check of the other queue, sent to this one.
	ForeignConclude {
		side: usize,
	},
	RevokeConsumer {
		side: usize,
	},
	Resume {
		side: usize,
		person: bool,
	},
	Operate {
		side: usize,
		by: GateOperatorKind,
		authority: bool,
		fresh: bool,
		exit: Exit,
	},
	Advance {
		secs: i64,
	},
}

/// Everything a proof depends on, read from the live queue.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Facts {
	generation: u64,
	item: usize,
	attempt: u32,
	version: u64,
	revocations: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Gate {
	threshold: u32,
	generation: u64,
	revocations: u32,
	checks: u64,
	conductor_retries: u32,
	pilot: Option<usize>,
	helper: Option<usize>,
	/// Samples lost in this round.
	lost: u32,
	doubt_since: Option<i64>,
	checking: Option<Facts>,
	unreadable: Option<Facts>,
	proof: Option<Facts>,
	/// Generation and number of reopenings the waiver was given at.
	waiver: Option<(u64, u32)>,
	stopped: Option<PilotInterventionReason>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Expected {
	setup: Setup,
	queue: Queue,
	gate: Option<Gate>,
}

impl Expected {
	fn facts(&self) -> Option<Facts> {
		let gate = self.gate.as_ref()?;
		let item = gate.pilot?;
		let live = &self.queue.items[item];
		(live.phase == Phase::Done).then_some(Facts {
			generation: gate.generation,
			item,
			attempt: live.attempt,
			version: live.version,
			revocations: gate.revocations,
		})
	}

	fn holds(&self, facts: Option<Facts>) -> bool {
		facts.is_some() && facts == self.facts()
	}

	fn proven(&self, gate: &Gate) -> bool {
		self.holds(gate.proof)
	}

	fn waived(&self, gate: &Gate) -> bool {
		gate.waiver == Some((gate.generation, self.queue.reopenings))
	}

	fn cleared(&self, gate: &Gate) -> bool {
		self.proven(gate) || self.waived(gate)
	}

	fn needs_proof(&self, gate: &Gate) -> bool {
		!self.queue.closed
			&& self.queue.items.len() > gate.threshold as usize
			&& gate.stopped.is_none()
			&& !self.cleared(gate)
	}

	fn busy_helper(&self) -> bool {
		self.gate
			.as_ref()
			.and_then(|gate| gate.helper)
			.is_some_and(|item| {
				matches!(
					self.queue.items[item].phase,
					Phase::Waiting | Phase::Running
				)
			})
	}

	fn verdict(&self, item: usize) -> Verdict {
		let live = &self.queue.items[item];
		if live.phase != Phase::Waiting {
			return Verdict::NotWaiting;
		}
		if self.queue.held() {
			return Verdict::Breaker;
		}
		if live.input_tainted {
			return Verdict::Taint;
		}
		let Some(gate) = &self.gate else {
			return Verdict::Go;
		};
		let on_pilot_path = [gate.pilot, gate.helper].contains(&Some(item));
		if on_pilot_path || self.queue.items.len() <= gate.threshold as usize || self.cleared(gate)
		{
			return Verdict::Go;
		}
		if let Some(reason) = gate.stopped {
			return Verdict::Operator(reason);
		}
		if self.holds(gate.unreadable) {
			return Verdict::Unreadable;
		}
		match gate.lost {
			0 => Verdict::AwaitPilot,
			lost => Verdict::Repairing(lost),
		}
	}

	fn view(&self) -> View {
		let items: Vec<ItemView> = (0..self.queue.items.len())
			.map(|item| ItemView {
				phase: self.queue.items[item].phase,
				input_tainted: self.queue.items[item].input_tainted,
				verdict: self.verdict(item),
			})
			.collect();
		let pick = self
			.queue
			.waiting()
			.into_iter()
			.find(|&item| items[item].verdict == Verdict::Go);
		let gate = self.gate.as_ref();
		View {
			active: gate.is_some(),
			closed: self.queue.closed,
			held: self.queue.held(),
			threshold: gate.map_or(self.setup.threshold, |gate| gate.threshold),
			items,
			sample: gate.and_then(|gate| gate.pilot),
			verifier: gate.and_then(|gate| gate.helper),
			checking: gate.is_some_and(|gate| self.holds(gate.checking)),
			cleared: gate.is_some_and(|gate| self.cleared(gate)),
			repair_attempts_used: gate.map_or(0, |gate| gate.lost),
			check_sequence: gate.map_or(0, |gate| gate.checks),
			window: gate
				.and_then(|gate| gate.doubt_since)
				.map(|since| (since, since + DEADLINE)),
			pick,
		}
	}

	/// While bulk items need a proof, somebody must be on the way to give one.
	fn hand_over(&mut self, now: i64) {
		let Some(gate) = &self.gate else {
			return;
		};
		if !self.needs_proof(gate) {
			return;
		}
		let ready = self.queue.waiting();
		let blocked = gate.pilot.is_some_and(|pilot| {
			self.queue.items[pilot].phase == Phase::Waiting && !ready.contains(&pilot)
		});
		let no_pilot = gate.pilot.is_none() || blocked;
		let late = gate
			.doubt_since
			.is_some_and(|since| now - since >= DEADLINE);
		let stopped = if late {
			Some(PilotInterventionReason::UnverifiableDeadlineExceeded)
		} else if !ready.is_empty() && no_pilot && gate.lost >= self.setup.max_repairs {
			Some(PilotInterventionReason::RepairBudgetExhausted)
		} else {
			None
		};
		let Some(gate) = &mut self.gate else {
			return;
		};
		if blocked || stopped.is_some() {
			gate.drop_pilot();
		}
		gate.stopped = stopped;
		if gate.stopped.is_none() && gate.pilot.is_none() {
			gate.pilot = ready.first().copied();
		}
	}

	fn new(setup: Setup) -> Self {
		Self {
			setup,
			queue: Queue::new(setup.slots, setup.breaker_threshold),
			gate: None,
		}
	}

	/// Apply one step. Returns whether the queue or its gate accepts it.
	fn step(&mut self, step: Step, now: i64) -> bool {
		match step {
			Step::Wave { items, .. } => self.queue.accept(items),
			Step::Activate { .. } => self.gate = Some(Gate::new(self.setup.threshold)),
			Step::Reconfigure {
				threshold, fresh, ..
			} => {
				let Some(gate) = self.gate.as_mut().filter(|_| fresh) else {
					return false;
				};
				// A route change invalidates the sample, not the round.
				gate.drop_pilot();
				gate.checking = None;
				gate.unreadable = None;
				gate.proof = None;
				gate.waiver = None;
				gate.threshold = threshold;
				gate.generation += 1;
			}
			Step::Dispatch { item, .. } => {
				if self.verdict(item) != Verdict::Go || !self.queue.slot_free() {
					return false;
				}
				self.queue.start(item);
			}
			Step::Finish { item, end, .. } => {
				let reopened = self.queue.finish(item, end);
				if end == End::Fail
					&& let Some(gate) = self.gate_of(item)
				{
					gate.lose_pilot();
				}
				if end == End::Deliver {
					self.deliver(item);
				}
				if reopened {
					self.reopened();
				}
			}
			Step::Deliver { item, .. } => self.deliver(item),
			Step::TaintInput { item, .. } => self.queue.items[item].input_tainted = true,
			Step::ClearInput { item, .. } => self.queue.items[item].input_tainted = false,
			Step::TaintOutput { item, .. } => {
				self.queue.items[item].output_tainted = true;
				self.drop_tainted(item);
			}
			Step::NameVerifier { item, .. } => {
				let ready = self.queue.waiting().contains(&item);
				let Some(gate) = &mut self.gate else {
					return false;
				};
				match (gate.pilot, gate.helper) {
					(Some(_), Some(helper)) => return helper == item,
					(Some(pilot), None) if pilot != item && ready => gate.helper = Some(item),
					_ => return false,
				}
			}
			Step::StartCheck { .. } => {
				let facts = self.facts();
				let ready = self
					.gate
					.as_ref()
					.is_some_and(|gate| self.needs_proof(gate) && !self.holds(gate.checking));
				let Some(gate) = self.gate.as_mut().filter(|_| ready && facts.is_some()) else {
					return false;
				};
				gate.checks += 1;
				gate.checking = facts;
			}
			Step::Conclude { finding, .. } => return self.conclude(finding, now),
			Step::RevokeConsumer { .. } => {
				if let Some(gate) = &mut self.gate {
					gate.revocations += 1;
				}
			}
			Step::Resume { person, .. } => {
				if !self.queue.resume(person) {
					return false;
				}
				self.reopened();
			}
			Step::Operate {
				by,
				authority,
				fresh,
				exit,
				..
			} => return self.operate(by, authority, fresh, exit),
			Step::LateFinish { .. } | Step::LateConclude { .. } | Step::ForeignConclude { .. } => {
				return false;
			}
			Step::Advance { .. } => {}
		}
		true
	}

	fn gate_of(&mut self, pilot: usize) -> Option<&mut Gate> {
		self.gate.as_mut().filter(|gate| gate.pilot == Some(pilot))
	}

	fn deliver(&mut self, item: usize) {
		self.queue.items[item].version += 1;
		if self.queue.items[item].output_tainted {
			self.drop_tainted(item);
		}
	}

	/// A tainted result is no failed attempt, but it proves nothing either.
	fn drop_tainted(&mut self, item: usize) {
		if self.queue.items[item].version > 0
			&& let Some(gate) = self.gate_of(item)
		{
			gate.drop_pilot();
		}
	}

	/// Reopened items go first, so a pilot that has not started gives way.
	fn reopened(&mut self) {
		if let Some(gate) = &mut self.gate
			&& gate
				.pilot
				.is_some_and(|pilot| self.queue.items[pilot].phase == Phase::Waiting)
		{
			gate.drop_pilot();
		}
	}

	fn conclude(&mut self, finding: Finding, now: i64) -> bool {
		let facts = self.facts();
		let delivered = facts.is_some_and(|facts| facts.version > 0);
		let current = self
			.gate
			.as_ref()
			.is_some_and(|gate| self.holds(gate.checking));
		let Some(gate) = self.gate.as_mut().filter(|_| current) else {
			return false;
		};
		match finding {
			Finding::WrongReader => return false,
			Finding::Readable | Finding::WrongContent if !delivered => return false,
			Finding::Readable => {
				gate.proof = facts;
				gate.doubt_since = None;
			}
			Finding::WrongContent | Finding::Missing => gate.lose_pilot(),
			Finding::Unverifiable => {
				gate.unreadable = facts;
				gate.doubt_since.get_or_insert(now);
			}
		}
		gate.checking = None;
		if finding != Finding::Unverifiable {
			gate.unreadable = None;
		}
		true
	}

	fn operate(&mut self, by: GateOperatorKind, authority: bool, fresh: bool, exit: Exit) -> bool {
		let allowed = match by {
			GateOperatorKind::Person => true,
			GateOperatorKind::Conductor => {
				exit != Exit::Close && self.gate.as_ref().is_some_and(|g| g.conductor_retries < 2)
			}
			GateOperatorKind::Participant => false,
		};
		let Some(gate) = self.gate.as_mut().filter(|_| allowed && authority && fresh) else {
			return false;
		};
		match exit {
			Exit::Retry => {
				if gate.stopped.is_none() {
					return false;
				}
				if by == GateOperatorKind::Conductor {
					gate.conductor_retries += 1;
				}
				gate.begin_round();
				self.queue.retry_failures();
			}
			Exit::Waive => {
				if gate.stopped.is_none() {
					return false;
				}
				gate.begin_round();
				gate.waiver = Some((gate.generation, self.queue.reopenings));
			}
			Exit::Close => self.queue.close(),
		}
		true
	}

	/// Steps worth trying now, including ones that must be refused.
	fn steps(&self, side: usize) -> Vec<Step> {
		if self.queue.closed {
			return Vec::new();
		}
		let mut steps: Vec<Step> = (1..=self.setup.max_items - self.queue.items.len())
			.map(|items| Step::Wave { side, items })
			.collect();
		for (item, live) in self.queue.items.iter().enumerate() {
			match live.phase {
				Phase::Waiting => {
					steps.push(Step::Dispatch { side, item });
					if !live.input_tainted {
						steps.push(Step::TaintInput { side, item });
					}
				}
				Phase::Running => {
					steps.extend(
						[End::Deliver, End::Settle, End::Fail, End::Return]
							.map(|end| Step::Finish { side, item, end }),
					)
				}
				Phase::Done => {
					steps.push(Step::Deliver { side, item });
					if !live.output_tainted {
						steps.push(Step::TaintOutput { side, item });
					}
				}
				Phase::Failed | Phase::Cancelled => {}
			}
			if live.input_tainted {
				steps.push(Step::ClearInput { side, item });
			}
			if live.attempt > 0 {
				steps.push(Step::LateFinish { side, item });
			}
		}
		if self.queue.held() {
			steps.extend([false, true].map(|person| Step::Resume { side, person }));
		}
		let Some(gate) = &self.gate else {
			steps.push(Step::Activate { side });
			return steps;
		};
		steps.extend((0..=2).map(|threshold| Step::Reconfigure {
			side,
			threshold,
			fresh: true,
		}));
		steps.push(Step::Reconfigure {
			side,
			threshold: 1,
			fresh: false,
		});
		steps.extend(
			self.queue
				.waiting()
				.into_iter()
				.map(|item| Step::NameVerifier { side, item }),
		);
		if self.holds(gate.checking) {
			steps.extend(
				[
					Finding::Readable,
					Finding::WrongContent,
					Finding::WrongReader,
					Finding::Missing,
					Finding::Unverifiable,
				]
				.map(|finding| Step::Conclude { side, finding }),
			);
		}
		// The host waits for the item that reads the sample.
		if !self.busy_helper() {
			steps.push(Step::StartCheck { side });
		}
		steps.push(Step::LateConclude { side });
		steps.push(Step::RevokeConsumer { side });
		let operate = |by, authority, fresh, exit| Step::Operate {
			side,
			by,
			authority,
			fresh,
			exit,
		};
		for by in [
			GateOperatorKind::Person,
			GateOperatorKind::Conductor,
			GateOperatorKind::Participant,
		] {
			steps.extend(
				[Exit::Retry, Exit::Waive, Exit::Close].map(|exit| operate(by, true, true, exit)),
			);
		}
		steps.push(operate(GateOperatorKind::Person, false, true, Exit::Waive));
		steps.push(operate(GateOperatorKind::Person, true, false, Exit::Waive));
		steps.push(operate(GateOperatorKind::Person, true, false, Exit::Retry));
		steps
	}

	fn fingerprint(&self, now: i64, hasher: &mut impl Hasher) {
		let queue = &self.queue;
		for item in &queue.items {
			(
				item.phase,
				item.returned,
				item.retried,
				item.input_tainted,
				item.version > 0,
				item.output_tainted,
			)
				.hash(hasher);
		}
		(
			queue.closed,
			queue.consecutive,
			queue.succeeded,
			&queue.unsettled,
			&queue.hold,
			queue.conductor_resumes,
		)
			.hash(hasher);
		let Some(gate) = &self.gate else {
			return;
		};
		(
			gate.threshold,
			gate.pilot,
			gate.helper,
			gate.lost,
			gate.conductor_retries,
			gate.doubt_since.map(|since| (now - since).min(DEADLINE)),
			gate.stopped,
		)
			.hash(hasher);
		(
			self.holds(gate.checking),
			self.holds(gate.unreadable),
			self.proven(gate),
			self.waived(gate),
		)
			.hash(hasher);
	}
}

impl Gate {
	fn new(threshold: u32) -> Self {
		Self {
			threshold,
			generation: 1,
			revocations: 0,
			checks: 0,
			conductor_retries: 0,
			pilot: None,
			helper: None,
			lost: 0,
			doubt_since: None,
			checking: None,
			unreadable: None,
			proof: None,
			waiver: None,
			stopped: None,
		}
	}

	fn drop_pilot(&mut self) {
		self.pilot = None;
		self.helper = None;
	}

	fn lose_pilot(&mut self) {
		self.drop_pilot();
		self.lost += 1;
	}

	fn begin_round(&mut self) {
		self.drop_pilot();
		self.lost = 0;
		self.doubt_since = None;
		self.checking = None;
		self.unreadable = None;
		self.proof = None;
		self.waiver = None;
		self.stopped = None;
	}
}

/// All queues of one Root Thread, or of several, with one clock.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reference {
	pub setups: Vec<Setup>,
	sides: Vec<Expected>,
	now: i64,
	/// Whether the last step was accepted.
	pub accepted: bool,
}

impl Step {
	pub fn side(&self) -> Option<usize> {
		match *self {
			Self::Advance { .. } => None,
			Self::Wave { side, .. }
			| Self::Activate { side }
			| Self::Reconfigure { side, .. }
			| Self::Dispatch { side, .. }
			| Self::Finish { side, .. }
			| Self::LateFinish { side, .. }
			| Self::Deliver { side, .. }
			| Self::TaintInput { side, .. }
			| Self::ClearInput { side, .. }
			| Self::TaintOutput { side, .. }
			| Self::NameVerifier { side, .. }
			| Self::StartCheck { side }
			| Self::Conclude { side, .. }
			| Self::LateConclude { side }
			| Self::ForeignConclude { side }
			| Self::RevokeConsumer { side }
			| Self::Resume { side, .. }
			| Self::Operate { side, .. } => Some(side),
		}
	}
}

impl Reference {
	pub fn new(setups: Vec<Setup>) -> Self {
		Self {
			sides: setups.iter().copied().map(Expected::new).collect(),
			setups,
			now: 0,
			accepted: true,
		}
	}

	pub fn step(&mut self, step: Step) -> bool {
		if let Step::Advance { secs } = step {
			self.now += secs;
		}
		let accepted = match step.side() {
			Some(side) => self.sides[side].step(step, self.now),
			None => true,
		};
		if accepted {
			for side in &mut self.sides {
				side.hand_over(self.now);
			}
		}
		self.accepted = accepted;
		accepted
	}

	pub fn steps(&self) -> Vec<Step> {
		let mut steps = vec![Step::Advance { secs: 1 }, Step::Advance { secs: DEADLINE }];
		for (side, expected) in self.sides.iter().enumerate() {
			steps.extend(expected.steps(side));
			if self.sides.len() == 2 && expected.gate.is_some() && !expected.queue.closed {
				steps.push(Step::ForeignConclude { side });
			}
		}
		steps
	}

	pub fn view(&self, side: usize) -> View {
		self.sides[side].view()
	}

	/// Seconds left until the deadline of `side`, while one is set.
	pub fn until_deadline(&self, side: usize) -> Option<i64> {
		let since = self.sides[side].gate.as_ref()?.doubt_since?;
		Some(DEADLINE - (self.now - since))
	}

	/// Hash what future answers depend on. Counters that only have to differ
	/// from earlier values stay out, so equal situations count as one state.
	pub fn fingerprint(&self, hasher: &mut impl Hasher) {
		for side in &self.sides {
			side.fingerprint(self.now, hasher);
		}
	}
}
