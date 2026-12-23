//! ADR 0235. A publish never buys an existing Pod another day.
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct BaseUpdate {
	pub pod_uid: Uuid,
	pub first_update_detected_at: i64,
	pub update_deadline: i64,
	pub replace: bool,
}

impl BaseUpdate {
	pub fn observe(
		previous: Option<Self>,
		pod_uid: Uuid,
		now: i64,
		earlier_detection: Option<i64>,
		urgent: bool,
		timed_background: bool,
	) -> Self {
		let prior = previous.filter(|p| p.pod_uid == pod_uid);
		let first = earlier_detection
			.unwrap_or(now)
			.min(now)
			.min(prior.map_or(now, |p| p.first_update_detected_at));
		let deadline = first.saturating_add(86400);
		Self {
			pod_uid,
			first_update_detected_at: first,
			update_deadline: deadline,
			replace: urgent
				|| !timed_background
				|| now >= deadline
				|| prior.is_some_and(|p| p.replace),
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_second_publish_cannot_extend_a_uid_or_override_an_urgent_stop() {
		let uid = Uuid::nil();
		let first = BaseUpdate::observe(None, uid, 110, Some(100), false, true);
		let next = BaseUpdate::observe(Some(first), uid, 86499, None, false, true);
		assert!(!next.replace);
		assert_eq!(next.update_deadline, 86500);
		assert!(BaseUpdate::observe(Some(next), uid, 86500, None, false, true).replace);
		assert!(BaseUpdate::observe(None, uid, 100, None, false, false).replace);
		let urgent = BaseUpdate::observe(Some(first), uid, 120, None, true, true);
		assert!(urgent.replace);
		assert!(BaseUpdate::observe(Some(urgent), uid, 130, None, false, true).replace);
		assert!(
			!BaseUpdate::observe(Some(urgent), Uuid::from_u128(1), 130, None, false, true).replace
		);
	}
}
