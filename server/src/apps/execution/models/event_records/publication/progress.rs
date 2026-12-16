//! Bounded, process-local telemetry. Only a confirmed commit for the same
//! subject ends a streak. Durable scheduling stays with the operation owner.
use aidash_application::repeats::{FORGET_AFTER, MAX_KEYS, SUMMARY_EVERY};
use std::{
	collections::HashMap,
	sync::{LazyLock, Mutex},
	time::{Duration, Instant},
};

static WAITS: LazyLock<Mutex<Waits>> = LazyLock::new(Mutex::default);
const WARN_AFTER: Duration = Duration::from_secs(60);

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

pub(super) fn observe(subject: i64, discarded: Option<Duration>) {
	let report = WAITS
		.lock()
		.unwrap_or_else(|error| error.into_inner())
		.observe(subject, Instant::now(), discarded);
	let Some(Report {
		attempts,
		discarded: cost,
		age,
		oldest,
		warn,
	}) = report
	else {
		return;
	};
	let discarded_us = cost.as_micros() as u64;
	let age_ms = age.as_millis() as u64;
	let oldest_ms = oldest.as_millis() as u64;
	if warn {
		tracing::warn!(target: "aidash::event_publication", subject, attempts, age_ms,
            discarded_us, oldest_ms, "event publication still contended");
	} else if discarded.is_none() {
		tracing::info!(target: "aidash::event_publication", subject, attempts, age_ms,
            discarded_us, oldest_ms, "event publication recovered");
	} else {
		tracing::info!(target: "aidash::event_publication", subject, attempts, age_ms,
            discarded_us, oldest_ms, "event publication yielded");
	}
}

#[cfg(test)]
mod tests {
	use super::*;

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
