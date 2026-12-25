//! Fair round-robin turn scheduler for Card Writer request classes (ADR 0226 §1 & §5).
//!
//! Each class owns its own turn budget and backoff schedule:
//! - `Settle` preserves FIFO order per ADR 0222.
//! - `StopEffect` preserves emission order.
//! - `Intervention` preserves per-Run causal order and deduplication.
//!
//! When one class hits a retryable error and backs off, the scheduler yields
//! immediately to the remaining ready classes so an undeliverable notice can
//! never starve Settle Requests or stop effects.

/// Per-class turn limit so one busy Card cannot hold a sweep forever.
pub const TURN_REQUESTS: usize = 64;
/// Maximum wall time for one Card Writer turn (milliseconds).
pub const TURN_TIME_MS: u64 = 30_000;
/// Initial retry backoff (milliseconds).
pub const FIRST_BACKOFF_MS: u64 = 50;
/// Maximum retry backoff (milliseconds).
pub const MAX_BACKOFF_MS: u64 = 2_000;
/// Warning threshold for a Settle Request waiting on retries (milliseconds).
pub const SLOW_WAIT_MS: u64 = 60_000;

/// Independent request classes serialized under the Card head lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DispatchKind {
	Settle,
	StopEffect,
	Intervention,
}

impl DispatchKind {
	pub const ALL: [Self; 3] = [Self::Settle, Self::StopEffect, Self::Intervention];

	pub const fn index(self) -> usize {
		match self {
			Self::Settle => 0,
			Self::StopEffect => 1,
			Self::Intervention => 2,
		}
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct KindState {
	completed: usize,
	idle: bool,
	backoff_ms: u64,
	next_ready_ms: u64,
	waiting_since_ms: Option<u64>,
	/// Once a non-idempotent/repeated error stalls a class beyond MAX_BACKOFF,
	/// interventions yield to the sweep instead of spinning forever.
	yielded_to_sweep: bool,
}

impl Default for KindState {
	fn default() -> Self {
		Self {
			completed: 0,
			idle: false,
			backoff_ms: FIRST_BACKOFF_MS,
			next_ready_ms: 0,
			waiting_since_ms: None,
			yielded_to_sweep: false,
		}
	}
}

/// Decision produced by [`CardDispatchScheduler::next_action`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DispatchAction {
	/// Execute one unit of work for this class.
	Run(DispatchKind),
	/// All remaining active classes are backing off; wait `wait_ms` before retrying.
	Wait { wait_ms: u64 },
	/// All classes are idle, exhausted their turn budgets, yielded to sweep, or `TURN_TIME_MS` elapsed.
	Done,
}

/// Pure fair-turn scheduler across the three Card Writer request kinds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CardDispatchScheduler {
	states: [KindState; 3],
	cursor: usize,
	turn_requests: usize,
	turn_time_ms: u64,
}

impl Default for CardDispatchScheduler {
	fn default() -> Self {
		Self::new(TURN_REQUESTS, TURN_TIME_MS)
	}
}

impl CardDispatchScheduler {
	pub fn new(turn_requests: usize, turn_time_ms: u64) -> Self {
		Self {
			states: [KindState::default(); 3],
			cursor: 0,
			turn_requests,
			turn_time_ms,
		}
	}

	/// Pick the next class to run in round-robin order without starving ready siblings.
	pub fn next_action(&mut self, elapsed_ms: u64) -> DispatchAction {
		if elapsed_ms >= self.turn_time_ms {
			return DispatchAction::Done;
		}
		let mut soonest_wait: Option<u64> = None;
		for offset in 0..DispatchKind::ALL.len() {
			let idx = (self.cursor + offset) % DispatchKind::ALL.len();
			let st = self.states[idx];
			if st.idle || st.yielded_to_sweep || st.completed >= self.turn_requests {
				continue;
			}
			if st.next_ready_ms <= elapsed_ms {
				self.cursor = (idx + 1) % DispatchKind::ALL.len();
				return DispatchAction::Run(DispatchKind::ALL[idx]);
			}
			let wait = st.next_ready_ms - elapsed_ms;
			soonest_wait = Some(soonest_wait.map_or(wait, |prev| prev.min(wait)));
		}
		match soonest_wait {
			Some(wait_ms) => {
				let remaining = self.turn_time_ms.saturating_sub(elapsed_ms);
				if remaining == 0 {
					DispatchAction::Done
				} else {
					DispatchAction::Wait {
						wait_ms: wait_ms.min(remaining),
					}
				}
			}
			None => DispatchAction::Done,
		}
	}

	/// Record that `kind` had no work left.
	pub fn mark_idle(&mut self, kind: DispatchKind) {
		self.states[kind.index()].idle = true;
	}

	/// Record that `kind` completed one item cleanly and reset its backoff.
	pub fn mark_progressed(&mut self, kind: DispatchKind) {
		let st = &mut self.states[kind.index()];
		st.completed += 1;
		st.backoff_ms = FIRST_BACKOFF_MS;
		st.next_ready_ms = 0;
		st.waiting_since_ms = None;
	}

	/// Record a failed attempt and return `(delay_ms, slow_warning_due)`.
	/// When `yield_on_max` is true and backoff reaches `MAX_BACKOFF_MS`, this
	/// class yields its remaining turn to the 5-second sweep.
	pub fn mark_failed(
		&mut self,
		kind: DispatchKind,
		elapsed_ms: u64,
		jitter_ms: u64,
		yield_on_max: bool,
	) -> (u64, bool) {
		let st = &mut self.states[kind.index()];
		let since = *st.waiting_since_ms.get_or_insert(elapsed_ms);
		let slow = elapsed_ms.saturating_sub(since) >= SLOW_WAIT_MS;
		let delay = st
			.backoff_ms
			.saturating_add(jitter_ms.min(st.backoff_ms / 2));
		let next_backoff = st.backoff_ms.saturating_mul(2).min(MAX_BACKOFF_MS);
		if yield_on_max && st.backoff_ms >= MAX_BACKOFF_MS {
			st.yielded_to_sweep = true;
		}
		st.backoff_ms = next_backoff;
		st.next_ready_ms = elapsed_ms.saturating_add(delay);
		(delay, slow)
	}

	/// Record a non-transient error that permanently defers `kind` to the sweep
	/// (for example an undeliverable notice whose recipient refuses input).
	pub fn yield_to_sweep(&mut self, kind: DispatchKind) {
		self.states[kind.index()].yielded_to_sweep = true;
	}

	pub fn completed(&self, kind: DispatchKind) -> usize {
		self.states[kind.index()].completed
	}
}
