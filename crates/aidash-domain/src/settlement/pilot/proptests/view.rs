//! What a test sees of one queue and its gate, and the invariants every such
//! view must satisfy. The checks read nothing else, so a test can also hand
//! them a broken view and see them refuse it.

use super::queue::Phase;
use crate::settlement::PilotInterventionReason;

pub type Check = Result<(), String>;

pub fn ensure(holds: bool, broken: impl FnOnce() -> String) -> Check {
	if holds { Ok(()) } else { Err(broken()) }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Verdict {
	/// The item does not wait for a slot.
	NotWaiting,
	Go,
	Closed,
	Breaker,
	Taint,
	AwaitPilot,
	Repairing(u32),
	Unreadable,
	Operator(PilotInterventionReason),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ItemView {
	pub phase: Phase,
	pub input_tainted: bool,
	pub verdict: Verdict,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct View {
	pub active: bool,
	pub closed: bool,
	pub held: bool,
	pub threshold: u32,
	pub items: Vec<ItemView>,
	pub sample: Option<usize>,
	pub verifier: Option<usize>,
	/// A verification of the sample is under way.
	pub checking: bool,
	/// A valid proof or waiver exists.
	pub cleared: bool,
	pub repair_attempts_used: u32,
	pub check_sequence: u64,
	/// First unverifiable check and deadline, in seconds.
	pub window: Option<(i64, i64)>,
	/// What the scheduler would start next.
	pub pick: Option<usize>,
}

impl View {
	fn waiting(&self) -> impl Iterator<Item = (usize, &ItemView)> {
		self.items
			.iter()
			.enumerate()
			.filter(|(_, item)| item.phase == Phase::Waiting)
	}

	fn on_pilot_path(&self, item: usize) -> bool {
		self.sample == Some(item) || self.verifier == Some(item)
	}

	/// P1 and P2: above the threshold no bulk item starts without a valid proof
	/// or waiver, however its wave was split.
	pub fn bulk_is_safe(&self) -> Check {
		if !self.active || self.cleared || self.items.len() <= self.threshold as usize {
			return Ok(());
		}
		for (item, view) in self.waiting() {
			ensure(
				view.verdict != Verdict::Go || self.on_pilot_path(item),
				|| format!("P1/P2: bulk item {item} may start without clearance: {self:?}"),
			)?;
		}
		Ok(())
	}

	/// P3: the gate itself never stops the sample or its verifier.
	pub fn pilot_path_is_open(&self) -> Check {
		for (item, view) in self.waiting() {
			let stopped_by_queue = self.closed || self.held || view.input_tainted;
			ensure(
				!self.on_pilot_path(item) || stopped_by_queue || view.verdict == Verdict::Go,
				|| format!("P3: the pilot path of item {item} is blocked: {self:?}"),
			)?;
		}
		Ok(())
	}

	/// P11: during a Breaker Hold nothing starts, whatever the gate says.
	pub fn breaker_comes_first(&self) -> Check {
		if !self.held || self.closed {
			return Ok(());
		}
		for (item, view) in self.waiting() {
			ensure(view.verdict == Verdict::Breaker, || {
				format!("P11: item {item} ignores the Breaker Hold: {self:?}")
			})?;
		}
		Ok(())
	}

	/// P12: the scheduler starts an item exactly when admission lets one start.
	pub fn scheduler_agrees(&self) -> Check {
		match self.pick {
			Some(item) => ensure(self.items[item].verdict == Verdict::Go, || {
				format!("P12: the scheduler picks the refused item {item}: {self:?}")
			}),
			None => ensure(
				self.waiting().all(|(_, view)| view.verdict != Verdict::Go),
				|| format!("P12: the scheduler overlooks an admitted item: {self:?}"),
			),
		}
	}

	/// P7: follow what each waiting item waits for. The chain must end at
	/// somebody who acts without waiting for another item: a running worker, the
	/// host, or an operator. A chain that ends nowhere or returns to an earlier
	/// item is a deadlock.
	pub fn every_wait_has_an_owner(&self) -> Check {
		for (item, _) in self.waiting() {
			self.owner_of(item)?;
		}
		Ok(())
	}

	fn owner_of(&self, start: usize) -> Check {
		let mut seen = vec![start];
		let mut item = start;
		loop {
			let next = match self.items[item].verdict {
				Verdict::Breaker | Verdict::Taint | Verdict::Operator(_) | Verdict::Closed => {
					return Ok(());
				}
				// A free slot is the host's to fill, and a taken one ends with its
				// running worker. Workers never wait for the gate.
				Verdict::Go => return Ok(()),
				Verdict::AwaitPilot | Verdict::Repairing(_) | Verdict::Unreadable => {
					match self.pilot_wait()? {
						Some(next) => next,
						None => return Ok(()),
					}
				}
				Verdict::NotWaiting => {
					return Err(format!("P7: item {item} waits without a reason: {self:?}"));
				}
			};
			ensure(!seen.contains(&next), || {
				format!("P7: waits form a cycle {seen:?} -> {next}: {self:?}")
			})?;
			seen.push(next);
			item = next;
		}
	}

	/// The item the pilot itself waits for, or `None` when a worker or the host
	/// is about to act on it.
	fn pilot_wait(&self) -> Result<Option<usize>, String> {
		let sample = self
			.sample
			.ok_or_else(|| format!("P7: bulk items wait for a pilot that is gone: {self:?}"))?;
		match self.items[sample].phase {
			Phase::Waiting => Ok(Some(sample)),
			Phase::Running => Ok(None),
			Phase::Done => Ok(self
				.verifier
				.filter(|&item| !self.checking && self.items[item].phase == Phase::Waiting)),
			Phase::Failed | Phase::Cancelled => {
				Err(format!("P7: bulk items wait for a dead pilot: {self:?}"))
			}
		}
	}

	pub fn check(&self) -> Check {
		self.bulk_is_safe()?;
		self.pilot_path_is_open()?;
		self.breaker_comes_first()?;
		self.scheduler_agrees()?;
		self.every_wait_has_an_owner()
	}
}

/// The counters of a gate that may only move in one direction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Marks {
	pub check_sequence: u64,
	pub config_generation: u64,
	pub epoch: u64,
	pub repair_attempts_used: u32,
	pub window: Option<(i64, i64)>,
}

/// What an accepted input was allowed to reset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reset {
	Nothing,
	/// A proof ends the search for one, and with it the deadline.
	Deadline,
	/// An operator's decision or a new configuration starts over.
	Round,
}

impl Marks {
	/// P6: counters only rise, and neither the deadline nor the repair budget
	/// starts over because findings alternate.
	pub fn check_successor(&self, after: &Self, reset: Reset) -> Check {
		ensure(
			after.check_sequence >= self.check_sequence
				&& after.config_generation >= self.config_generation
				&& after.epoch >= self.epoch,
			|| format!("P6: a counter went back: {self:?} -> {after:?}"),
		)?;
		ensure(
			reset == Reset::Round || after.repair_attempts_used >= self.repair_attempts_used,
			|| format!("P6: the repair budget was refilled: {self:?} -> {after:?}"),
		)?;
		ensure(
			reset != Reset::Nothing || self.window.is_none() || after.window == self.window,
			|| format!("P6: the deadline moved: {self:?} -> {after:?}"),
		)
	}
}
