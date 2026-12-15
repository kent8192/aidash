//! Keyed suppression of repeated warnings in periodic loops (#1428).
//!
//! A loop that fails on the same row every few seconds used to log the same
//! warning each pass, burying everything else. A failure is logged in full the
//! first time its key is seen, then as one count line per [`SUMMARY_EVERY`].
//! A key quiet for [`FORGET_AFTER`] is forgotten, so a later repeat logs in
//! full again, and a stage that succeeds logs one recovery line.

use std::{
	collections::HashMap,
	fmt,
	time::{Duration, Instant},
};

/// How often a still-repeating failure logs its count.
pub const SUMMARY_EVERY: Duration = Duration::from_secs(60);
/// How long a key may stay quiet before a repeat counts as new.
pub const FORGET_AFTER: Duration = Duration::from_secs(3600);
/// Bound on remembered keys, so a stream of distinct failures cannot grow
/// memory without limit. The oldest key is forgotten first.
pub const MAX_KEYS: usize = 1024;

/// What a failure should log.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Report {
	/// The first occurrence of this key: log it in full.
	First,
	/// The key kept failing: log how often since the last line.
	Summary { repeats: u64, since: Duration },
	/// Counted; nothing to log yet.
	Quiet,
}

#[derive(Debug)]
struct Seen {
	stage: &'static str,
	first: Instant,
	last: Instant,
	logged: Instant,
	unlogged: u64,
	total: u64,
}

/// Remembered failures of one loop, keyed by stage and subject.
#[derive(Debug, Default)]
pub struct Repeats {
	seen: HashMap<(&'static str, String), Seen>,
}

impl Repeats {
	#[must_use]
	pub fn new() -> Self {
		Self::default()
	}

	/// Count a failure of `stage` on `subject` (a row, Task or error kind).
	pub fn failed(&mut self, stage: &'static str, subject: &str, now: Instant) -> Report {
		self.forget_quiet(now);
		let key = (stage, subject.to_owned());
		if let Some(seen) = self.seen.get_mut(&key) {
			seen.last = now;
			seen.total += 1;
			seen.unlogged += 1;
			if now.duration_since(seen.logged) >= SUMMARY_EVERY {
				let report = Report::Summary {
					repeats: seen.unlogged,
					since: now.duration_since(seen.first),
				};
				seen.logged = now;
				seen.unlogged = 0;
				return report;
			}
			return Report::Quiet;
		}
		if self.seen.len() >= MAX_KEYS
			&& let Some(oldest) = self
				.seen
				.iter()
				.min_by_key(|(_, seen)| seen.last)
				.map(|(key, _)| key.clone())
		{
			self.seen.remove(&oldest);
		}
		self.seen.insert(
			key,
			Seen {
				stage,
				first: now,
				last: now,
				logged: now,
				unlogged: 0,
				total: 1,
			},
		);
		Report::First
	}

	/// `stage` ran without failing: forget its keys and return how many
	/// failures they had counted, if any.
	pub fn succeeded(&mut self, stage: &'static str) -> Option<u64> {
		let mut total = 0;
		self.seen.retain(|_, seen| {
			let keep = seen.stage != stage;
			if !keep {
				total += seen.total;
			}
			keep
		});
		(total > 0).then_some(total)
	}

	/// Log a failure of `stage` on `subject` at the level the key calls for.
	pub fn warn(
		&mut self,
		stage: &'static str,
		subject: &str,
		error: &(impl fmt::Display + fmt::Debug),
		message: &'static str,
	) {
		match self.failed(stage, subject, Instant::now()) {
			Report::First => tracing::warn!(stage, subject, %error, detail = ?error, "{message}"),
			Report::Summary { repeats, since } => tracing::warn!(
				stage,
				subject,
				repeats,
				seconds = since.as_secs(),
				%error,
				"{message} (still repeating)"
			),
			Report::Quiet => tracing::debug!(stage, subject, %error, "{message}"),
		}
	}

	/// Log one recovery line when `stage` had been failing.
	pub fn recover(&mut self, stage: &'static str) {
		if let Some(failures) = self.succeeded(stage) {
			tracing::info!(stage, failures, "repeated failure recovered");
		}
	}

	fn forget_quiet(&mut self, now: Instant) {
		self.seen
			.retain(|_, seen| now.duration_since(seen.last) < FORGET_AFTER);
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn first_failure_logs_then_counts_until_a_summary_is_due() {
		// Arrange
		let mut repeats = Repeats::new();
		let start = Instant::now();

		// Act
		let first = repeats.failed("checkpoints", "task-a", start);
		let quiet = repeats.failed("checkpoints", "task-a", start + Duration::from_secs(2));
		let summary = repeats.failed("checkpoints", "task-a", start + SUMMARY_EVERY);

		// Assert
		assert_eq!(first, Report::First);
		assert_eq!(quiet, Report::Quiet);
		assert_eq!(
			summary,
			Report::Summary {
				repeats: 2,
				since: SUMMARY_EVERY
			}
		);
	}

	#[test]
	fn distinct_subjects_each_log_once() {
		let mut repeats = Repeats::new();
		let now = Instant::now();

		assert_eq!(repeats.failed("checkpoints", "task-a", now), Report::First);
		assert_eq!(repeats.failed("checkpoints", "task-b", now), Report::First);
		assert_eq!(repeats.failed("cleanup", "task-a", now), Report::First);
	}

	#[test]
	fn a_quiet_key_is_forgotten_and_logs_in_full_again() {
		let mut repeats = Repeats::new();
		let start = Instant::now();
		repeats.failed("checkpoints", "task-a", start);

		let again = repeats.failed("checkpoints", "task-a", start + FORGET_AFTER);

		assert_eq!(again, Report::First);
	}

	#[test]
	fn success_forgets_only_its_own_stage() {
		let mut repeats = Repeats::new();
		let now = Instant::now();
		repeats.failed("checkpoints", "task-a", now);
		repeats.failed("checkpoints", "task-a", now);
		repeats.failed("cleanup", "task-a", now);

		let recovered = repeats.succeeded("checkpoints");

		assert_eq!(recovered, Some(2));
		assert_eq!(repeats.succeeded("checkpoints"), None);
		assert_eq!(repeats.failed("cleanup", "task-a", now), Report::Quiet);
	}

	#[test]
	fn the_oldest_key_makes_room_when_full() {
		let mut repeats = Repeats::new();
		let start = Instant::now();
		for index in 0..MAX_KEYS {
			repeats.failed(
				"stage",
				&index.to_string(),
				start + Duration::from_millis(index as u64),
			);
		}

		repeats.failed("stage", "new", start + Duration::from_secs(10));

		assert_eq!(repeats.seen.len(), MAX_KEYS);
		assert_eq!(
			repeats.failed("stage", "0", start + Duration::from_secs(11)),
			Report::First
		);
	}
}
