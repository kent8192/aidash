//! Finite domain states shared by business rules and persistence.

use reinhardt::ModelEnum;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize, ModelEnum)]
#[model_enum(repr = "string")]
pub enum AtomicCoordinatorDecision {
	#[default]
	#[model_enum(value = "COMMIT")]
	#[serde(rename = "COMMIT")]
	Commit,
	#[model_enum(value = "ABORT")]
	#[serde(rename = "ABORT")]
	Abort,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize, ModelEnum)]
#[model_enum(repr = "string")]
pub enum AtomicHistoryRole {
	#[default]
	#[model_enum(value = "coordinator")]
	#[serde(rename = "coordinator")]
	Coordinator,
	#[model_enum(value = "participant")]
	#[serde(rename = "participant")]
	Participant,
	#[model_enum(value = "trust")]
	#[serde(rename = "trust")]
	Trust,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize, ModelEnum)]
#[model_enum(repr = "string")]
pub enum AtomicParticipantPhase {
	#[default]
	#[model_enum(value = "RESERVED")]
	#[serde(rename = "RESERVED")]
	Reserved,
	#[model_enum(value = "PREPARED")]
	#[serde(rename = "PREPARED")]
	Prepared,
	#[model_enum(value = "APPLIED")]
	#[serde(rename = "APPLIED")]
	Applied,
	#[model_enum(value = "COMMITTED")]
	#[serde(rename = "COMMITTED")]
	Committed,
	#[model_enum(value = "ABORTED")]
	#[serde(rename = "ABORTED")]
	Aborted,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize, ModelEnum)]
#[model_enum(repr = "string")]
pub enum AtomicVotePhase {
	#[default]
	#[model_enum(value = "PENDING")]
	#[serde(rename = "PENDING")]
	Pending,
	#[model_enum(value = "RESERVED")]
	#[serde(rename = "RESERVED")]
	Reserved,
	#[model_enum(value = "PREPARED")]
	#[serde(rename = "PREPARED")]
	Prepared,
	#[model_enum(value = "APPLIED")]
	#[serde(rename = "APPLIED")]
	Applied,
	#[model_enum(value = "COMMITTED")]
	#[serde(rename = "COMMITTED")]
	Committed,
	#[model_enum(value = "ABORTED")]
	#[serde(rename = "ABORTED")]
	Aborted,
}

impl AtomicParticipantPhase {
	pub(crate) fn as_str(&self) -> &'static str {
		match self {
			Self::Reserved => "RESERVED",
			Self::Prepared => "PREPARED",
			Self::Applied => "APPLIED",
			Self::Committed => "COMMITTED",
			Self::Aborted => "ABORTED",
		}
	}
}

use aidash_domain::transactions::{
	coordination::{ParticipantPhase, VotePhase},
	management::HistoryPhase,
};
impl From<AtomicParticipantPhase> for ParticipantPhase {
	fn from(value: AtomicParticipantPhase) -> Self {
		match value {
			AtomicParticipantPhase::Reserved => Self::Reserved,
			AtomicParticipantPhase::Prepared => Self::Prepared,
			AtomicParticipantPhase::Applied => Self::Applied,
			AtomicParticipantPhase::Committed => Self::Committed,
			AtomicParticipantPhase::Aborted => Self::Aborted,
		}
	}
}
impl From<AtomicVotePhase> for VotePhase {
	fn from(value: AtomicVotePhase) -> Self {
		match value {
			AtomicVotePhase::Pending => Self::Pending,
			AtomicVotePhase::Reserved => Self::Reserved,
			AtomicVotePhase::Prepared => Self::Prepared,
			AtomicVotePhase::Applied => Self::Applied,
			AtomicVotePhase::Committed => Self::Committed,
			AtomicVotePhase::Aborted => Self::Aborted,
		}
	}
}
impl From<ParticipantPhase> for AtomicVotePhase {
	fn from(value: ParticipantPhase) -> Self {
		match value {
			ParticipantPhase::Reserved => Self::Reserved,
			ParticipantPhase::Prepared => Self::Prepared,
			ParticipantPhase::Applied => Self::Applied,
			ParticipantPhase::Committed => Self::Committed,
			ParticipantPhase::Aborted => Self::Aborted,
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
	Default,
	reinhardt::ModelEnum,
)]
#[model_enum(repr = "string")]
pub enum AtomicHistoryPhase {
	#[default]
	#[model_enum(value = "PENDING")]
	#[serde(rename = "PENDING")]
	Pending,
	#[model_enum(value = "COMMIT")]
	#[serde(rename = "COMMIT")]
	Commit,
	#[model_enum(value = "ABORT")]
	#[serde(rename = "ABORT")]
	Abort,
	#[model_enum(value = "VISIBLE")]
	#[serde(rename = "VISIBLE")]
	Visible,
	#[model_enum(value = "COMPLETE")]
	#[serde(rename = "COMPLETE")]
	Complete,
	#[model_enum(value = "RESERVED")]
	#[serde(rename = "RESERVED")]
	Reserved,
	#[model_enum(value = "PREPARED")]
	#[serde(rename = "PREPARED")]
	Prepared,
	#[model_enum(value = "APPLIED")]
	#[serde(rename = "APPLIED")]
	Applied,
	#[model_enum(value = "COMMITTED")]
	#[serde(rename = "COMMITTED")]
	Committed,
	#[model_enum(value = "ABORTED")]
	#[serde(rename = "ABORTED")]
	Aborted,
}
impl AtomicHistoryPhase {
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
impl From<AtomicHistoryPhase> for HistoryPhase {
	fn from(value: AtomicHistoryPhase) -> Self {
		match value {
			AtomicHistoryPhase::Pending => Self::Pending,
			AtomicHistoryPhase::Commit => Self::Commit,
			AtomicHistoryPhase::Abort => Self::Abort,
			AtomicHistoryPhase::Visible => Self::Visible,
			AtomicHistoryPhase::Complete => Self::Complete,
			AtomicHistoryPhase::Reserved => Self::Reserved,
			AtomicHistoryPhase::Prepared => Self::Prepared,
			AtomicHistoryPhase::Applied => Self::Applied,
			AtomicHistoryPhase::Committed => Self::Committed,
			AtomicHistoryPhase::Aborted => Self::Aborted,
		}
	}
}
