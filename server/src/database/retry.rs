//! The one way to wait out a temporary database failure in place (#1847).
//!
//! Each attempt must open its own transaction and decide again from the
//! original intent, including its authority checks (ADR 0220). A retry never
//! continues a transaction that already failed.
//!
//! Waits start at 50 ms and double up to 2 s, each with full jitter, so
//! writers refused on the same row do not come back together. Retries have
//! no limit; a failure that lasts a minute is reported once and then once a
//! minute. A sweep that can simply try again on its next pass does not need
//! this, and should leave the item for that pass instead.
use std::time::{Duration, Instant};

use crate::{Error, Result};

const FIRST: Duration = Duration::from_millis(50);
const CAP: Duration = Duration::from_secs(2);
const REPORT_AFTER: Duration = Duration::from_secs(60);

fn transient_error(error: &Error) -> bool {
	error.is_transient_database()
}

/// Run `attempt` until it succeeds or fails with an error that waiting
/// cannot fix. `what` names the work in the reports.
pub(crate) fn transient<T, Attempt, Fut>(
	what: &'static str,
	attempt: Attempt,
) -> impl Future<Output = Result<T>>
where
	Attempt: FnMut() -> Fut,
	Fut: Future<Output = Result<T>>,
{
	until(what, transient_error, attempt)
}

/// Like [`transient`], also waiting out the errors `retryable` accepts.
pub(crate) async fn until<T, Attempt, Fut>(
	what: &'static str,
	retryable: impl Fn(&Error) -> bool,
	mut attempt: Attempt,
) -> Result<T>
where
	Attempt: FnMut() -> Fut,
	Fut: Future<Output = Result<T>>,
{
	let started = Instant::now();
	let mut reported = started;
	let mut ceiling = FIRST;
	loop {
		// Boxed: an attempt can be a whole settlement, and holding it inline
		// pushes its callers past the compiler's query depth limit.
		let error = match Box::pin(attempt()).await {
			Ok(value) => return Ok(value),
			Err(error) if retryable(&error) => error,
			Err(error) => return Err(error),
		};
		let now = Instant::now();
		if now.duration_since(reported) >= REPORT_AFTER {
			reported = now;
			tracing::warn!(
				what,
				waited_seconds = now.duration_since(started).as_secs(),
				%error,
				"still waiting for the database"
			);
		} else {
			tracing::debug!(what, %error, "waiting for the database");
		}
		tokio::time::sleep(jitter(ceiling)).await;
		ceiling = ceiling.saturating_mul(2).min(CAP);
	}
}

/// Bounds for a short in-place retry of a temporary database failure.
#[derive(Clone, Copy)]
pub(crate) struct Bounded {
	pub max_attempts: usize,
	pub first: Duration,
	pub cap: Duration,
	pub budget: Duration,
}

/// Run `attempt` with equal-jitter backoff until it succeeds, fails with an
/// error waiting cannot fix, or exhausts `policy`. Passes the remaining wall
/// budget to each attempt so bounded lock waits stay inside `policy.budget`.
pub(crate) async fn transient_bounded<T, Attempt, Fut>(
	what: &'static str,
	policy: Bounded,
	mut attempt: Attempt,
) -> Result<T>
where
	Attempt: FnMut(Duration) -> Fut,
	Fut: Future<Output = Result<T>>,
{
	let started = tokio::time::Instant::now();
	let mut ceiling = policy.first;
	let mut attempt_no = 0;
	loop {
		attempt_no += 1;
		let remaining = policy.budget.saturating_sub(started.elapsed());
		// Boxed for the same reason as `until`.
		let error = match Box::pin(attempt(remaining)).await {
			Ok(value) => return Ok(value),
			Err(error) if transient_error(&error) => error,
			Err(error) => return Err(error),
		};
		let remaining = policy.budget.saturating_sub(started.elapsed());
		if attempt_no >= policy.max_attempts || remaining.is_zero() {
			return Err(error);
		}
		let half = ceiling / 2;
		let delay = (half + jitter(ceiling.saturating_sub(half))).min(remaining);
		tracing::debug!(
			what,
			attempt = attempt_no,
			%error,
			"retrying after temporary database failure"
		);
		tokio::time::sleep(delay).await;
		ceiling = ceiling.saturating_mul(2).min(policy.cap);
	}
}

/// A wait drawn evenly from zero to `ceiling`.
fn jitter(ceiling: Duration) -> Duration {
	let fraction = (uuid::Uuid::new_v4().as_u128() % 1_000_001) as f64 / 1_000_000.0;
	ceiling.mul_f64(fraction)
}

#[cfg(test)]
mod tests;
