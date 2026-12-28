//! Generation admission and retirement. SQL still stores preparation
//! separately so a prepared subject can be retired even before activation.
use super::{remote::Finalization, requests::Request};
use crate::{Error, Result};

#[derive(
	Clone,
	Copy,
	Debug,
	PartialEq,
	Eq,
	Hash,
	serde::Serialize,
	serde::Deserialize,
	schemars::JsonSchema,
)]
pub enum GenerationRequestStatus {
	#[serde(rename = "PENDING_APPROVAL")]
	PendingApproval,
	#[serde(rename = "QUEUED")]
	Queued,
	#[serde(rename = "ACTIVE")]
	Active,
	#[serde(rename = "COMPLETED")]
	Completed,
	#[serde(rename = "DENIED")]
	Denied,
	#[serde(rename = "STOPPED")]
	Stopped,
	#[serde(rename = "EXPIRED")]
	Expired,
	#[serde(rename = "FAILED")]
	Failed,
	#[serde(rename = "DELETED")]
	Deleted,
}
impl GenerationRequestStatus {
	pub fn as_str(self) -> &'static str {
		match self {
			Self::PendingApproval => "PENDING_APPROVAL",
			Self::Queued => "QUEUED",
			Self::Active => "ACTIVE",
			Self::Completed => "COMPLETED",
			Self::Denied => "DENIED",
			Self::Stopped => "STOPPED",
			Self::Expired => "EXPIRED",
			Self::Failed => "FAILED",
			Self::Deleted => "DELETED",
		}
	}
}

#[derive(
	Clone,
	Copy,
	Debug,
	PartialEq,
	Eq,
	Hash,
	serde::Serialize,
	serde::Deserialize,
	schemars::JsonSchema,
)]
pub enum DispatchState {
	#[serde(rename = "PREPARING")]
	Preparing,
	#[serde(rename = "DISPATCHED")]
	Dispatched,
	#[serde(rename = "ABORTED")]
	Aborted,
	#[serde(rename = "SETTLED")]
	Settled,
}
impl DispatchState {
	pub fn as_str(self) -> &'static str {
		match self {
			Self::Preparing => "PREPARING",
			Self::Dispatched => "DISPATCHED",
			Self::Aborted => "ABORTED",
			Self::Settled => "SETTLED",
		}
	}
}

use GenerationRequestStatus as Status;
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
	PendingApproval,
	Queued,
	Prepared,
	Active,
	Terminal(Status),
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Effects {
	pub release_quota: bool,
	pub cancel_runs: bool,
	pub retire_authority: bool,
}
impl Status {
	pub fn phase(self, prepared: bool) -> Phase {
		match self {
			Self::PendingApproval => Phase::PendingApproval,
			Self::Queued if prepared => Phase::Prepared,
			Self::Queued => Phase::Queued,
			Self::Active => Phase::Active,
			terminal => Phase::Terminal(terminal),
		}
	}
	pub fn parse(raw: &str) -> Result<Self> {
		serde_json::from_value(serde_json::Value::String(raw.into()))
			.map_err(|_| Error::UnsupportedState(format!("unknown generation status {raw}")))
	}
}
impl Request {
	pub fn phase(&self) -> Phase {
		self.status.phase(self.prepared)
	}
	pub fn mark_prepared(&mut self) -> Result<()> {
		if self.phase() != Phase::Queued {
			return Err(Error::Conflict(
				"generation is not awaiting preparation".into(),
			));
		}
		self.prepared = true;
		Ok(())
	}
	pub fn prepared_executor(&self) -> bool {
		self.prepared && matches!(self.phase(), Phase::Prepared | Phase::Active)
	}
}
impl Phase {
	pub fn transition(self, to: Status, quota_released: bool) -> Result<Effects> {
		use GenerationRequestStatus::*;
		let allowed = match (self, to) {
			// Node deletion can find a terminal request whose unused quota
			// still needs settlement. Only that exact decision is replayable.
			(Self::Terminal(old), new) if old == new && !quota_released => true,
			(Self::Terminal(old), Deleted) => old != Deleted,
			(Self::Terminal(_), _) => false,
			(Self::PendingApproval, Queued | Denied) => true,
			(Self::Queued | Self::Prepared, Active) => true,
			(_, Completed | Stopped | Expired | Failed) => true,
			_ => false,
		};
		if !allowed {
			return Err(Error::Conflict(
				"invalid generation state transition".into(),
			));
		}
		let terminal = matches!(to.phase(false), Self::Terminal(_));
		Ok(Effects {
			release_quota: terminal && !quota_released,
			retire_authority: terminal,
			cancel_runs: matches!(to, Stopped | Expired | Deleted),
		})
	}
}
impl DispatchState {
	/// Expected and resulting CAS values. A dispatched attempt must settle,
	/// never refund through the stale preparation abort path.
	pub fn finalization(result: &Finalization) -> (Self, Self) {
		match result {
			Finalization::Aborted {} => (Self::Preparing, Self::Aborted),
			Finalization::Settled { .. } => (Self::Dispatched, Self::Settled),
		}
	}
}
#[test]
fn every_terminal_path_retires_and_releases_once() {
	use GenerationRequestStatus::*;
	for (to, cancel) in [
		(Completed, false),
		(Denied, false),
		(Stopped, true),
		(Expired, true),
		(Failed, false),
		(Deleted, true),
	] {
		let source = match to {
			Denied => Phase::PendingApproval,
			Deleted => Phase::Terminal(Completed),
			_ => Phase::Prepared,
		};
		for released in [true, false] {
			assert_eq!(
				source.transition(to, released).unwrap(),
				Effects {
					release_quota: !released,
					retire_authority: true,
					cancel_runs: cancel
				}
			);
		}
		assert!(to.phase(true).transition(Active, true).is_err());
		assert!(to.phase(true).transition(to, false).unwrap().release_quota);
		assert!(to.phase(true).transition(to, true).is_err());
	}
	assert_eq!(
		DispatchState::finalization(&Finalization::Aborted {}),
		(DispatchState::Preparing, DispatchState::Aborted)
	);
}

#[derive(
	Clone,
	Copy,
	Debug,
	PartialEq,
	Eq,
	Hash,
	serde::Serialize,
	serde::Deserialize,
	schemars::JsonSchema,
)]
pub enum ReservationState {
	#[serde(rename = "RESERVED")]
	Reserved,
	#[serde(rename = "SETTLED")]
	Settled,
	#[serde(rename = "RELEASED")]
	Released,
}
impl ReservationState {
	pub fn as_str(self) -> &'static str {
		match self {
			Self::Reserved => "RESERVED",
			Self::Settled => "SETTLED",
			Self::Released => "RELEASED",
		}
	}
}
impl ReservationState {
	pub fn parse(s: &str) -> Result<Self> {
		serde_json::from_value(serde_json::Value::String(s.to_owned()))
			.map_err(|_| Error::UnsupportedState("unknown generation reservation state".into()))
	}
}

impl std::fmt::Display for GenerationRequestStatus {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str(self.as_str())
	}
}
