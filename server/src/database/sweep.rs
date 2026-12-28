//! A pass owns one independent attempt at a time. The next pass rediscovers
//! work from committed state. Only telemetry is process-local.
use crate::{Error, Result};
use std::{
	collections::{BTreeSet, HashMap},
	future::Future,
	sync::{LazyLock, Mutex},
	time::{Duration, Instant},
};
use uuid::Uuid;

tokio::task_local! {
	static BOUNDED: ();
}

/// Limit implicit waits (FKs, triggers and shared writers) on transactions
/// opened inside this future. The setting is transaction-local, including on
/// rollback or cancellation. Never time out a future doing external I/O.
pub(crate) async fn bounded<F: Future>(work: F) -> F::Output {
	BOUNDED.scope((), work).await
}

pub(crate) fn active() -> bool {
	BOUNDED.try_with(|_| ()).is_ok()
}

pub(crate) fn busy(error: &Error) -> bool {
	matches!(error, Error::SweepBusy(_)) || error.has_database_code("55P03")
}

pub(crate) struct Pass(&'static str, Instant);

impl Pass {
	pub(crate) fn start(stage: &'static str) -> Self {
		Self(stage, Instant::now())
	}
}

impl Drop for Pass {
	fn drop(&mut self) {
		metrics::histogram!("aidash_sweep_duration_seconds", "stage" => self.0)
			.record(self.1.elapsed().as_secs_f64());
	}
}

/// Return the original error to the owner, including through nested sweeps.
/// A failed connection or a Runner failure is not evidence of lock contention.
pub(crate) async fn attempt<T>(
	stage: &'static str,
	subject: Uuid,
	work: impl Future<Output = Result<T>>,
) -> Result<T> {
	let result = bounded(work).await;
	record(stage, subject, &result);
	result
}

pub(crate) fn record<T>(stage: &'static str, subject: Uuid, result: &Result<T>) {
	match result {
		Ok(_) => observe(stage, subject, false),
		Err(error) if busy(error) => observe(stage, subject, true),
		Err(_) => {}
	}
}

const MINUTE: Duration = Duration::from_secs(60);
const EXPIRE: Duration = Duration::from_secs(3600);

struct Wait {
	first: Instant,
	last: Instant,
	warned: Option<Instant>,
	skips: u64,
}

#[derive(Default)]
struct Stage {
	waits: HashMap<Uuid, Wait>,
	// Avoid scanning all busy subjects for every candidate in a large pass.
	oldest: BTreeSet<(Instant, Uuid)>,
	trimmed: Option<Instant>,
}

#[derive(Debug, PartialEq)]
enum Report {
	Skip,
	Warn(u64, Duration),
	Recovered(u64, Duration),
}

impl Stage {
	fn update(&mut self, id: Uuid, skipped: bool, now: Instant) -> Option<Report> {
		if self
			.trimmed
			.is_none_or(|at| now.duration_since(at) >= MINUTE)
		{
			self.waits.retain(|id, w| {
				let keep = now.duration_since(w.last) < EXPIRE;
				if !keep {
					self.oldest.remove(&(w.first, *id));
				}
				keep
			});
			self.trimmed = Some(now);
		}
		if !skipped {
			let wait = self.waits.remove(&id)?;
			self.oldest.remove(&(wait.first, id));
			return Some(Report::Recovered(
				wait.skips,
				now.duration_since(wait.first),
			));
		}
		// Long gaps between sweeps are not evidence of sustained contention.
		if self
			.waits
			.get(&id)
			.is_some_and(|w| now.duration_since(w.last) > MINUTE)
			&& let Some(previous) = self.waits.remove(&id)
		{
			self.oldest.remove(&(previous.first, id));
		}
		let wait = self.waits.entry(id).or_insert(Wait {
			first: now,
			last: now,
			warned: None,
			skips: 0,
		});
		self.oldest.insert((wait.first, id));
		wait.last = now;
		wait.skips += 1;
		let elapsed = now.duration_since(wait.first);
		if elapsed >= MINUTE
			&& wait
				.warned
				.is_none_or(|at| now.duration_since(at) >= MINUTE)
		{
			wait.warned = Some(now);
			Some(Report::Warn(wait.skips, elapsed))
		} else {
			Some(Report::Skip)
		}
	}
}

/// Count each candidate separately. A successful neighbour cannot clear a
/// streak. Age is a lower bound from first observed eligibility, never the age
/// of the underlying Task or a guess about which transaction holds a lock.
pub(crate) fn observe(stage: &'static str, subject: Uuid, skipped: bool) {
	static STAGES: LazyLock<Mutex<HashMap<&'static str, Stage>>> = LazyLock::new(Default::default);
	let (report, oldest) = {
		let mut stages = STAGES
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner);
		let state = stages.entry(stage).or_default();
		let now = Instant::now();
		let report = state.update(subject, skipped, now);
		let oldest = state
			.oldest
			.first()
			.map(|(at, _)| now.duration_since(*at))
			.unwrap_or_default();
		(report, oldest.as_secs_f64())
	};
	metrics::gauge!("aidash_sweep_oldest_eligible_seconds", "stage" => stage).set(oldest);
	if skipped {
		metrics::counter!("aidash_sweep_skips_total", "stage" => stage).increment(1);
	}
	let Some(report) = report else { return };
	match report {
		Report::Warn(consecutive_skips, age) => tracing::warn!(
			stage, %subject, consecutive_skips, elapsed_seconds = age.as_secs(),
			oldest_eligible_seconds = oldest, "sweep candidate remains busy"
		),
		Report::Recovered(consecutive_skips, age) => {
			metrics::counter!("aidash_sweep_recoveries_total", "stage" => stage).increment(1);
			if age >= MINUTE {
				tracing::info!(stage, %subject, consecutive_skips, elapsed_seconds = age.as_secs(),
					oldest_eligible_seconds = oldest, "sweep contention cleared");
			}
		}
		Report::Skip => {}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn sweep_warning_tracks_the_same_candidate_and_recovers_once() {
		let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
		let mut stage = Stage::default();
		let start = Instant::now();
		for second in 0..60 {
			let now = start + Duration::from_secs(second);
			assert_eq!(stage.update(a, true, now), Some(Report::Skip));
			assert_eq!(stage.update(b, false, now), None);
		}
		assert_eq!(
			stage.update(a, true, start + MINUTE),
			Some(Report::Warn(61, MINUTE))
		);
		assert_eq!(
			stage.update(a, true, start + Duration::from_secs(119)),
			Some(Report::Skip)
		);
		assert_eq!(
			stage.update(a, true, start + MINUTE * 2),
			Some(Report::Warn(63, MINUTE * 2))
		);
		assert_eq!(
			stage.update(a, false, start + MINUTE * 2),
			Some(Report::Recovered(63, MINUTE * 2))
		);
		assert_eq!(stage.update(a, false, start + MINUTE * 2), None);
		assert_eq!(
			stage.update(a, true, start + MINUTE * 3),
			Some(Report::Skip)
		);
	}

	#[test]
	fn sweep_oldest_follows_the_remaining_subject_and_silence_breaks_a_streak() {
		let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
		let mut stage = Stage::default();
		let now = Instant::now();
		let later = now + Duration::from_secs(20);
		assert_eq!(stage.update(a, true, now), Some(Report::Skip));
		assert_eq!(stage.update(b, true, later), Some(Report::Skip));
		assert_eq!(stage.oldest.first(), Some(&(now, a)));
		assert_eq!(
			stage.update(a, false, later),
			Some(Report::Recovered(1, Duration::from_secs(20)))
		);
		assert_eq!(stage.oldest.first(), Some(&(later, b)));
		let resumed = later + MINUTE + Duration::from_secs(1);
		assert_eq!(stage.update(b, true, resumed), Some(Report::Skip));
		assert_eq!(stage.oldest.first(), Some(&(resumed, b)));
		assert_eq!(stage.update(a, false, resumed + EXPIRE), None);
		assert!(stage.oldest.is_empty());
		assert!(stage.waits.is_empty());
	}
}
