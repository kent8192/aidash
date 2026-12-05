//! A conducted Thread whose Root Task failed and that nobody has written in
//! for a while is closed as abandoned (#1271 decision 4). Without this rule a
//! failed Thread never closes, so its archive and deletion never start.
use crate::TaskStatus;
use chrono::{DateTime, Duration, Utc};

/// How long a failed Thread may stay idle before it is closed.
pub const IDLE_DAYS: i64 = 30;
/// How long before closing the Card says that it will close.
pub const NOTICE_DAYS: i64 = 7;
/// Recorded as the abandonment reason of every Task the rule closes.
pub const REASON: &str =
	"The Root Task stayed failed for 30 days with nobody writing in the Thread.";

/// What the host knows about one open conducted Thread.
#[derive(Debug, Clone, Copy)]
pub struct IdleFailure {
	pub root: TaskStatus,
	/// The latest write anywhere in the Card: the Thread and its nested Threads.
	pub last_write: DateTime<Utc>,
	/// An open question or approval waits on a person ("your turn").
	pub waiting_for_person: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
	/// The rule does not apply, or not yet within the notice period.
	Keep,
	/// The Card shows that the Thread closes at this time unless someone writes.
	Notice { closes_at: DateTime<Utc> },
	/// Close the Thread now by abandoning its Root Task.
	Close,
}

impl IdleFailure {
	/// When the Thread would close, if the rule applies to it at all.
	pub fn closes_at(&self) -> Option<DateTime<Utc>> {
		(self.root == TaskStatus::Failed && !self.waiting_for_person)
			.then(|| self.last_write + Duration::days(IDLE_DAYS))
	}

	pub fn decide(&self, now: DateTime<Utc>) -> Decision {
		match self.closes_at() {
			Some(at) if at <= now => Decision::Close,
			Some(at) if at - Duration::days(NOTICE_DAYS) <= now => {
				Decision::Notice { closes_at: at }
			}
			_ => Decision::Keep,
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use rstest::rstest;

	fn failed(idle_days: i64, waiting_for_person: bool) -> (IdleFailure, DateTime<Utc>) {
		let now = Utc::now();
		(
			IdleFailure {
				root: TaskStatus::Failed,
				last_write: now - Duration::days(idle_days),
				waiting_for_person,
			},
			now,
		)
	}

	#[rstest]
	#[case::fresh(0, Decision::Keep)]
	#[case::before_notice(22, Decision::Keep)]
	#[case::closed_at_thirty(30, Decision::Close)]
	#[case::long_idle(400, Decision::Close)]
	fn a_failed_thread_closes_after_thirty_idle_days(
		#[case] days: i64,
		#[case] expected: Decision,
	) {
		let (state, now) = failed(days, false);
		assert_eq!(state.decide(now), expected);
	}

	#[rstest]
	#[case(23)]
	#[case(29)]
	fn the_card_gives_notice_in_the_last_seven_days(#[case] days: i64) {
		let (state, now) = failed(days, false);
		assert_eq!(
			state.decide(now),
			Decision::Notice {
				closes_at: state.last_write + Duration::days(IDLE_DAYS)
			}
		);
	}

	#[test]
	fn a_thread_waiting_on_a_person_is_never_closed_this_way() {
		let (state, now) = failed(400, true);
		assert_eq!(state.closes_at(), None);
		assert_eq!(state.decide(now), Decision::Keep);
	}

	#[rstest]
	#[case(TaskStatus::Open)]
	#[case(TaskStatus::Running)]
	#[case(TaskStatus::Blocked)]
	#[case(TaskStatus::Completed)]
	#[case(TaskStatus::Abandoned)]
	fn only_a_failed_root_is_closed_this_way(#[case] root: TaskStatus) {
		let now = Utc::now();
		let state = IdleFailure {
			root,
			last_write: now - Duration::days(400),
			waiting_for_person: false,
		};
		assert_eq!(state.decide(now), Decision::Keep);
	}
}
