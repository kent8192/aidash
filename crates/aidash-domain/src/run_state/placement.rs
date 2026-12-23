//! A placement retry continues the same admitted operation. Its ticket is
//! renewed on each collision so a delayed release cannot wake a later attempt.
use crate::Run;
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PlacementWait {
	pub space: Uuid,
	pub operation: String,
	pub ticket: Uuid,
	pub since: DateTime<Utc>,
	pub retry_at: DateTime<Utc>,
	pub collisions: u64,
	pub warned_at: Option<DateTime<Utc>>,
	pub released_at: Option<DateTime<Utc>>,
}

impl PlacementWait {
	pub const REDISCOVERY: Duration = Duration::seconds(5);

	/// Lease acquisition increments the Run revision, even on an unchanged
	/// call. Use the persisted response and invocation coordinates instead.
	pub fn operation(run: &Run) -> String {
		if let Ok(tool) = run.state.tool() {
			format!(
				"{}:{}:{}:{:?}:{}:{}",
				run.id,
				tool.response_epoch,
				tool.cursor,
				tool.approval,
				tool.connection.as_ref().map_or(0, |call| call.attempt),
				tool.mcp
					.as_ref()
					.map_or(0, |round| round.continuation_sends)
			)
		} else {
			format!("{}:{}:{}", run.id, run.phase().as_str(), run.step)
		}
	}

	pub fn blocked(
		previous: Option<&Self>,
		operation: String,
		space: Uuid,
		ticket: Uuid,
		now: DateTime<Utc>,
	) -> Self {
		let previous = previous.filter(|old| old.space == space && old.operation == operation);
		let collisions = previous.map_or(1, |old| old.collisions.saturating_add(1));
		Self {
			operation,
			space,
			ticket,
			collisions,
			since: previous.map_or(now, |old| old.since),
			retry_at: now
				+ if collisions < 3 {
					Duration::seconds(1)
				} else {
					Self::REDISCOVERY
				},
			warned_at: previous.and_then(|old| old.warned_at),
			released_at: None,
		}
	}

	pub fn parked(&self) -> bool {
		self.collisions >= 3
	}

	pub fn due(&self) -> DateTime<Utc> {
		self.released_at
			.map_or(self.retry_at, |at| at.min(self.retry_at))
	}

	pub fn warning_due(&self, now: DateTime<Utc>) -> bool {
		now - self.warned_at.unwrap_or(self.since) >= Duration::minutes(1)
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn placement_age_survives_skips_and_resets_for_a_new_operation() {
		let start = DateTime::UNIX_EPOCH;
		let space = Uuid::nil();
		let mut wait = None;
		for (second, delay) in [(0, 1), (1, 1), (2, 5), (59, 5)] {
			let now = start + Duration::seconds(second);
			let next = PlacementWait::blocked(
				wait.as_ref(),
				"first".into(),
				space,
				Uuid::from_u128(second as u128),
				now,
			);
			assert_eq!(next.since, start);
			assert_eq!(next.due(), now + Duration::seconds(delay));
			assert!(!next.warning_due(now));
			wait = Some(next);
		}
		let now = start + Duration::minutes(1);
		let mut wait = wait.unwrap();
		assert!(wait.warning_due(now));
		wait.warned_at = Some(now);
		assert!(!wait.warning_due(now + Duration::seconds(59)));
		assert!(wait.warning_due(now + Duration::minutes(1)));
		for (name, target) in [("next", space), ("first", Uuid::from_u128(2))] {
			let fresh =
				PlacementWait::blocked(Some(&wait), name.into(), target, Uuid::from_u128(3), now);
			assert_eq!(fresh.since, now);
			assert_eq!(fresh.collisions, 1);
			assert_eq!(fresh.warned_at, None);
		}
	}
}
