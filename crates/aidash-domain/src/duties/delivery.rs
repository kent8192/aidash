//! One recorded event and one receiver. The Duty lock serializes delivery
//! with starting the Task. Manual redelivery creates a separate pending row.
use super::events::{EventOutcome as Outcome, WhileBusy};
use crate::{Error, Result};
use chrono::{DateTime, Duration, Utc};
use uuid::Uuid;

/// The caller holds the receiver Duty lock and checks the original
/// (Duty, event) delivery, excluding manual redeliveries. A duplicate
/// counts toward the receipt, but must never allocate a second row.
#[derive(Debug, PartialEq, Eq)]
pub enum Intake {
	Duplicate,
	Record {
		outcome: Outcome,
		reason: Option<String>,
	},
}
impl Intake {
	pub fn observe(already_recorded: bool, depth: i32) -> Self {
		if already_recorded {
			return Self::Duplicate;
		}
		let (outcome, reason) = initial_outcome(depth);
		Self::Record { outcome, reason }
	}
}
pub fn initial_outcome(depth: i32) -> (Outcome, Option<String>) {
	if depth > super::events::MAX_CHAIN_DEPTH {
		(
			Outcome::Skipped,
			Some(super::skip::CHAIN_TOO_DEEP.to_owned()),
		)
	} else {
		(Outcome::Pending, None)
	}
}

#[derive(Debug, PartialEq, Eq)]
pub enum Delivery {
	Duplicate,
	Cancelled,
	Dispatch { hold_when_blocked: bool },
}
pub fn subscription(current: Outcome, trigger: Option<WhileBusy>) -> Delivery {
	if current != Outcome::Pending {
		return Delivery::Duplicate;
	}
	match trigger {
		None => Delivery::Cancelled,
		Some(policy) => Delivery::Dispatch {
			hold_when_blocked: policy != WhileBusy::Skip,
		},
	}
}
/// Refuse stale writes after a competing start or a cancelled subscription.
pub fn transition(from: Outcome, to: Outcome, task: Option<Uuid>) -> Result<Outcome> {
	use Outcome::*;
	let permitted = match from {
		Pending => matches!(
			to,
			Started | Delivered | Routing | Skipped | Filtered | Failed | Superseded
		),
		Routing => matches!(
			to,
			Pending | Started | Delivered | Skipped | Failed | Dropped | Acted
		),
		Started => to == Failed && task.is_some(),
		_ => false,
	};
	if !permitted
		|| (matches!(to, Started | Delivered) && task.is_none())
		|| (to == Pending && task.is_some())
	{
		return Err(Error::Conflict(
			"Duty delivery no longer owns this event".into(),
		));
	}
	Ok(to)
}
pub fn missed_start(
	from: Outcome,
	attempts: i32,
	now: DateTime<Utc>,
) -> Option<(i32, DateTime<Utc>)> {
	if from != Outcome::Pending {
		return None;
	}
	let delay = (1_i64 << attempts.clamp(0, 9)).min(300);
	Some((attempts.saturating_add(1), now + Duration::seconds(delay)))
}

#[test]
fn cancellation_or_start_ends_automatic_delivery() {
	use Outcome::*;
	let now = Utc::now();
	let task = Some(Uuid::nil());
	assert_eq!(subscription(Pending, None), Delivery::Cancelled);
	assert_eq!(
		subscription(Pending, Some(WhileBusy::All)),
		Delivery::Dispatch {
			hold_when_blocked: true
		}
	);
	assert_eq!(
		missed_start(Pending, i32::MAX, now),
		Some((i32::MAX, now + Duration::seconds(300)))
	);
	assert!(transition(Pending, Started, None).is_err());
	assert_eq!(transition(Routing, Pending, None).unwrap(), Pending);
	assert!(transition(Routing, Pending, task).is_err());
	assert!(transition(Pending, Pending, None).is_err());
	let started = transition(Pending, Started, task).unwrap();
	assert!(transition(started, Pending, None).is_err());
	for outcome in [
		started,
		transition(started, Failed, task).unwrap(),
		transition(Pending, Skipped, None).unwrap(),
		Superseded,
		Routing,
	] {
		assert_eq!(
			subscription(outcome, Some(WhileBusy::All)),
			Delivery::Duplicate
		);
		assert!(missed_start(outcome, 0, now).is_none());
		if outcome != Routing {
			assert!(transition(outcome, Started, task).is_err());
			assert!(transition(outcome, Pending, None).is_err());
		}
	}
}

#[test]
fn only_the_first_delivery_per_receiver_can_become_pending() {
	let limit = super::events::MAX_CHAIN_DEPTH;
	assert_eq!(
		Intake::observe(false, limit),
		Intake::Record {
			outcome: Outcome::Pending,
			reason: None
		}
	);
	assert_eq!(Intake::observe(true, limit), Intake::Duplicate);
	assert_eq!(
		Intake::observe(false, limit + 1),
		Intake::Record {
			outcome: Outcome::Skipped,
			reason: Some(super::skip::CHAIN_TOO_DEEP.into())
		}
	);
	assert_eq!(Intake::observe(true, limit + 1), Intake::Duplicate);
}
