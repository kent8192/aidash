//! Only the approval kinds of the shared core_records table use this protocol.
use super::Record;
use crate::{Error, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalState {
	Pending,
	AwaitingHome,
	Approved,
	Consumed,
	Denied,
	Revoked,
	Closed,
	Expired,
	Blocked,
	/// A grant retains its own expiration time.
	Active,
	/// An outbound read has an intent and a receipt.
	Attempted,
	Completed,
	Failed,
	Uncertain,
}
#[derive(Debug, Clone, Copy)]
pub enum ApprovalEvent {
	Allow,
	Deny,
	Close,
	Revoke,
	Attempt,
	Complete,
	Consume {
		now: DateTime<Utc>,
		expires_at: Option<DateTime<Utc>>,
		authorized: bool,
	},
}

impl ApprovalState {
	pub const fn as_str(self) -> &'static str {
		match self {
			Self::Pending => "pending",
			Self::AwaitingHome => "awaiting_home",
			Self::Approved => "approved",
			Self::Consumed => "consumed",
			Self::Denied => "denied",
			Self::Revoked => "revoked",
			Self::Closed => "closed",
			Self::Expired => "expired",
			Self::Blocked => "blocked",
			Self::Active => "active",
			Self::Attempted => "attempted",
			Self::Completed => "completed",
			Self::Failed => "failed",
			Self::Uncertain => "uncertain",
		}
	}
	pub fn next(self, event: ApprovalEvent) -> Result<Self> {
		use ApprovalEvent as E;
		use ApprovalState as S;
		Ok(match (self, event) {
			(S::Pending | S::AwaitingHome, E::Allow) => S::Approved,
			(S::Pending | S::AwaitingHome, E::Deny) => S::Denied,
			(S::Pending | S::Approved, E::Close) => S::Closed,
			(_, E::Revoke) => S::Revoked,
			(
				S::Approved,
				E::Consume {
					now,
					expires_at,
					authorized,
				},
			) => {
				if expires_at.is_none_or(|at| at <= now) {
					S::Expired
				} else if !authorized {
					S::Revoked
				} else {
					S::Consumed
				}
			}
			(S::Approved, E::Attempt) => S::Attempted,
			(S::Attempted, E::Complete) => S::Completed,
			_ => return Err(Error::Conflict("APPROVAL_STALE_OR_EXPIRED".into())),
		})
	}
	/// A direct permission or grant covers exactly the creating call.
	pub fn for_new_call(self) -> Self {
		if self == Self::Approved {
			Self::Consumed
		} else {
			self
		}
	}
}
impl std::str::FromStr for ApprovalState {
	type Err = Error;
	fn from_str(value: &str) -> Result<Self> {
		serde_json::from_value(serde_json::Value::String(value.into()))
			.map_err(|_| Error::Invalid("invalid approval state".into()))
	}
}
impl Record {
	pub fn approval_state(&self) -> Result<ApprovalState> {
		self.state.parse()
	}
	pub fn apply_approval(&mut self, event: ApprovalEvent) -> Result<()> {
		self.state = self.approval_state()?.next(event)?.as_str().into();
		Ok(())
	}
}
