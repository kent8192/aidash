//! The queue around the gate, reduced to what ADR 0244 says about items, slots
//! and the Breaker Hold. The harness and the reference model each run their own
//! copy: the gate is under test here, not the queue.

use std::collections::BTreeSet;

/// ADR 0244: the Conductor may end two Breaker Holds, then a person decides.
const CONDUCTOR_RESUMES: u32 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Phase {
	Waiting,
	Running,
	Done,
	Failed,
	Cancelled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum End {
	/// Succeeds and its result is delivered at once.
	Deliver,
	/// Succeeds, but the delivery is not recorded yet.
	Settle,
	Fail,
	/// Gives its slot back and later goes on as the same attempt.
	Return,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Item {
	pub phase: Phase,
	pub attempt: u32,
	pub returned: bool,
	pub retried: bool,
	pub input_tainted: bool,
	/// Zero while nothing is delivered.
	pub version: u64,
	pub output_tainted: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Queue {
	pub items: Vec<Item>,
	pub slots: usize,
	pub closed: bool,
	pub breaker_threshold: u32,
	pub consecutive: u32,
	pub succeeded: bool,
	/// Failures before the first success. They are not final yet.
	pub unsettled: BTreeSet<usize>,
	/// The failed items of an open Breaker Hold.
	pub hold: Option<BTreeSet<usize>>,
	pub conductor_resumes: u32,
	/// How often failed items were reopened.
	pub reopenings: u32,
}

impl Queue {
	pub fn new(slots: usize, breaker_threshold: u32) -> Self {
		Self {
			items: Vec::new(),
			slots,
			closed: false,
			breaker_threshold,
			consecutive: 0,
			succeeded: false,
			unsettled: BTreeSet::new(),
			hold: None,
			conductor_resumes: 0,
			reopenings: 0,
		}
	}

	pub fn accept(&mut self, items: usize) {
		self.items.extend((0..items).map(|_| Item {
			phase: Phase::Waiting,
			attempt: 0,
			returned: false,
			retried: false,
			input_tainted: false,
			version: 0,
			output_tainted: false,
		}));
	}

	pub fn held(&self) -> bool {
		self.hold.is_some()
	}

	/// Items that wait for nothing of their own, retried items first.
	pub fn waiting(&self) -> Vec<usize> {
		let mut waiting: Vec<usize> = (0..self.items.len())
			.filter(|&item| {
				self.items[item].phase == Phase::Waiting && !self.items[item].input_tainted
			})
			.collect();
		waiting.sort_by_key(|&item| (!self.items[item].retried, item));
		waiting
	}

	pub fn slot_free(&self) -> bool {
		self.items
			.iter()
			.filter(|item| item.phase == Phase::Running)
			.count() < self.slots
	}

	pub fn start(&mut self, item: usize) {
		let item = &mut self.items[item];
		if !item.returned {
			item.attempt += 1;
			item.version = 0;
			item.output_tainted = false;
		}
		item.returned = false;
		item.phase = Phase::Running;
	}

	/// End an attempt. Returns whether a success ended the Breaker Hold and
	/// reopened its failed items.
	pub fn finish(&mut self, item: usize, end: End) -> bool {
		match end {
			End::Deliver | End::Settle => {
				self.items[item].phase = Phase::Done;
				self.consecutive = 0;
				self.succeeded = true;
				self.unsettled.clear();
				match self.hold.take() {
					Some(failed) => {
						self.reopen(&failed);
						true
					}
					None => false,
				}
			}
			End::Fail => {
				self.items[item].phase = Phase::Failed;
				self.items[item].retried = false;
				if let Some(failed) = &mut self.hold {
					failed.insert(item);
					return false;
				}
				self.consecutive += 1;
				if !self.succeeded {
					self.unsettled.insert(item);
					if self.consecutive >= self.breaker_threshold {
						self.hold = Some(std::mem::take(&mut self.unsettled));
					}
				}
				false
			}
			End::Return => {
				self.items[item].phase = Phase::Waiting;
				self.items[item].returned = true;
				false
			}
		}
	}

	/// End the Breaker Hold by decision. Returns whether that was possible.
	pub fn resume(&mut self, person: bool) -> bool {
		if self.hold.is_none() || (!person && self.conductor_resumes >= CONDUCTOR_RESUMES) {
			return false;
		}
		if !person {
			self.conductor_resumes += 1;
		}
		self.consecutive = 0;
		let failed = self.hold.take().unwrap_or_default();
		self.reopen(&failed);
		true
	}

	/// Reopen the failures that are not final. The Breaker keeps its count, so a
	/// retry of the gate is no way around a Breaker Hold.
	pub fn retry_failures(&mut self) {
		let failed = std::mem::take(&mut self.unsettled);
		if !failed.is_empty() {
			self.reopen(&failed);
		}
	}

	pub fn close(&mut self) {
		self.closed = true;
		for item in &mut self.items {
			if matches!(item.phase, Phase::Waiting | Phase::Running) {
				item.phase = Phase::Cancelled;
			}
		}
	}

	fn reopen(&mut self, failed: &BTreeSet<usize>) {
		self.reopenings += 1;
		for &item in failed {
			self.items[item].phase = Phase::Waiting;
			self.items[item].retried = true;
		}
	}
}
