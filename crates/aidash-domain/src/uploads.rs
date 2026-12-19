//! Decisions made under the tus upload lock. Parts survive an interrupted
//! copy. The publication transaction must recheck the original snapshot.
use chrono::{DateTime, Utc};
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Assembly {
	Receiving,
	Ready,
	Verified,
	Expired,
}
#[derive(Debug, PartialEq, Eq)]
pub enum Action {
	Wait,
	Copy,
	Publish,
	Discard,
	Remove,
	Done,
}
impl Assembly {
	/// Only idle rows are eligible. The storage adapter also rechecks
	/// both predicates in the delete statement under the upload lock.
	pub fn cleanup_idle(expires: DateTime<Utc>, now: DateTime<Utc>) -> Action {
		if expires <= now {
			Self::Expired.resume(false)
		} else {
			Action::Wait
		}
	}
	pub fn observe(
		complete: bool,
		assembled: bool,
		expires: DateTime<Utc>,
		now: DateTime<Utc>,
	) -> Self {
		if expires <= now {
			Self::Expired
		} else if assembled {
			Self::Verified
		} else if complete {
			Self::Ready
		} else {
			Self::Receiving
		}
	}
	pub fn resume(self, transfer: bool) -> Action {
		match self {
			Self::Verified => Action::Done,
			Self::Expired if !transfer => Action::Remove,
			Self::Ready if !transfer => Action::Copy,
			_ => Action::Wait,
		}
	}
	pub fn copied(self, unchanged: bool) -> Action {
		if self == Self::Ready && unchanged {
			Action::Publish
		} else {
			Action::Discard
		}
	}
}
#[test]
fn cleanup_and_resume_fence_late_copies() {
	let expiry = Utc::now();
	let before = expiry - chrono::TimeDelta::seconds(1);
	let ready = Assembly::observe(true, false, expiry, before);
	assert_eq!(ready.resume(false), Action::Copy);
	assert_eq!(ready.resume(true), Action::Wait);
	assert_eq!(ready.copied(false), Action::Discard);
	assert_eq!(ready.copied(true), Action::Publish);
	let expired = Assembly::observe(true, false, expiry, expiry);
	assert_eq!(expired.resume(true), Action::Wait);
	assert_eq!(expired.resume(false), Action::Remove);
	assert_eq!(expired.copied(true), Action::Discard);
	let winner = Assembly::observe(true, true, expiry, before);
	assert_eq!(winner.resume(false), Action::Done);
	assert_eq!(winner.copied(true), Action::Discard);
}
