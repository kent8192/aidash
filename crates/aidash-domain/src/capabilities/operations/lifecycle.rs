//! A send intent is already beyond the point at which a local cancellation
//! proves non-execution. Recovery can poll or stop that writer, never start
//! another one from an uncertain outcome.
use crate::{Error, Result};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OperationState {
	Prepared,
	Submitted,
	Running,
	Cancelling,
	Completed,
	Failed,
	Cancelled,
	Withdrawn,
	Uncertain,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OperationEvent {
	Dispatch,
	/// The first send was rejected before journalling. Never infer this from
	/// a missing receipt after a retry.
	PlacementRefused,
	Cancel,
	Withdraw {
		stopped: bool,
	},
	JournalLost,
	Accepted,
	Started,
	Stopping,
	Completed,
	Failed,
	Stopped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OperationTransition {
	pub state: OperationState,
	pub never_dispatched: bool,
}

impl OperationState {
	pub const ACTIVE: [Self; 4] = [
		Self::Prepared,
		Self::Submitted,
		Self::Running,
		Self::Cancelling,
	];
	pub const SETTLED: [Self; 4] = [
		Self::Completed,
		Self::Failed,
		Self::Cancelled,
		Self::Withdrawn,
	];
	pub fn active(self) -> bool {
		Self::ACTIVE.contains(&self)
	}
	pub const fn as_str(self) -> &'static str {
		match self {
			Self::Prepared => "prepared",
			Self::Submitted => "submitted",
			Self::Running => "running",
			Self::Cancelling => "cancelling",
			Self::Completed => "completed",
			Self::Failed => "failed",
			Self::Cancelled => "cancelled",
			Self::Withdrawn => "withdrawn",
			Self::Uncertain => "uncertain",
		}
	}
	pub fn next(self, event: OperationEvent) -> Result<OperationTransition> {
		use OperationEvent as E;
		use OperationState as S;
		let state = match (self, event) {
			(S::Prepared, E::Dispatch) => S::Submitted,
			(S::Submitted, E::PlacementRefused) => S::Prepared,
			(S::Prepared, E::Cancel) => S::Cancelled,
			(S::Submitted | S::Running | S::Cancelling | S::Uncertain, E::Cancel) => S::Cancelling,
			(s, E::Withdraw { stopped }) if s.active() => {
				if stopped {
					S::Withdrawn
				} else {
					S::Cancelling
				}
			}
			(s, E::JournalLost) if s.active() => S::Uncertain,
			(S::Cancelling, E::Started | E::Accepted) => S::Cancelling,
			(S::Running, E::Accepted) => S::Running,
			(S::Submitted, E::Accepted) => S::Submitted,
			(S::Running | S::Submitted, E::Started) => S::Running,
			(S::Running | S::Submitted | S::Cancelling, E::Stopping) => S::Cancelling,
			(S::Running | S::Submitted | S::Cancelling, E::Completed) => S::Completed,
			(s, E::Failed) if s.active() => S::Failed,
			(s, E::Stopped) if s.active() => S::Cancelled,
			_ => {
				return Err(Error::Conflict(format!(
					"invalid operation transition {self:?} via {event:?}"
				)));
			}
		};
		Ok(OperationTransition {
			state,
			never_dispatched: self == S::Prepared && state == S::Cancelled,
		})
	}

	/// Convert a physical report into an event. Delayed start/queue reports
	/// cannot undo a cancellation or regress a running command to submitted.
	pub fn observed(self, report: Self, stopping: bool) -> Result<Self> {
		use OperationEvent as E;
		if self == report && !stopping {
			return Ok(self);
		}
		let event = match report {
			Self::Prepared if self == Self::Prepared => return Ok(self),
			Self::Submitted if self == Self::Prepared => E::Dispatch,
			Self::Submitted | Self::Running if stopping => E::Stopping,
			Self::Submitted => E::Accepted,
			Self::Running => E::Started,
			Self::Cancelling => E::Stopping,
			Self::Completed => E::Completed,
			Self::Failed => E::Failed,
			Self::Cancelled => E::Stopped,
			Self::Uncertain => E::JournalLost,
			_ => return Err(Error::Conflict("invalid operation observation".into())),
		};
		Ok(self.next(event)?.state)
	}
}
impl std::str::FromStr for OperationState {
	type Err = Error;
	fn from_str(value: &str) -> Result<Self> {
		serde_json::from_value(serde_json::Value::String(value.into()))
			.map_err(|_| Error::Invalid("invalid operation state".into()))
	}
}
