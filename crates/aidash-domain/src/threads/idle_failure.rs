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
	/// When the Root Task most recently entered failed, recorded on the
	/// conducted Thread. A reopen clears it, so the next failure starts a
	/// fresh stay. `None` when no failure is recorded.
	pub root_failed_at: Option<DateTime<Utc>>,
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
	/// When the Thread would close, if the rule applies to it at all. The 30
	/// days count from the later of the Root's failure and the last write, so
	/// a Thread that failed recently is never closed because it has an older
	/// write, and writing restarts the clock.
	pub fn closes_at(&self) -> Option<DateTime<Utc>> {
		if self.root != TaskStatus::Failed || self.waiting_for_person {
			return None;
		}
		let failed_at = self.root_failed_at?;
		Some(failed_at.max(self.last_write) + Duration::days(IDLE_DAYS))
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

	fn failed(
		failed_days: i64,
		written_days: i64,
		waiting_for_person: bool,
	) -> (IdleFailure, DateTime<Utc>) {
		let now = Utc::now();
		(
			IdleFailure {
				root: TaskStatus::Failed,
				root_failed_at: Some(now - Duration::days(failed_days)),
				last_write: now - Duration::days(written_days),
				waiting_for_person,
			},
			now,
		)
	}

	#[rstest]
	#[case::fresh(0, 0, Decision::Keep)]
	#[case::before_notice(22, 22, Decision::Keep)]
	#[case::closed_at_thirty(30, 30, Decision::Close)]
	#[case::long_idle(400, 400, Decision::Close)]
	fn a_failed_thread_closes_after_thirty_idle_days(
		#[case] failed_days: i64,
		#[case] written_days: i64,
		#[case] expected: Decision,
	) {
		let (state, now) = failed(failed_days, written_days, false);
		assert_eq!(state.decide(now), expected);
	}

	#[rstest]
	#[case(23)]
	#[case(29)]
	fn the_card_gives_notice_in_the_last_seven_days(#[case] days: i64) {
		let (state, now) = failed(days, days, false);
		assert_eq!(
			state.decide(now),
			Decision::Notice {
				closes_at: state.root_failed_at.unwrap() + Duration::days(IDLE_DAYS)
			}
		);
	}

	/// A recent failure is not old just because the Thread has an older write.
	#[test]
	fn a_recent_failure_is_not_closed_because_an_older_write_exists() {
		let (state, now) = failed(2, 200, false);
		assert_eq!(state.decide(now), Decision::Keep);
	}

	/// The 30 days count from the failure, so nobody writing does not close a
	/// Thread that failed after its last write.
	#[test]
	fn the_stay_starts_at_the_root_failure_not_the_last_write() {
		let (state, now) = failed(40, 100, false);
		assert_eq!(state.decide(now), Decision::Close);
		let (notice, now) = failed(25, 100, false);
		assert_eq!(
			notice.decide(now),
			Decision::Notice {
				closes_at: notice.root_failed_at.unwrap() + Duration::days(IDLE_DAYS)
			}
		);
	}

	/// Any write after the failure restarts the 30 days.
	#[test]
	fn a_write_after_the_failure_restarts_the_thirty_days() {
		let (state, now) = failed(40, 3, false);
		assert_eq!(state.decide(now), Decision::Keep);
	}

	/// A reopen clears the recorded failure, so a Root that fails again after
	/// it starts a fresh 30 days instead of closing at once.
	#[test]
	fn a_root_without_a_recorded_failure_is_kept() {
		let now = Utc::now();
		let state = IdleFailure {
			root: TaskStatus::Failed,
			root_failed_at: None,
			last_write: now - Duration::days(400),
			waiting_for_person: false,
		};
		assert_eq!(state.closes_at(), None);
		assert_eq!(state.decide(now), Decision::Keep);
	}

	#[test]
	fn a_thread_waiting_on_a_person_is_never_closed_this_way() {
		let (state, now) = failed(400, 400, true);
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
			root_failed_at: Some(now - Duration::days(400)),
			last_write: now - Duration::days(400),
			waiting_for_person: false,
		};
		assert_eq!(state.decide(now), Decision::Keep);
	}
}
