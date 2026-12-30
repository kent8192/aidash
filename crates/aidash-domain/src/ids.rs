//! Identities and fences that the records of Tenants and Workspaces share.
//!
//! An id names one record and is never reused. An ordinal orders the holders or
//! editions of one thing: only the newest may act, so a write or a request that
//! carries an older one is refused wherever it arrives.
use crate::agent_result::Detail;
use crate::{Error, Result};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::fmt;
use uuid::Uuid;

macro_rules! ids {
	($($(#[$meta:meta])* $name:ident;)+) => {$(
		$(#[$meta])*
		#[derive(
			Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
		)]
		#[serde(transparent)]
		pub struct $name(Uuid);

		impl $name {
			pub const fn new(id: Uuid) -> Self {
				Self(id)
			}

			pub const fn get(self) -> Uuid {
				self.0
			}
		}

		impl From<Uuid> for $name {
			fn from(id: Uuid) -> Self {
				Self(id)
			}
		}

		impl From<$name> for Uuid {
			fn from(id: $name) -> Self {
				id.0
			}
		}

		impl From<$name> for Detail {
			fn from(id: $name) -> Self {
				Self::Id(id.0)
			}
		}

		impl std::str::FromStr for $name {
			type Err = Error;

			fn from_str(id: &str) -> Result<Self> {
				Uuid::parse_str(id)
					.map(Self)
					.map_err(|_| Error::Invalid(concat!("invalid ", stringify!($name)).into()))
			}
		}

		impl fmt::Display for $name {
			fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
				self.0.fmt(f)
			}
		}
	)+};
}

ids! {
	/// A person who can sign in. The only id here that belongs to no Tenant.
	IdentityId;
	/// What owns a Tenant Registry, its Workspaces and the money behind both (ADR 0281).
	TenantId;
	/// The boundary of Tasks, files and Memory inside a Tenant (ADR 0281).
	WorkspaceId;
	InvitationId;
	TaskId;
	RunId;
	MessageId;
	ArtifactId;
	/// A file that a person put into a Workspace, whatever its version.
	FileId;
	CandidateId;
	JudgmentId;
	/// The exclusive hold on one resource of a Task, whoever has it (ADR 0283).
	ClaimId;
	/// The one durable record of an intended external action (ADR 0283).
	OperationId;
	ConsentId;
	ConnectionId;
	/// One paid model dispatch: its reservation, its receipt and its settlement.
	AttemptId;
	NoteId;
	/// One pinned copy of a Plugin in a Tenant Registry (ADR 0286).
	PluginId;
	DutyId;
	DutyEventId;
	NoticeId;
	/// One entry in the activity of a Run (ADR 0288).
	ActivityId;
}

macro_rules! ordinals {
	($($(#[$meta:meta])* $name:ident($int:ty as $wire:literal) from $first:literal;)+) => {$(
		$(#[$meta])*
		#[derive(
			Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
		)]
		#[serde(try_from = $wire, into = $wire)]
		pub struct $name($int);

		impl $name {
			pub const FIRST: Self = Self($first);

			pub const fn get(self) -> $int {
				self.0
			}

			/// The one after this. Never wraps: a wrapped ordinal would let an old
			/// holder pass for the newest.
			pub fn next(self) -> Result<Self> {
				self.0
					.checked_add(1)
					.map(Self)
					.ok_or_else(|| Error::Conflict(concat!(stringify!($name), " is exhausted").into()))
			}
		}

		impl TryFrom<$int> for $name {
			type Error = Error;

			fn try_from(value: $int) -> Result<Self> {
				if value < $first {
					return Err(Error::Invalid(
						concat!(stringify!($name), " starts at ", $first).into(),
					));
				}
				Ok(Self(value))
			}
		}

		impl From<$name> for $int {
			fn from(value: $name) -> Self {
				value.0
			}
		}

		impl From<$name> for Detail {
			fn from(value: $name) -> Self {
				Self::from(value.0)
			}
		}

		impl fmt::Display for $name {
			fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
				self.0.fmt(f)
			}
		}
	)+};
}

ordinals! {
	/// Which holder of a Run's execution lease may write or reach the network.
	/// `FIRST` means that no worker has held it yet.
	ExecutionGeneration(i64 as "i64") from 0;
	/// Which grant of a Work Claim is the current one.
	ClaimGeneration(i64 as "i64") from 1;
	/// Which edition of a Task's Goal a submission or a verdict is about.
	GoalRevision(i32 as "i32") from 1;
}

#[cfg(test)]
mod tests {
	use super::*;
	use serde_json::json;

	#[test]
	fn ids_and_ordinals_are_plain_values_on_the_wire() {
		let id = Uuid::from_u128(7);
		assert_eq!(serde_json::to_value(TaskId::new(id)).unwrap(), json!(id));
		assert_eq!(id.to_string().parse::<RunId>().unwrap(), RunId::new(id));
		assert_eq!(serde_json::to_value(GoalRevision::FIRST).unwrap(), json!(1));
	}

	#[test]
	fn an_ordinal_below_its_first_value_is_refused_at_the_boundary() {
		assert!(serde_json::from_value::<GoalRevision>(json!(0)).is_err());
		assert!(serde_json::from_value::<ExecutionGeneration>(json!(-1)).is_err());
		assert!(serde_json::from_value::<ClaimGeneration>(json!(0)).is_err());
	}

	#[test]
	fn an_exhausted_ordinal_refuses_instead_of_wrapping() {
		let last = ExecutionGeneration::try_from(i64::MAX).unwrap();
		assert!(matches!(last.next(), Err(Error::Conflict(_))));
		assert!(ExecutionGeneration::FIRST.next().unwrap() > ExecutionGeneration::FIRST);
	}
}
