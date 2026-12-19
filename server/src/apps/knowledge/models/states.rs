//! Finite domain states shared by business rules and persistence.

use reinhardt::ModelEnum;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize, ModelEnum)]
#[model_enum(repr = "string")]
pub enum SemanticEntryState {
	#[default]
	#[model_enum(value = "PENDING")]
	#[serde(rename = "PENDING")]
	Pending,
	#[model_enum(value = "READY")]
	#[serde(rename = "READY")]
	Ready,
	#[model_enum(value = "ERROR")]
	#[serde(rename = "ERROR")]
	Error,
	#[model_enum(value = "UNSUPPORTED")]
	#[serde(rename = "UNSUPPORTED")]
	Unsupported,
	#[model_enum(value = "REVOKED")]
	#[serde(rename = "REVOKED")]
	Revoked,
	#[model_enum(value = "DELETED")]
	#[serde(rename = "DELETED")]
	Deleted,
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
pub enum CleanupState {
	#[default]
	#[model_enum(value = "pending")]
	#[serde(rename = "pending")]
	Pending,
	#[model_enum(value = "purged")]
	#[serde(rename = "purged")]
	Purged,
	#[model_enum(value = "failed")]
	#[serde(rename = "failed")]
	Failed,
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
pub enum CandidateState {
	#[default]
	#[model_enum(value = "pending")]
	#[serde(rename = "pending")]
	Pending,
	#[model_enum(value = "admitted")]
	#[serde(rename = "admitted")]
	Admitted,
	#[model_enum(value = "rejected")]
	#[serde(rename = "rejected")]
	Rejected,
	#[model_enum(value = "invalidated")]
	#[serde(rename = "invalidated")]
	Invalidated,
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
pub enum ModelAttempt {
	#[default]
	#[model_enum(value = "pending")]
	#[serde(rename = "pending")]
	Pending,
	#[model_enum(value = "complete")]
	#[serde(rename = "complete")]
	Complete,
	#[model_enum(value = "purged")]
	#[serde(rename = "purged")]
	Purged,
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
pub enum EngineState {
	#[default]
	#[model_enum(value = "pending")]
	#[serde(rename = "pending")]
	Pending,
	#[model_enum(value = "running")]
	#[serde(rename = "running")]
	Running,
	#[model_enum(value = "complete")]
	#[serde(rename = "complete")]
	Complete,
	#[model_enum(value = "blocked")]
	#[serde(rename = "blocked")]
	Blocked,
	#[model_enum(value = "failed")]
	#[serde(rename = "failed")]
	Failed,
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
pub enum EmbeddingState {
	#[default]
	#[model_enum(value = "sending")]
	#[serde(rename = "sending")]
	Sending,
	#[model_enum(value = "uncertain")]
	#[serde(rename = "uncertain")]
	Uncertain,
	#[model_enum(value = "approved")]
	#[serde(rename = "approved")]
	Approved,
	#[model_enum(value = "consumed")]
	#[serde(rename = "consumed")]
	Consumed,
	#[model_enum(value = "declined")]
	#[serde(rename = "declined")]
	Declined,
	#[model_enum(value = "saved")]
	#[serde(rename = "saved")]
	Saved,
	#[model_enum(value = "reconciled")]
	#[serde(rename = "reconciled")]
	Reconciled,
}
impl From<aidash_domain::semantic::embedding_attempt::EmbeddingState> for EmbeddingState {
	fn from(value: aidash_domain::semantic::embedding_attempt::EmbeddingState) -> Self {
		match value {
			aidash_domain::semantic::embedding_attempt::EmbeddingState::Sending => Self::Sending,
			aidash_domain::semantic::embedding_attempt::EmbeddingState::Uncertain => {
				Self::Uncertain
			}
			aidash_domain::semantic::embedding_attempt::EmbeddingState::Approved => Self::Approved,
			aidash_domain::semantic::embedding_attempt::EmbeddingState::Consumed => Self::Consumed,
			aidash_domain::semantic::embedding_attempt::EmbeddingState::Declined => Self::Declined,
			aidash_domain::semantic::embedding_attempt::EmbeddingState::Saved => Self::Saved,
			aidash_domain::semantic::embedding_attempt::EmbeddingState::Reconciled => {
				Self::Reconciled
			}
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
pub enum RemoteOperation {
	#[default]
	#[model_enum(value = "PENDING")]
	#[serde(rename = "PENDING")]
	Pending,
	#[model_enum(value = "ACTIVE")]
	#[serde(rename = "ACTIVE")]
	Active,
	#[model_enum(value = "WAITING")]
	#[serde(rename = "WAITING")]
	Waiting,
	#[model_enum(value = "READY")]
	#[serde(rename = "READY")]
	Ready,
	#[model_enum(value = "PAUSED")]
	#[serde(rename = "PAUSED")]
	Paused,
	#[model_enum(value = "INVALIDATED")]
	#[serde(rename = "INVALIDATED")]
	Invalidated,
	#[model_enum(value = "CANCELLED")]
	#[serde(rename = "CANCELLED")]
	Cancelled,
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
pub enum RemoteAttempt {
	#[default]
	#[model_enum(value = "RESERVING")]
	#[serde(rename = "RESERVING")]
	Reserving,
	#[model_enum(value = "DISPATCHED")]
	#[serde(rename = "DISPATCHED")]
	Dispatched,
	#[model_enum(value = "COMPLETED")]
	#[serde(rename = "COMPLETED")]
	Completed,
	#[model_enum(value = "ABORTED")]
	#[serde(rename = "ABORTED")]
	Aborted,
	#[model_enum(value = "UNCERTAIN")]
	#[serde(rename = "UNCERTAIN")]
	Uncertain,
}
