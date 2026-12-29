//! Clock schedule calculation, including recovery from a missed wakeup.
use super::cron;
use crate::{Error, Result};
use chrono::{DateTime, Duration, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// The longest fixed interval: one year.
pub const MAX_INTERVAL_SECONDS: i64 = 366 * 24 * 60 * 60;
/// How late a tick may still run by default, and the bounds a person may set.
pub const DEFAULT_MAX_LATENESS_SECONDS: i64 = 60 * 60;
pub const MAX_LATENESS_SECONDS: std::ops::RangeInclusive<i64> = 60..=7 * 24 * 60 * 60;
/// The most a tick is delayed past its scheduled time, so many Duties on
/// the same minute do not start at once. It is never shown.
pub const MAX_JITTER_SECONDS: i64 = 30;
/// Bound scheduler counting work per Duty; the history marks larger counts as a lower bound.
const CATCH_UP_LIMIT: usize = 100_000;

/// When a scheduled Duty fires.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Schedule {
	/// A five-field cron expression (minute, hour, day of month, month, day of
	/// week) read in an IANA time zone.
	Cron {
		expression: String,
		time_zone: String,
	},
	/// A fixed gap, counted from when the Duty was registered or resumed.
	Interval { every_seconds: i64 },
}

impl Schedule {
	/// Checks the trigger. There is no minimum gap between fire times
	/// (#1012): a Budget, not a count, bounds what a Duty spends.
	pub fn validate(&self, now: DateTime<Utc>) -> Result<()> {
		match self {
			Self::Interval { every_seconds } => {
				if !(1..=MAX_INTERVAL_SECONDS).contains(every_seconds) {
					return Err(Error::Invalid(
						"a Duty's interval must be between one second and one year".into(),
					));
				}
				Ok(())
			}
			Self::Cron {
				expression,
				time_zone,
			} => {
				let parsed = cron::Cron::parse(expression)?;
				parsed
					.next_after(cron::time_zone(time_zone)?, now)
					.ok_or_else(|| {
						Error::Invalid(format!("cron expression {expression:?} never fires"))
					})?;
				Ok(())
			}
		}
	}

	/// The first scheduled time strictly after `after`. An interval counts
	/// from `anchor`.
	pub fn next_after(
		&self,
		anchor: DateTime<Utc>,
		after: DateTime<Utc>,
	) -> Result<Option<DateTime<Utc>>> {
		match self {
			Self::Interval { every_seconds } => {
				if !(1..=MAX_INTERVAL_SECONDS).contains(every_seconds) {
					return Err(Error::Invalid(
						"an interval must be between one second and one year".into(),
					));
				}
				if after < anchor {
					return Ok(Some(anchor));
				}
				let elapsed = (after - anchor).num_seconds();
				let steps = elapsed / every_seconds + 1;
				Ok(Some(anchor + Duration::seconds(steps * every_seconds)))
			}
			Self::Cron {
				expression,
				time_zone,
			} => Ok(cron::Cron::parse(expression)?.next_after(cron::time_zone(time_zone)?, after)),
		}
	}
}

/// The hidden delay of every tick of one Duty, from its id, so replicas
/// and restarts agree on it.
pub fn jitter_seconds(id: Uuid) -> i64 {
	(id.as_u128() % (MAX_JITTER_SECONDS as u128 + 1)) as i64
}

/// The timing of one stored Duty.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Timing {
	pub trigger: Option<Schedule>,
	/// Where an interval counts from: registration or the last resume.
	pub anchor: DateTime<Utc>,
	pub max_lateness_seconds: i64,
}

/// What the scheduler does with a Duty whose next tick is due.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Claim {
	/// Earlier ticks folded into this one, saturated one above the history threshold.
	pub skipped: usize,
	/// The tick handled: the latest scheduled time not after `now`. Earlier
	/// ticks missed while Aidash was down are folded into it, so a Duty
	/// runs once, late, rather than once per missed tick.
	pub scheduled_at: DateTime<Utc>,
	/// Too late to run: it is recorded as skipped.
	pub late: bool,
	/// The scheduled time after it, if the trigger fires again.
	pub next: Option<DateTime<Utc>>,
}

impl Claim {
	pub fn skipped_mark(&self) -> Option<String> {
		match self.skipped {
			0 => None,
			count if count > CATCH_UP_LIMIT => {
				Some(format!("catch_up: >= {CATCH_UP_LIMIT} skipped ticks"))
			}
			count => Some(format!("catch_up: {count} skipped ticks")),
		}
	}
}

impl Timing {
	/// The first interval tick at or after a stored due time.
	pub fn scheduled_due(&self, due: DateTime<Utc>) -> Result<DateTime<Utc>> {
		let Some(Schedule::Interval { every_seconds }) = &self.trigger else {
			return Ok(due);
		};
		if !(1..=MAX_INTERVAL_SECONDS).contains(every_seconds) {
			return Err(Error::Invalid(
				"a Duty's interval must be between one second and one year".into(),
			));
		}
		if due <= self.anchor {
			return Ok(self.anchor);
		}
		let elapsed = (due - self.anchor).num_seconds();
		let preceding = self.anchor + Duration::seconds(elapsed / every_seconds * every_seconds);
		Ok(if preceding == due {
			due
		} else {
			preceding + Duration::seconds(*every_seconds)
		})
	}

	/// The tick to handle at `now`, given the stored next scheduled time.
	/// None while that time is still in the future.
	pub fn claim(&self, due: DateTime<Utc>, now: DateTime<Utc>) -> Result<Option<Claim>> {
		if due > now {
			return Ok(None);
		}
		let Some(trigger) = &self.trigger else {
			return Ok(None);
		};
		let due = self.scheduled_due(due)?;
		if due > now {
			return Ok(None);
		}
		let (scheduled_at, skipped) = match trigger {
			Schedule::Interval { every_seconds } => {
				let elapsed = (now - self.anchor).num_seconds();
				let scheduled =
					self.anchor + Duration::seconds(elapsed / every_seconds * every_seconds);
				let skipped = (scheduled - due).num_seconds() / every_seconds;
				(scheduled, skipped.min(CATCH_UP_LIMIT as i64 + 1) as usize)
			}
			Schedule::Cron {
				expression,
				time_zone,
			} => cron::Cron::parse(expression)?
				.catch_up(cron::time_zone(time_zone)?, due, now, CATCH_UP_LIMIT + 1)
				.ok_or_else(|| {
					Error::Invalid(
						"no scheduled Duty tick between the stored due time and now".into(),
					)
				})?,
		};
		let next = trigger.next_after(self.anchor, now)?;
		let tolerance = Duration::try_seconds(self.max_lateness_seconds)
			.ok_or_else(|| Error::Invalid("invalid Duty lateness duration".into()))?;
		Ok(Some(Claim {
			skipped,
			scheduled_at,
			late: now - scheduled_at > tolerance,
			next,
		}))
	}
}

#[cfg(test)]
mod tests;
