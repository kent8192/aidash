//! How many Worker Slots there should be, computed without any Worker (ADR 0287).
//!
//! The always-on server reads what can be done now from the database and publishes this for KEDA.
//! Every unit of work is counted under one heading, so nothing is counted twice, and whatever
//! waits for a person, an outside service or money is not counted at all. A missing number is an
//! error of the reader, never a zero.
use crate::task::{RunPhase, TaskRun};
use chrono::{DateTime, Duration, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// After this long in the queue, work is not being served, whatever the Slots that look free say.
pub const QUEUE_AGE_LIMIT: Duration = Duration::seconds(60);

/// The one heading a Run is counted under.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunDemand {
	Ready,
	/// A Worker executes it now.
	Active,
	/// Its wait has resolved.
	ReleasedWait,
	/// Its Worker is gone and its lease has run out.
	ExpiredLease,
}

impl RunDemand {
	/// `wait_resolved` says that what the Run waited for has arrived, whether or not a Worker has
	/// taken note.
	pub fn of(run: &TaskRun, wait_resolved: bool, now: DateTime<Utc>) -> Option<Self> {
		if run.phase == RunPhase::Running && !run.lease_has_expired(now) {
			return Some(Self::Active);
		}
		if run.paused_at.is_some() {
			return None;
		}
		match run.phase {
			RunPhase::Ready => Some(Self::Ready),
			RunPhase::Running => Some(Self::ExpiredLease),
			RunPhase::WaitingForHuman | RunPhase::WaitingForOperation => {
				wait_resolved.then_some(Self::ReleasedWait)
			}
			RunPhase::Retired | RunPhase::Completed | RunPhase::Stopped | RunPhase::Failed => None,
		}
	}
}

/// What can be done now, each unit once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActionableUnits {
	/// Runs and coalesced requests for help that want a Slot.
	pub ready_runs: u64,
	pub active_runs: u64,
	/// Duty polls and events that are due.
	pub due_duties: u64,
	pub released_waits: u64,
	pub expired_leases: u64,
	/// How many of `expired_leases` are no Runs but things left behind, which maintenance clears.
	pub leftovers: u64,
	/// Outcomes of ended Tasks that nobody has been sent yet.
	pub undelivered_outcomes: u64,
	/// How long the oldest of them has waited.
	pub oldest_wait: Duration,
}

impl ActionableUnits {
	pub const NONE: Self = Self {
		ready_runs: 0,
		active_runs: 0,
		due_duties: 0,
		released_waits: 0,
		expired_leases: 0,
		leftovers: 0,
		undelivered_outcomes: 0,
		oldest_wait: Duration::zero(),
	};

	pub fn add(&mut self, run: RunDemand) {
		let count = match run {
			RunDemand::Ready => &mut self.ready_runs,
			RunDemand::Active => &mut self.active_runs,
			RunDemand::ReleasedWait => &mut self.released_waits,
			RunDemand::ExpiredLease => &mut self.expired_leases,
		};
		*count += 1;
	}

	/// How many Slots could take a Run now. Whatever is at work already, and what only maintenance
	/// clears, is nothing for a Slot, though it needs a Worker.
	pub fn acquirable_runs(&self) -> u64 {
		self.ready_runs
			.saturating_add(self.released_waits)
			.saturating_add(self.expired_leases.saturating_sub(self.leftovers))
	}

	pub fn add_leftover(&mut self) {
		self.add(RunDemand::ExpiredLease);
		self.leftovers += 1;
	}

	fn waiting(&self) -> u64 {
		[
			self.ready_runs,
			self.due_duties,
			self.released_waits,
			self.expired_leases,
			self.undelivered_outcomes,
		]
		.into_iter()
		.fold(0, u64::saturating_add)
	}
}

/// What the cluster has and can bear.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SlotFacts {
	/// Slots of Workers that are ready and not draining, busy ones included. A starting Pod has
	/// none yet.
	pub effective_ready: u64,
	/// The most Slots that CPU, memory and database connections allow.
	pub most: u64,
}

/// What `GET /api/scaling/worker-demand` returns. KEDA reads `demand_slots`; the others say why.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkerDemand {
	pub demand_slots: u64,
	pub ready_runs: u64,
	pub active_runs: u64,
	pub due_duties: u64,
	pub released_waits: u64,
	pub expired_leases: u64,
	pub undelivered_outcomes: u64,
	pub effective_ready_slots: u64,
}

impl WorkerDemand {
	pub fn calculate(units: ActionableUnits, slots: SlotFacts) -> Self {
		let waiting = units.waiting();
		let mut wanted = units.active_runs.saturating_add(waiting);
		// Slots that look free but have served nobody for a while do not count as help.
		if waiting > 0 && units.oldest_wait >= QUEUE_AGE_LIMIT {
			wanted = wanted.max(slots.effective_ready.saturating_add(waiting));
		}
		// Scarce capacity never reads as idle: at least one Slot is asked for.
		let demand_slots = if wanted == 0 {
			0
		} else {
			wanted.min(slots.most.max(1))
		};
		Self {
			demand_slots,
			ready_runs: units.ready_runs,
			active_runs: units.active_runs,
			due_duties: units.due_duties,
			released_waits: units.released_waits,
			expired_leases: units.expired_leases,
			undelivered_outcomes: units.undelivered_outcomes,
			effective_ready_slots: slots.effective_ready,
		}
	}
}
