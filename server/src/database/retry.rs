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

/// Whether `error` is a temporary database failure eligible for retry.
pub(crate) fn is_transient(error: &Error) -> bool {
	transient_error(error)
}

/// Stable label classifying a transient failure for telemetry.
pub(crate) fn transient_reason(error: &Error) -> &'static str {
	if error.has_database_code("55P03") {
		"55P03"
	} else if error.has_database_code("40P01") {
		"40P01"
	} else if error.has_database_code("40001") {
		"40001"
	} else if matches!(error, Error::SweepBusy(_)) {
		"sweep_busy"
	} else {
		"other_transient"
	}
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
#[derive(Clone, Copy, Debug)]
pub(crate) struct Bounded {
	pub max_attempts: usize,
	pub first: Duration,
	pub cap: Duration,
	pub budget: Duration,
}

/// The attempts of one bounded retry. A caller whose attempt lends a value that
/// only one attempt may hold at a time, such as `&mut OutsideTx`, drives them
/// itself: a closure that captures it has no future known to be `Send`.
pub(crate) struct Attempts {
	what: &'static str,
	policy: Bounded,
	deadline: tokio::time::Instant,
	started: tokio::time::Instant,
	ceiling: Duration,
	number: usize,
	refusal: Option<Error>,
}

impl Attempts {
	pub(crate) fn begin(what: &'static str, policy: Bounded) -> Result<Self> {
		if policy.budget.is_zero() || policy.max_attempts == 0 {
			return Err(Error::SweepBusy("retry budget exhausted"));
		}
		let now = tokio::time::Instant::now();
		Ok(Self {
			what,
			policy,
			deadline: now + policy.budget,
			started: now,
			ceiling: policy.first,
			number: 0,
			refusal: None,
		})
	}

	/// Start the next attempt and return the deadline all of them share.
	pub(crate) fn next(&mut self) -> tokio::time::Instant {
		self.number += 1;
		self.started = tokio::time::Instant::now();
		self.deadline
	}

	/// Wait for the next attempt, or return the error that ends the retry.
	pub(crate) async fn failed(&mut self, error: Error) -> Result<()> {
		let remaining = self
			.deadline
			.saturating_duration_since(tokio::time::Instant::now());
		// A local deadline reached during an attempt must not mask
		// the SQLSTATE returned by the previous transaction.
		if local_deadline(&error) && remaining.as_millis() == 0 {
			return Err(self.refusal.take().unwrap_or(error));
		}
		if !transient_error(&error)
			|| self.number >= self.policy.max_attempts
			|| remaining.is_zero()
		{
			return Err(error);
		}
		let half = self.ceiling / 2;
		let delay = (half + jitter(self.ceiling.saturating_sub(half))).min(remaining);
		tracing::debug!(
			what = self.what,
			attempt = self.number,
			%error,
			"retrying after temporary database failure"
		);
		// Do not spend the cleanup window opening another transaction
		// when the preceding attempt would no longer fit after backoff.
		if delay.saturating_add(self.started.elapsed()) >= remaining {
			return Err(error);
		}
		tokio::time::sleep(delay).await;
		if tokio::time::Instant::now() >= self.deadline {
			return Err(error);
		}
		if error.is_database() {
			self.refusal = Some(error);
		}
		self.ceiling = self.ceiling.saturating_mul(2).min(self.policy.cap);
		Ok(())
	}
}

/// Run `attempt` with equal-jitter backoff until it succeeds, fails with an
/// error waiting cannot fix, or exhausts `policy`. Passes the absolute wall-clock
/// deadline to each attempt so bounded lock waits stay inside `policy.budget`.
#[cfg(test)]
pub(crate) async fn transient_bounded<T, Attempt, Fut>(
	what: &'static str,
	policy: Bounded,
	mut attempt: Attempt,
) -> Result<T>
where
	Attempt: FnMut(tokio::time::Instant) -> Fut,
	Fut: Future<Output = Result<T>>,
{
	let mut attempts = Attempts::begin(what, policy)?;
	loop {
		let deadline = attempts.next();
		// Boxed for the same reason as `until`.
		match Box::pin(attempt(deadline)).await {
			Ok(value) => return Ok(value),
			Err(error) => attempts.failed(error).await?,
		}
	}
}

/// Whether this process, not PostgreSQL, ended the attempt: its deadline ran out
/// before a statement was sent or answered.
fn local_deadline(error: &Error) -> bool {
	match error {
		Error::SweepBusy(_) => true,
		Error::Framework(error) => error.database_error().is_some_and(|error| {
			error.kind() == reinhardt::core::exception::DatabaseErrorKind::Timeout
				&& error.code().is_none()
		}),
		_ => false,
	}
}

/// A wait drawn evenly from zero to `ceiling`.
fn jitter(ceiling: Duration) -> Duration {
	let fraction = (uuid::Uuid::new_v4().as_u128() % 1_000_001) as f64 / 1_000_000.0;
	ceiling.mul_f64(fraction)
}

#[cfg(test)]
mod tests;
