//! Participant vote ordering and manifest-bound coordinator decisions.
pub mod resolver;

use super::{
	CoordinatorDecision, CoordinatorTransition,
	authority::{Decision, Status},
	share::Share,
};
use crate::{Error, Result};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use uuid::Uuid;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Vote {
	pub node_id: String,
	pub phase: VotePhase,
}

#[derive(Clone, Debug, PartialEq)]
pub struct LocalStatus {
	pub id: Uuid,
	pub coordinator: String,
	pub digest: String,
	pub manifest: Value,
	pub phase: ParticipantPhase,
	pub updated_at: DateTime<Utc>,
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
pub enum ParticipantPhase {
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
impl ParticipantPhase {
	pub fn as_str(self) -> &'static str {
		match self {
			Self::Reserved => "RESERVED",
			Self::Prepared => "PREPARED",
			Self::Applied => "APPLIED",
			Self::Committed => "COMMITTED",
			Self::Aborted => "ABORTED",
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
pub enum VotePhase {
	#[serde(rename = "PENDING")]
	Pending,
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
impl VotePhase {
	pub fn as_str(self) -> &'static str {
		match self {
			Self::Pending => "PENDING",
			Self::Reserved => "RESERVED",
			Self::Prepared => "PREPARED",
			Self::Applied => "APPLIED",
			Self::Committed => "COMMITTED",
			Self::Aborted => "ABORTED",
		}
	}
}
impl From<ParticipantPhase> for VotePhase {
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
/// A participant holds one share per transaction ID.
pub fn participant_matches(share: &Share, digest: &str, existing: &LocalStatus) -> bool {
	existing.coordinator == share.coordinator
		&& existing.digest == digest
		&& existing.manifest == json!(share)
}

pub fn abortable(existing: &LocalStatus) -> bool {
	!matches!(
		existing.phase,
		ParticipantPhase::Applied | ParticipantPhase::Committed
	)
}

pub fn commit_ready(existing: &LocalStatus) -> bool {
	matches!(
		existing.phase,
		ParticipantPhase::Prepared | ParticipantPhase::Applied
	)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParticipantOperation {
	Reserve,
	Prepare,
	Finish,
}

impl ParticipantOperation {
	pub fn as_str(self) -> &'static str {
		match self {
			Self::Reserve => "reserve",
			Self::Prepare => "prepare",
			Self::Finish => "finish",
		}
	}

	pub fn expected_phase(self, state: &Status) -> ParticipantPhase {
		match self {
			Self::Reserve => ParticipantPhase::Reserved,
			Self::Prepare => ParticipantPhase::Prepared,
			Self::Finish if state.decision.as_deref() == Some("ABORT") => ParticipantPhase::Aborted,
			Self::Finish if state.visible => ParticipantPhase::Committed,
			Self::Finish => ParticipantPhase::Applied,
		}
	}
}

/// Reserve every pending participant before preparing the first reservation.
/// Validate the entire snapshot even when an earlier vote needs work.
pub fn next_participant<'a>(
	state: &Status,
	votes: &'a [Vote],
) -> Result<Option<(&'a Vote, ParticipantOperation)>> {
	use VotePhase::*;
	let mut selected = None;
	let mut reserved = None;
	for vote in votes {
		match (state.decision.as_deref(), state.visible, vote.phase) {
			(None, false, Pending) => {
				selected.get_or_insert((vote, ParticipantOperation::Reserve));
			}
			(None, false, Reserved) => {
				reserved.get_or_insert((vote, ParticipantOperation::Prepare));
			}
			(None, false, Prepared)
			| (Some("ABORT"), false, Aborted)
			| (Some("COMMIT"), false, Applied | Committed)
			| (Some("COMMIT"), true, Committed) => {}
			(Some("ABORT"), false, _) | (Some("COMMIT"), _, _) => {
				selected.get_or_insert((vote, ParticipantOperation::Finish));
			}
			_ => {
				return Err(Error::Conflict(
					"inconsistent coordinator decision and vote".into(),
				));
			}
		}
	}
	Ok(selected.or(reserved))
}

/// A participant acknowledges its own share; the digest binds it to every
/// other part.
pub fn validate_acknowledgement(
	share: &Share,
	state: &Status,
	operation: ParticipantOperation,
	response: &LocalStatus,
) -> Result<()> {
	if response.id != share.id
		|| response.coordinator != share.coordinator
		|| response.digest != state.digest
		|| response.manifest != json!(share)
	{
		return Err(Error::Conflict(
			"participant acknowledged another manifest".into(),
		));
	}
	if response.phase != operation.expected_phase(state) {
		return Err(Error::Conflict(
			"participant returned an unexpected phase".into(),
		));
	}
	Ok(())
}

/// The digest is computed from the participant's immutable share.
pub fn decision_matches(share: &Share, digest: &str, proof: &Decision) -> bool {
	proof.id == share.id
		&& proof.digest == digest
		&& proof
			.decision
			.as_deref()
			.is_none_or(|decision| matches!(decision, "COMMIT" | "ABORT"))
		&& (!proof.visible || proof.decision.as_deref() == Some("COMMIT"))
}

/// Called only after every selected participant operation has settled.
pub fn next_transition(
	state: &Status,
	votes: &[Vote],
) -> Result<(CoordinatorTransition, &'static str)> {
	if state.complete || votes.is_empty() {
		return Err(Error::Conflict("invalid coordinator state".into()));
	}
	if state.decision.is_some() && next_participant(state, votes)?.is_some() {
		return Err(Error::Conflict(
			"participant acknowledgements outstanding".into(),
		));
	}
	let (allowed, change, detail, error): (&[VotePhase], _, _, _) =
		match (state.decision.as_deref(), state.visible) {
			(None, false) => (
				&[VotePhase::Prepared],
				CoordinatorTransition::Decide(CoordinatorDecision::Commit),
				"",
				"commit requires every prepared vote",
			),
			(Some("COMMIT"), false) => (
				&[VotePhase::Applied, VotePhase::Committed],
				CoordinatorTransition::Publish,
				"every participant durably applied commit",
				"visibility requires every applied vote",
			),
			(Some("COMMIT"), true) => (
				&[VotePhase::Committed],
				CoordinatorTransition::Complete,
				"every participant finalized",
				"completion requires every committed vote",
			),
			(Some("ABORT"), false) => (
				&[VotePhase::Aborted],
				CoordinatorTransition::Complete,
				"every participant finalized",
				"completion requires every aborted vote",
			),
			_ => {
				return Err(Error::Conflict(
					"invalid coordinator decision or visibility".into(),
				));
			}
		};
	for vote in votes {
		if !allowed.contains(&vote.phase) {
			return Err(Error::Conflict(error.into()));
		}
	}
	Ok((change, detail))
}

#[cfg(test)]
mod tests;
