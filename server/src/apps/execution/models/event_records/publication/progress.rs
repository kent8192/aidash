//! Bounded, process-local telemetry. Only a confirmed commit for the same
//! subject ends a streak. Durable scheduling stays with the operation owner.
use aidash_application::repeats::{FORGET_AFTER, MAX_KEYS, SUMMARY_EVERY};
use std::{
	collections::HashMap,
	sync::{LazyLock, Mutex},
	time::{Duration, Instant},
};

static WAITS: LazyLock<Mutex<Progress>> = LazyLock::new(Mutex::default);
const WARN_AFTER: Duration = Duration::from_secs(60);

// A stream may stop advancing even when every aborted attempt has a
// different identity. Conversely, unrelated commits can hide starvation
// of one operation. Track both and aggregate coincident warnings.
#[derive(Default)]
struct Progress {
	streams: Waits,
	subjects: Waits,
}

impl Progress {
	fn observe(
		&mut self,
		stream: i64,
		subject: i64,
		now: Instant,
		discarded: Option<Duration>,
	) -> (Option<Report>, Option<Report>) {
		let global = self.streams.observe(stream, now, discarded);
		let local = self.subjects.observe(subject, now, discarded);
		(global, local)
	}
}

#[derive(Default)]
struct Waits(HashMap<i64, Wait>);

struct Wait {
	first: Instant,
	last: Instant,
	next_report: Instant,
	attempts: u64,
	discarded: Duration,
}

#[derive(Debug, Eq, PartialEq)]
struct Report {
	attempts: u64,
	discarded: Duration,
	age: Duration,
	oldest: Duration,
	warn: bool,
}

impl Waits {
	fn observe(
		&mut self,
		subject: i64,
		now: Instant,
		discarded: Option<Duration>,
	) -> Option<Report> {
		if discarded.is_none() && !self.0.contains_key(&subject) {
			return None;
		}
		self.0
			.retain(|_, wait| now.saturating_duration_since(wait.last) < FORGET_AFTER);
		let (attempts, discarded, first, warn) = if let Some(cost) = discarded {
			if self.0.len() == MAX_KEYS
				&& !self.0.contains_key(&subject)
				&& let Some((&oldest, _)) = self.0.iter().min_by_key(|(_, wait)| wait.last)
			{
				self.0.remove(&oldest);
			}
			let wait = self.0.entry(subject).or_insert(Wait {
				first: now,
				last: now,
				next_report: now + WARN_AFTER,
				attempts: 0,
				discarded: Duration::ZERO,
			});
			wait.last = now;
			wait.attempts += 1;
			wait.discarded = wait.discarded.saturating_add(cost);
			let warn = now >= wait.next_report;
			if warn {
				wait.next_report = now + SUMMARY_EVERY;
			}
			(wait.attempts, wait.discarded, wait.first, warn)
		} else {
			let wait = self.0.remove(&subject)?;
			(wait.attempts, wait.discarded, wait.first, false)
		};
		let oldest = self
			.0
			.values()
			.map(|v| now.saturating_duration_since(v.first))
			.max()
			.unwrap_or_default();
		Some(Report {
			attempts,
			discarded,
			age: now.saturating_duration_since(first),
			oldest,
			warn,
		})
	}
}

pub(super) fn observe(stream: i64, subject: i64, discarded: Option<Duration>) {
	let (global, local) = WAITS
		.lock()
		.unwrap_or_else(|error| error.into_inner())
		.observe(stream, subject, Instant::now(), discarded);
	let stalled = global.as_ref().is_some_and(|g| g.warn);
	let resumed = discarded.is_none() && global.as_ref().is_some_and(|g| g.age >= WARN_AFTER);
	let stream_attempts = global.as_ref().map(|g| g.attempts);
	let stream_age_ms = global.as_ref().map(|g| g.age.as_millis() as u64);
	let stream_discarded_us = global.as_ref().map(|g| g.discarded.as_micros() as u64);
	if stalled || local.as_ref().is_some_and(|s| s.warn) {
		tracing::warn!(target: "aidash::event_publication", stream, stream_attempts, stream_age_ms,
			stream_discarded_us, stalled, subject, attempts = local.as_ref().map(|s| s.attempts),
			age_ms = local.as_ref().map(|s| s.age.as_millis() as u64),
			discarded_us = local.as_ref().map(|s| s.discarded.as_micros() as u64),
			oldest_ms = local.as_ref().map(|s| s.oldest.as_millis() as u64),
			"event publication still contended");
	} else if let Some(report) = local {
		let attempts = report.attempts;
		let discarded_us = report.discarded.as_micros() as u64;
		let age_ms = report.age.as_millis() as u64;
		let oldest_ms = report.oldest.as_millis() as u64;
		if discarded.is_none() {
			tracing::info!(target: "aidash::event_publication", stream, resumed, stream_attempts,
				stream_age_ms, stream_discarded_us, subject, attempts, age_ms, discarded_us,
				oldest_ms, "event publication recovered");
		} else {
			tracing::info!(target: "aidash::event_publication", stream, subject, attempts, age_ms,
				discarded_us, oldest_ms, "event publication yielded");
		}
	} else if resumed {
		tracing::info!(target: "aidash::event_publication", stream, stream_attempts, stream_age_ms,
			stream_discarded_us, "event stream advancing again");
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn publication_detects_a_stalled_stream_across_distinct_intents() {
		let start = Instant::now();
		let mut progress = Progress::default();
		let mut observe = |stream, key, seconds, cost| {
			progress.observe(stream, key, start + Duration::from_secs(seconds), cost)
		};
		let cost = Some(Duration::from_millis(12));
		observe(1, 10, 0, cost);
		observe(1, 11, 30, cost);
		assert_eq!(observe(2, 12, 45, None), (None, None));
		let (global, local) = observe(1, 13, 60, cost);
		let report = global.unwrap();
		assert!(report.warn);
		assert_eq!(report.attempts, 3);
		assert!(!local.unwrap().warn);
		let (global, local) = observe(1, 14, 61, None);
		assert_eq!(global.unwrap().age, Duration::from_secs(61));
		assert_eq!(local, None);
		let (global, local) = observe(1, 10, 62, cost);
		assert!(!global.unwrap().warn);
		assert!(local.unwrap().warn);
	}

	#[test]
	fn publication_warns_once_a_minute_until_the_same_subject_recovers() {
		let start = Instant::now();
		let mut waits = Waits::default();
		let cost = Duration::from_millis(17);
		let mut observe =
			|key, seconds, cost| waits.observe(key, start + Duration::from_secs(seconds), cost);
		assert!(!observe(7, 0, Some(cost)).unwrap().warn);
		assert_eq!(
			observe(8, 30, Some(cost)).unwrap().oldest,
			Duration::from_secs(30)
		);
		assert_eq!(observe(8, 45, None).unwrap().attempts, 1);
		assert!(!observe(7, 59, Some(cost)).unwrap().warn);
		assert!(observe(7, 60, Some(cost)).unwrap().warn);
		assert!(!observe(7, 119, Some(cost)).unwrap().warn);
		assert!(observe(7, 120, Some(cost)).unwrap().warn);
		let recovery = observe(7, 121, None).unwrap();
		assert_eq!(recovery.attempts, 5);
		assert_eq!(recovery.age, Duration::from_secs(121));
		assert_eq!(recovery.discarded, 5 * cost);
		assert_eq!(recovery.oldest, Duration::ZERO);
		assert_eq!(observe(7, 122, None), None);
		assert!(!observe(7, 123, Some(cost)).unwrap().warn);
		assert_eq!(observe(7, 4000, Some(cost)).unwrap().attempts, 1);
	}
}
