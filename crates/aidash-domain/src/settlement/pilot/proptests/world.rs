//! The gate under test, driven the way a queue host drives it: change the
//! queue, tell the gate, journal its events. Every admission is audited against
//! facts the host keeps itself, not against the gate's own state.

use super::{
	queue::{End, Phase, Queue},
	reference::{DEADLINE, Exit, Finding, Setup, Step},
	view::{Check, ItemView, Marks, Reset, Verdict, View, ensure},
};
use crate::settlement::{
	AttemptEnd, AttemptId, CheckFinding, DeliverableId, GateOperator, GateOperatorKind,
	NonEmptyReason, PilotBinding, PilotCheck, PilotClearance, PilotClearanceBasis, PilotDelivery,
	PilotEndpoints, PilotExit, PilotGate, PilotGateConfig, PilotGateEvent, PilotGateInput,
	PilotRoute, ProofSource, QueueAdmissionDecision, QueueConditions, QueueId, Sha256Digest,
	UnverifiableReason, VerificationAuthority,
};
use chrono::{DateTime, Utc};
use uuid::Uuid;

pub const CONSUMER: &str = "collector";
const START: i64 = 1_800_000_000;

pub fn at(now: i64) -> DateTime<Utc> {
	DateTime::from_timestamp(START + now, 0).expect("a time in range")
}

pub fn reason(text: &str) -> NonEmptyReason {
	NonEmptyReason::parse(text).expect("a reason")
}

pub fn item_id(item: usize) -> String {
	format!("item-{item:04}")
}

/// Both queues share their tenant and name and differ only in the Root Thread.
pub fn queue_id(side: usize) -> QueueId {
	QueueId::new("tenant", Uuid::from_u128(1 + side as u128), "ocr").expect("a queue ID")
}

pub fn endpoints(revision: u64) -> PilotEndpoints {
	PilotEndpoints::new("reader", CONSUMER, format!("tools-{revision}"), "results")
		.expect("complete endpoints")
}

fn number(kind: u128, side: usize, item: usize, attempt: u32) -> u128 {
	(kind << 96) | ((side as u128) << 80) | ((item as u128) << 32) | u128::from(attempt)
}

fn digest(number: u128) -> Sha256Digest {
	Sha256Digest::parse(&format!("{number:064x}")).expect("a digest")
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Side {
	id: usize,
	setup: Setup,
	pub queue: Queue,
	pub gate: PilotGate,
	/// Left out where only the current state matters, because it only grows.
	journal: Option<Vec<PilotGateEvent>>,
	/// The latest check that no longer counts.
	pub spent: Option<PilotCheck>,
	waves: u32,
	threshold: u32,
	generation: u64,
	revocations: u32,
	/// The item, binding and authority the last proof was given for.
	proof: Option<(usize, PilotBinding, u32)>,
	waiver: Option<(u64, u32)>,
	/// Lose the event that names the next sample after a failed one.
	pub forget_rotation: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct World {
	pub sides: Vec<Side>,
	pub now: i64,
}

impl Side {
	fn new(id: usize, setup: Setup) -> Self {
		Self {
			id,
			setup,
			queue: Queue::new(setup.slots, setup.breaker_threshold),
			gate: PilotGate::new(queue_id(id)),
			journal: Some(Vec::new()),
			spent: None,
			waves: 0,
			threshold: setup.threshold,
			generation: 0,
			revocations: 0,
			proof: None,
			waiver: None,
			forget_rotation: false,
		}
	}

	fn config(&self) -> PilotGateConfig {
		PilotGateConfig {
			bulk_threshold: self.threshold,
			max_repair_attempts: self.setup.max_repairs,
			unverifiable_deadline_secs: DEADLINE,
		}
	}

	fn attempt(&self, item: usize) -> AttemptId {
		AttemptId::from_uuid(Uuid::from_u128(number(
			1,
			self.id,
			item,
			self.queue.items[item].attempt,
		)))
	}

	fn delivery(&self, item: usize) -> PilotDelivery {
		let live = &self.queue.items[item];
		let deliverable = number(2, self.id, item, live.attempt);
		PilotDelivery {
			item_id: item_id(item),
			attempt_id: self.attempt(item),
			deliverable_id: DeliverableId::from_uuid(Uuid::from_u128(deliverable)),
			delivery_version: live.version,
			digest: digest(deliverable + (u128::from(live.version) << 16)),
		}
	}

	/// What a proof for `item` has to name now, if it may count at all.
	fn live_binding(&self, item: usize) -> Option<PilotBinding> {
		let live = &self.queue.items[item];
		(live.phase == Phase::Done && live.version > 0 && !live.output_tainted).then(|| {
			PilotBinding {
				route: PilotRoute {
					queue: queue_id(self.id),
					endpoints: endpoints(self.generation),
					config_generation: self.generation,
				},
				delivery: self.delivery(item),
			}
		})
	}

	fn proven(&self) -> bool {
		self.proof
			.as_ref()
			.is_some_and(|(item, binding, revocations)| {
				*revocations == self.revocations
					&& self.live_binding(*item).as_ref() == Some(binding)
			})
	}

	fn waived(&self) -> bool {
		self.waiver == Some((self.generation, self.queue.reopenings))
	}

	fn waiting_ids(&self) -> Vec<String> {
		self.queue.waiting().into_iter().map(item_id).collect()
	}

	fn conditions(&self, item: usize) -> QueueConditions {
		QueueConditions {
			closed: self.queue.closed,
			breaker_held: self.queue.held(),
			item_tainted: self.queue.items[item].input_tainted,
		}
	}

	pub fn admission(&self, item: usize, now: i64) -> QueueAdmissionDecision {
		self.gate
			.admission(&item_id(item), self.conditions(item), at(now))
	}

	fn marks(&self) -> Marks {
		Marks {
			check_sequence: self.gate.check_sequence().unwrap_or(0),
			config_generation: self.gate.config_generation().unwrap_or(0),
			epoch: self.gate.epoch().unwrap_or(0),
			repair_attempts_used: self.gate.repair_attempts_used().unwrap_or(0),
			window: self.window(),
		}
	}

	fn window(&self) -> Option<(i64, i64)> {
		self.gate.unverifiable_window().map(|window| {
			(
				window.first_observed_at.timestamp() - START,
				window.deadline_at.timestamp() - START,
			)
		})
	}

	/// Send one input and journal what the gate decides. Returns whether the
	/// gate accepted it.
	fn send(&mut self, input: &PilotGateInput, now: i64) -> Result<bool, String> {
		let waiting = self.waiting_ids();
		let Ok(mut events) = self.gate.decide(input, &waiting, at(now)) else {
			return Ok(false);
		};
		if self.forget_rotation
			&& events
				.iter()
				.any(|event| matches!(event, PilotGateEvent::SampleFailed { .. }))
		{
			events.retain(|event| !matches!(event, PilotGateEvent::SampleDesignated { .. }));
		}
		let before = self.marks();
		let running = self.gate.pending_check().cloned();
		let mut reset = Reset::Nothing;
		for event in &events {
			match event {
				PilotGateEvent::Reconfigured { .. }
				| PilotGateEvent::RetryGranted
				| PilotGateEvent::WaiverGranted { .. } => reset = Reset::Round,
				PilotGateEvent::ClearanceGranted(_) if reset == Reset::Nothing => {
					reset = Reset::Deadline;
				}
				_ => {}
			}
			self.gate.apply(event).map_err(|error| error.to_string())?;
		}
		if let Some(journal) = &mut self.journal {
			journal.append(&mut events);
		}
		if running.is_some() && self.gate.pending_check() != running.as_ref() {
			self.spent = running;
		}
		before.check_successor(&self.marks(), reset)?;
		if !self.forget_rotation {
			self.repeat(input, &waiting, now)?;
		}
		Ok(true)
	}

	/// P10: the same input once more changes nothing.
	fn repeat(&self, input: &PilotGateInput, waiting: &[String], now: i64) -> Check {
		let mut again = self.gate.clone();
		for event in again.decide(input, waiting, at(now)).unwrap_or_default() {
			again.apply(&event).map_err(|error| error.to_string())?;
		}
		ensure(again == self.gate, || {
			format!("P10: repeating {input:?} changed the gate")
		})
	}

	/// P10: a result that belongs to another check, attempt or queue has no
	/// effect, whatever it reports.
	fn ignores(&self, input: &PilotGateInput, now: i64) -> Check {
		match self.gate.decide(input, &self.waiting_ids(), at(now)) {
			Ok(events) => ensure(events.is_empty(), || {
				format!("P5/P10: stale {input:?} caused {events:?}")
			}),
			Err(_) => Ok(()),
		}
	}

	/// The input must be accepted, because it only reports what happened.
	fn report(&mut self, input: &PilotGateInput, now: i64) -> Check {
		let accepted = self.send(input, now)?;
		ensure(accepted, || {
			format!("the gate refused the report {input:?}")
		})
	}

	/// Change the queue and ask the gate. A refusal takes the change back.
	fn propose(
		&mut self,
		change: impl FnOnce(&mut Queue),
		input: &PilotGateInput,
		now: i64,
	) -> Result<bool, String> {
		let before = self.queue.clone();
		change(&mut self.queue);
		let accepted = self.send(input, now)?;
		if !accepted {
			self.queue = before;
		}
		Ok(accepted)
	}

	fn deliver(&mut self, item: usize, now: i64) -> Check {
		self.queue.items[item].version += 1;
		let delivery = self.delivery(item);
		self.report(&PilotGateInput::DeliveryRecorded(delivery), now)
	}

	/// P1, P2, P4 and P5: judge a clearance by the host's own facts.
	fn audit(&self, item: usize, clearance: &PilotClearance) -> Check {
		let submitted = self.queue.items.len();
		ensure(
			*clearance.queue() == queue_id(self.id)
				&& clearance.item_id() == item_id(item)
				&& clearance.cumulative_submitted_items() as usize == submitted
				&& clearance.config_generation() == self.gate.config_generation(),
			|| format!("the clearance describes something else: {clearance:?}"),
		)?;
		let justified = match clearance.basis() {
			PilotClearanceBasis::BeforeActivation => !self.gate.is_active(),
			PilotClearanceBasis::PilotPath => {
				let id = item_id(item);
				[self.gate.sample_item(), self.gate.verifier_item()].contains(&Some(id.as_str()))
			}
			PilotClearanceBasis::WithinCumulativeThreshold { threshold } => {
				*threshold == self.threshold && submitted <= self.threshold as usize
			}
			PilotClearanceBasis::Verified(receipt) => {
				self.proven()
					&& self
						.proof
						.as_ref()
						.is_some_and(|(_, binding, _)| binding == receipt.binding())
			}
			PilotClearanceBasis::Waived { .. } => self.waived(),
		};
		ensure(justified, || {
			format!("P1/P4/P5: unjustified clearance {clearance:?} in {self:?}")
		})
	}

	fn finding(&self, check: &PilotCheck, finding: Finding) -> CheckFinding {
		let expected = check
			.delivery
			.as_ref()
			.map_or_else(|| digest(0), |delivery| delivery.digest.clone());
		let role = |role: &str| VerificationAuthority::IntendedConsumerRole { role: role.into() };
		match finding {
			Finding::Readable => CheckFinding::Read {
				observed: expected,
				authority: role(CONSUMER),
				source: ProofSource::Accepted {
					delivery: uuid::Uuid::nil(),
				},
				space_base: None,
			},
			Finding::WrongContent => CheckFinding::Read {
				observed: digest(u128::MAX),
				authority: role(CONSUMER),
				source: ProofSource::Accepted {
					delivery: uuid::Uuid::nil(),
				},
				space_base: None,
			},
			Finding::WrongReader => CheckFinding::Read {
				observed: expected,
				authority: role("reader"),
				source: ProofSource::Accepted {
					delivery: uuid::Uuid::nil(),
				},
				space_base: None,
			},
			Finding::Missing => CheckFinding::Missing {
				reason: reason("The result file does not exist."),
			},
			Finding::Unverifiable => CheckFinding::Unverifiable {
				reason: UnverifiableReason::VerifierLost,
			},
		}
	}

	fn readable(&self, check: PilotCheck) -> PilotGateInput {
		let finding = self.finding(&check, Finding::Readable);
		PilotGateInput::ConcludeCheck {
			check: Box::new(check),
			finding,
		}
	}

	fn finish(&mut self, item: usize, end: End, now: i64) -> Check {
		let attempt_id = self.attempt(item);
		let reopened = self.queue.finish(item, end);
		let input = PilotGateInput::AttemptEnded {
			item_id: item_id(item),
			attempt_id,
			end: match end {
				End::Deliver | End::Settle => AttemptEnd::Succeeded,
				End::Fail => AttemptEnd::Failed {
					reason: reason("The attempt failed."),
				},
				End::Return => AttemptEnd::Returned,
			},
		};
		self.report(&input, now)?;
		if end == End::Deliver {
			self.deliver(item, now)?;
		}
		if reopened {
			self.report(&PilotGateInput::AttemptsReopened, now)?;
		}
		Ok(())
	}

	fn conclude(&mut self, finding: Finding, now: i64) -> Result<bool, String> {
		let Some(check) = self.gate.pending_check().cloned() else {
			return Ok(false);
		};
		let input = PilotGateInput::ConcludeCheck {
			finding: self.finding(&check, finding),
			check: Box::new(check),
		};
		let sample = (0..self.queue.items.len())
			.find(|&item| self.gate.sample_item() == Some(item_id(item).as_str()));
		let accepted = self.send(&input, now)?;
		if accepted && finding == Finding::Readable {
			let sample = sample.ok_or("a check without a sample was accepted")?;
			let binding = self
				.live_binding(sample)
				.ok_or("a sample without a countable result was accepted")?;
			self.proof = Some((sample, binding, self.revocations));
		}
		Ok(accepted)
	}

	fn operate(
		&mut self,
		operator: GateOperator,
		fresh: bool,
		exit: Exit,
		now: i64,
	) -> Result<bool, String> {
		let epoch = self.gate.epoch().unwrap_or(0);
		let input = PilotGateInput::Operator {
			epoch: if fresh {
				epoch
			} else {
				epoch.saturating_sub(1)
			},
			operator,
			exit: match exit {
				Exit::Retry => PilotExit::Retry,
				Exit::Waive => PilotExit::Waive {
					reason: reason("The operator accepts the risk."),
				},
				Exit::Close => PilotExit::Close,
			},
		};
		let accepted = self.propose(
			|queue| match exit {
				Exit::Retry => queue.retry_failures(),
				Exit::Waive => {}
				Exit::Close => queue.close(),
			},
			&input,
			now,
		)?;
		if accepted && exit != Exit::Close {
			self.proof = None;
			self.waiver = (exit == Exit::Waive).then_some((self.generation, self.queue.reopenings));
		}
		Ok(accepted)
	}

	fn step(&mut self, step: Step, now: i64) -> Result<bool, String> {
		match step {
			Step::Wave { items, .. } => {
				self.queue.accept(items);
				self.waves += 1;
				let input = PilotGateInput::WaveAccepted {
					wave: format!("wave-{}", self.waves),
					items: u32::try_from(items).map_err(|error| error.to_string())?,
				};
				self.report(&input, now)?;
			}
			Step::Activate { .. } => {
				let input = PilotGateInput::Activate {
					config: self.config(),
					endpoints: endpoints(1),
				};
				self.report(&input, now)?;
				self.generation = 1;
			}
			Step::Reconfigure {
				threshold, fresh, ..
			} => {
				let input = PilotGateInput::Reconfigure {
					expected_generation: if fresh {
						self.generation
					} else {
						self.generation - 1
					},
					config: PilotGateConfig {
						bulk_threshold: threshold,
						..self.config()
					},
					endpoints: endpoints(self.generation + 1),
				};
				if !self.send(&input, now)? {
					return Ok(false);
				}
				self.threshold = threshold;
				self.generation += 1;
			}
			Step::Dispatch { item, .. } => {
				if self.queue.items[item].phase != Phase::Waiting {
					return Ok(false);
				}
				let QueueAdmissionDecision::Admit(clearance) = self.admission(item, now) else {
					return Ok(false);
				};
				self.audit(item, &clearance)?;
				if !self.queue.slot_free() {
					return Ok(false);
				}
				self.queue.start(item);
				let input = PilotGateInput::AttemptStarted {
					item_id: item_id(item),
					attempt_id: self.attempt(item),
				};
				self.report(&input, now)?;
			}
			Step::Finish { item, end, .. } => self.finish(item, end, now)?,
			Step::LateFinish { item, .. } => {
				let earlier = self.queue.items[item].attempt - 1;
				let input = PilotGateInput::AttemptEnded {
					item_id: item_id(item),
					attempt_id: AttemptId::from_uuid(Uuid::from_u128(number(
						1, self.id, item, earlier,
					))),
					end: AttemptEnd::Failed {
						reason: reason("A late failure."),
					},
				};
				self.ignores(&input, now)?;
				return Ok(false);
			}
			Step::Deliver { item, .. } => self.deliver(item, now)?,
			Step::TaintInput { item, .. } => {
				self.queue.items[item].input_tainted = true;
				self.report(&PilotGateInput::QueueChanged, now)?;
			}
			Step::ClearInput { item, .. } => {
				self.queue.items[item].input_tainted = false;
				self.report(&PilotGateInput::QueueChanged, now)?;
			}
			Step::TaintOutput { item, .. } => {
				self.queue.items[item].output_tainted = true;
				let id = self.delivery(item).deliverable_id;
				self.report(&PilotGateInput::DeliverableTainted(id), now)?;
			}
			Step::NameVerifier { item, .. } => {
				let input = PilotGateInput::DesignateVerifier {
					item_id: item_id(item),
				};
				return self.send(&input, now);
			}
			Step::StartCheck { .. } => return self.send(&PilotGateInput::StartCheck, now),
			Step::Conclude { finding, .. } => return self.conclude(finding, now),
			Step::LateConclude { .. } => {
				if let Some(check) = self.spent.clone() {
					self.ignores(&self.readable(check), now)?;
				}
				return Ok(false);
			}
			Step::RevokeConsumer { .. } => {
				// Either way the consumer can no longer read what it read.
				let input = if self.revocations.is_multiple_of(2) {
					PilotGateInput::ConsumerAuthorityRevoked
				} else {
					PilotGateInput::DeliveryChanged
				};
				self.report(&input, now)?;
				self.revocations += 1;
			}
			Step::Resume { person, .. } => {
				if !self.queue.resume(person) {
					return Ok(false);
				}
				self.report(&PilotGateInput::AttemptsReopened, now)?;
			}
			Step::Operate {
				by,
				authority,
				fresh,
				exit,
				..
			} => {
				let operator = GateOperator {
					kind: by,
					subject: "operator".into(),
					authority_current: authority,
				};
				return self.operate(operator, fresh, exit, now);
			}
			Step::ForeignConclude { .. } | Step::Advance { .. } => {
				return Err("the world handles this step itself".into());
			}
		}
		Ok(true)
	}

	fn verdict(&self, item: usize, now: i64) -> Result<Verdict, String> {
		Ok(match self.admission(item, now) {
			QueueAdmissionDecision::Admit(clearance) => {
				self.audit(item, &clearance)?;
				Verdict::Go
			}
			QueueAdmissionDecision::QueueClosed => Verdict::Closed,
			QueueAdmissionDecision::HeldByBreaker => Verdict::Breaker,
			QueueAdmissionDecision::HeldByTaint => Verdict::Taint,
			QueueAdmissionDecision::HoldWaitingForPilot {
				wake_conductor_on_pilot_end,
			} => {
				ensure(wake_conductor_on_pilot_end, || {
					"the end of the pilot would wake nobody".into()
				})?;
				Verdict::AwaitPilot
			}
			QueueAdmissionDecision::HoldForPilotRepair {
				attempt,
				max_attempts,
			} => {
				ensure(max_attempts == self.setup.max_repairs, || {
					format!("the repair budget reads {max_attempts}")
				})?;
				Verdict::Repairing(attempt)
			}
			QueueAdmissionDecision::HoldUnverifiable { deadline_at, .. } => {
				ensure(
					Some(deadline_at.timestamp() - START) == self.window().map(|window| window.1),
					|| format!("the hold names another deadline: {deadline_at}"),
				)?;
				Verdict::Unreadable
			}
			QueueAdmissionDecision::RequireIntervention { reason } => Verdict::Operator(reason),
		})
	}
}

impl World {
	pub fn new(setups: &[Setup]) -> Self {
		Self {
			sides: setups
				.iter()
				.copied()
				.enumerate()
				.map(|(id, setup)| Side::new(id, setup))
				.collect(),
			now: 0,
		}
	}

	pub fn without_journal(mut self) -> Self {
		for side in &mut self.sides {
			side.journal = None;
		}
		self
	}

	/// Apply one step. `Err` means that the gate broke an invariant.
	pub fn step(&mut self, step: Step) -> Result<bool, String> {
		match step {
			Step::Advance { secs } => {
				self.now += secs;
				for side in &mut self.sides {
					side.send(&PilotGateInput::QueueChanged, self.now)?;
				}
				Ok(true)
			}
			Step::ForeignConclude { side } => {
				if let Some(check) = self.sides[1 - side].gate.pending_check().cloned() {
					let side = &self.sides[side];
					side.ignores(&side.readable(check), self.now)?;
				}
				Ok(false)
			}
			_ => {
				let side = step.side().ok_or("a step without a queue")?;
				self.sides[side].step(step, self.now)
			}
		}
	}

	pub fn view(&self, side: usize) -> Result<View, String> {
		let host = &self.sides[side];
		let items = host
			.queue
			.items
			.iter()
			.enumerate()
			.map(|(item, live)| -> Result<ItemView, String> {
				Ok(ItemView {
					phase: live.phase,
					input_tainted: live.input_tainted,
					verdict: if live.phase == Phase::Waiting {
						host.verdict(item, self.now)?
					} else {
						Verdict::NotWaiting
					},
				})
			})
			.collect::<Result<Vec<_>, String>>()?;
		let position = |id: Option<&str>| {
			id.and_then(|id| (0..host.queue.items.len()).find(|&item| item_id(item) == id))
		};
		let waiting = host.waiting_ids();
		Ok(View {
			active: host.gate.is_active(),
			closed: host.queue.closed,
			held: host.queue.held(),
			threshold: host.threshold,
			items,
			sample: position(host.gate.sample_item()),
			verifier: position(host.gate.verifier_item()),
			checking: host.gate.pending_check().is_some(),
			cleared: host.proven() || host.waived(),
			repair_attempts_used: host.gate.repair_attempts_used().unwrap_or(0),
			check_sequence: host.gate.check_sequence().unwrap_or(0),
			window: host.window(),
			pick: position(
				host.gate
					.next_admitted(&waiting, host.queue.held(), at(self.now)),
			),
		})
	}

	/// P9: the journal alone rebuilds the gate, also after a round trip through
	/// JSON, and events from before the activation rebuild one without a gate.
	pub fn check_replay(&self, side: usize) -> Check {
		let host = &self.sides[side];
		let journal = host.journal.as_ref().ok_or("this world keeps no journal")?;
		let stored = serde_json::to_string(journal).map_err(|error| error.to_string())?;
		let journal: Vec<PilotGateEvent> =
			serde_json::from_str(&stored).map_err(|error| error.to_string())?;
		let cold =
			PilotGate::replay(queue_id(side), &journal).map_err(|error| error.to_string())?;
		ensure(cold == host.gate, || {
			format!("P9: replay reached {cold:?} instead of {:?}", host.gate)
		})?;
		let legacy = journal
			.iter()
			.take_while(|event| !matches!(event, PilotGateEvent::PilotGateActivated { .. }));
		let old = PilotGate::replay(queue_id(side), legacy).map_err(|error| error.to_string())?;
		let bulk = old.admission("legacy", QueueConditions::default(), at(self.now));
		ensure(
			old.is_closed()
				|| matches!(
					&bulk,
					QueueAdmissionDecision::Admit(clearance)
						if *clearance.basis() == PilotClearanceBasis::BeforeActivation
				),
			|| format!("P9: a queue from before the gate is held: {bulk:?}"),
		)
	}
}

/// How the outside behaves from now on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ending {
	/// Attempts succeed, results are readable and operators act.
	Healthy,
	/// Every sample's result is missing. No operator acts.
	Unrepairable,
	/// No sample can ever be read. No operator acts.
	Unreadable,
	/// Every attempt fails. No operator acts.
	AttemptsFail,
}

/// P8: with a fair host the queue comes to rest in finitely many steps. Healthy
/// queues finish every item. Otherwise each item still waiting has an operator.
pub fn drain(mut world: World, side: usize, ending: Ending) -> Check {
	let bound = 60 * (world.sides[side].queue.items.len() + 1);
	for _ in 0..bound {
		let view = world.view(side)?;
		view.check()?;
		let Some(step) = fair_step(&world.sides[side], &view, side, ending) else {
			let rested = view.items.iter().all(|item| match item.phase {
				Phase::Running => false,
				Phase::Waiting => {
					ending != Ending::Healthy
						&& matches!(item.verdict, Verdict::Breaker | Verdict::Operator(_))
				}
				Phase::Done | Phase::Failed | Phase::Cancelled => true,
			});
			return ensure(rested, || {
				format!("P8: {ending:?} stops with work left: {view:?}")
			});
		};
		let accepted = world.step(step)?;
		ensure(accepted, || {
			format!("P8: {ending:?} cannot take {step:?} in {view:?}")
		})?;
	}
	Err(format!("P8: {ending:?} never comes to rest"))
}

fn fair_step(host: &Side, view: &View, side: usize, ending: Ending) -> Option<Step> {
	let first = |found: &dyn Fn(&ItemView) -> bool| view.items.iter().position(found);
	if let Some(item) = first(&|item| item.phase == Phase::Running) {
		let end = match ending {
			Ending::AttemptsFail => End::Fail,
			_ => End::Deliver,
		};
		return Some(Step::Finish { side, item, end });
	}
	if let Some(item) = first(&|item| item.phase == Phase::Waiting && item.input_tainted) {
		return Some(Step::ClearInput { side, item });
	}
	if let Some(item) = view.pick {
		return Some(Step::Dispatch { side, item });
	}
	let waiting = first(&|item| item.phase == Phase::Waiting)?;
	let person = |exit| Step::Operate {
		side,
		by: GateOperatorKind::Person,
		authority: true,
		fresh: true,
		exit,
	};
	match view.items[waiting].verdict {
		Verdict::Breaker => {
			(ending == Ending::Healthy).then_some(Step::Resume { side, person: true })
		}
		Verdict::Operator(_) => (ending == Ending::Healthy).then(|| person(Exit::Retry)),
		Verdict::Unreadable if ending == Ending::Unreadable && !view.checking => {
			Some(Step::Advance { secs: 1 })
		}
		Verdict::AwaitPilot | Verdict::Repairing(_) | Verdict::Unreadable => {
			let sample = view.sample?;
			if host.queue.items[sample].version == 0 && ending != Ending::Unrepairable {
				return Some(Step::Deliver { side, item: sample });
			}
			Some(if view.checking {
				Step::Conclude {
					side,
					finding: match ending {
						Ending::Healthy | Ending::AttemptsFail => Finding::Readable,
						Ending::Unrepairable => Finding::Missing,
						Ending::Unreadable => Finding::Unverifiable,
					},
				}
			} else {
				Step::StartCheck { side }
			})
		}
		Verdict::Go | Verdict::Taint | Verdict::Closed | Verdict::NotWaiting => None,
	}
}
