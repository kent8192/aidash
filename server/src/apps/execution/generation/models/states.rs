//! Finite domain states shared by business rules and persistence.

use reinhardt::ModelEnum;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize, ModelEnum)]
#[model_enum(repr = "string")]
pub enum GenerationEmbeddingUsagePurpose {
	#[default]
	#[model_enum(value = "query")]
	#[serde(rename = "query")]
	Query,
	#[model_enum(value = "index")]
	#[serde(rename = "index")]
	Index,
	#[model_enum(value = "reference")]
	#[serde(rename = "reference")]
	Reference,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize, ModelEnum)]
#[model_enum(repr = "string")]
pub enum GenerationRequestStatus {
	#[default]
	#[model_enum(value = "PENDING_APPROVAL")]
	#[serde(rename = "PENDING_APPROVAL")]
	PendingApproval,
	#[model_enum(value = "QUEUED")]
	#[serde(rename = "QUEUED")]
	Queued,
	#[model_enum(value = "ACTIVE")]
	#[serde(rename = "ACTIVE")]
	Active,
	#[model_enum(value = "COMPLETED")]
	#[serde(rename = "COMPLETED")]
	Completed,
	#[model_enum(value = "DENIED")]
	#[serde(rename = "DENIED")]
	Denied,
	#[model_enum(value = "STOPPED")]
	#[serde(rename = "STOPPED")]
	Stopped,
	#[model_enum(value = "EXPIRED")]
	#[serde(rename = "EXPIRED")]
	Expired,
	#[model_enum(value = "FAILED")]
	#[serde(rename = "FAILED")]
	Failed,
	#[model_enum(value = "DELETED")]
	#[serde(rename = "DELETED")]
	Deleted,
}
impl From<GenerationRequestStatus>
	for aidash_domain::generation::lifecycle::GenerationRequestStatus
{
	fn from(value: GenerationRequestStatus) -> Self {
		match value {
			GenerationRequestStatus::PendingApproval => Self::PendingApproval,
			GenerationRequestStatus::Queued => Self::Queued,
			GenerationRequestStatus::Active => Self::Active,
			GenerationRequestStatus::Completed => Self::Completed,
			GenerationRequestStatus::Denied => Self::Denied,
			GenerationRequestStatus::Stopped => Self::Stopped,
			GenerationRequestStatus::Expired => Self::Expired,
			GenerationRequestStatus::Failed => Self::Failed,
			GenerationRequestStatus::Deleted => Self::Deleted,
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
pub enum DispatchState {
	#[default]
	#[model_enum(value = "PREPARING")]
	#[serde(rename = "PREPARING")]
	Preparing,
	#[model_enum(value = "DISPATCHED")]
	#[serde(rename = "DISPATCHED")]
	Dispatched,
	#[model_enum(value = "ABORTED")]
	#[serde(rename = "ABORTED")]
	Aborted,
	#[model_enum(value = "SETTLED")]
	#[serde(rename = "SETTLED")]
	Settled,
}
impl From<aidash_domain::generation::lifecycle::DispatchState> for DispatchState {
	fn from(value: aidash_domain::generation::lifecycle::DispatchState) -> Self {
		match value {
			aidash_domain::generation::lifecycle::DispatchState::Preparing => Self::Preparing,
			aidash_domain::generation::lifecycle::DispatchState::Dispatched => Self::Dispatched,
			aidash_domain::generation::lifecycle::DispatchState::Aborted => Self::Aborted,
			aidash_domain::generation::lifecycle::DispatchState::Settled => Self::Settled,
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
pub enum ReservationState {
	#[default]
	#[model_enum(value = "RESERVED")]
	#[serde(rename = "RESERVED")]
	Reserved,
	#[model_enum(value = "SETTLED")]
	#[serde(rename = "SETTLED")]
	Settled,
	#[model_enum(value = "RELEASED")]
	#[serde(rename = "RELEASED")]
	Released,
}
impl From<aidash_domain::generation::lifecycle::ReservationState> for ReservationState {
	fn from(value: aidash_domain::generation::lifecycle::ReservationState) -> Self {
		match value {
			aidash_domain::generation::lifecycle::ReservationState::Reserved => Self::Reserved,
			aidash_domain::generation::lifecycle::ReservationState::Settled => Self::Settled,
			aidash_domain::generation::lifecycle::ReservationState::Released => Self::Released,
		}
	}
}
