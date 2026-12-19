//! Transaction inspection facts, independent of persistence or HTTP.
use super::{authority::Status, coordination::Vote};
use chrono::{DateTime, Utc};
use uuid::Uuid;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct History {
	pub sequence: i64,
	pub transaction_id: Uuid,
	pub role: String,
	pub phase: HistoryPhase,
	pub detail: String,
	pub created_at: DateTime<Utc>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Details {
	pub transaction: Status,
	pub participants: Vec<Vote>,
	pub history: Vec<History>,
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
pub enum HistoryPhase {
	#[serde(rename = "PENDING")]
	Pending,
	#[serde(rename = "COMMIT")]
	Commit,
	#[serde(rename = "ABORT")]
	Abort,
	#[serde(rename = "VISIBLE")]
	Visible,
	#[serde(rename = "COMPLETE")]
	Complete,
	#[serde(rename = "RESERVED")]
	Reserved,
	#[serde(rename = "PREPARED")]
	Prepared,
	#[serde(rename = "APPLIED")]
	Applied,
	#[serde(rename = "COMMITTED")]
	Committed,
	#[serde(rename = "ABORTED")]
	Aborted,
}
impl HistoryPhase {
	pub fn as_str(self) -> &'static str {
		match self {
			Self::Pending => "PENDING",
			Self::Commit => "COMMIT",
			Self::Abort => "ABORT",
			Self::Visible => "VISIBLE",
			Self::Complete => "COMPLETE",
			Self::Reserved => "RESERVED",
			Self::Prepared => "PREPARED",
			Self::Applied => "APPLIED",
			Self::Committed => "COMMITTED",
			Self::Aborted => "ABORTED",
		}
	}
}
impl From<super::CoordinatorPhase> for HistoryPhase {
	fn from(value: super::CoordinatorPhase) -> Self {
		match value {
			super::CoordinatorPhase::Pending => Self::Pending,
			super::CoordinatorPhase::Commit => Self::Commit,
			super::CoordinatorPhase::Abort => Self::Abort,
			super::CoordinatorPhase::Visible => Self::Visible,
			super::CoordinatorPhase::Complete => Self::Complete,
		}
	}
}
impl From<super::coordination::ParticipantPhase> for HistoryPhase {
	fn from(value: super::coordination::ParticipantPhase) -> Self {
		match value {
			super::coordination::ParticipantPhase::Reserved => Self::Reserved,
			super::coordination::ParticipantPhase::Prepared => Self::Prepared,
			super::coordination::ParticipantPhase::Applied => Self::Applied,
			super::coordination::ParticipantPhase::Committed => Self::Committed,
			super::coordination::ParticipantPhase::Aborted => Self::Aborted,
		}
	}
}
