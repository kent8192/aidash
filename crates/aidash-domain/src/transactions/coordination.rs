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
	pub phase: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct LocalStatus {
	pub id: Uuid,
	pub coordinator: String,
	pub digest: String,
	pub manifest: Value,
	pub phase: String,
	pub updated_at: DateTime<Utc>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParticipantPhase {
	Reserved,
	Prepared,
	Applied,
	Committed,
	Aborted,
}

impl Vote {
	pub fn vote_phase(&self) -> Result<VotePhase> {
		VotePhase::parse(&self.phase)
	}
}

impl LocalStatus {
	pub fn participant_phase(&self) -> Result<ParticipantPhase> {
		ParticipantPhase::parse(&self.phase)
	}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VotePhase {
	Pending,
	Reserved,
	Prepared,
	Applied,
	Committed,
	Aborted,
}

impl VotePhase {
	pub fn parse(value: &str) -> Result<Self> {
		if value == "PENDING" {
			return Ok(Self::Pending);
		}
		Ok(match ParticipantPhase::parse(value)? {
			ParticipantPhase::Reserved => Self::Reserved,
			ParticipantPhase::Prepared => Self::Prepared,
			ParticipantPhase::Applied => Self::Applied,
			ParticipantPhase::Committed => Self::Committed,
			ParticipantPhase::Aborted => Self::Aborted,
		})
	}
	pub fn as_str(&self) -> &'static str {
		match self {
			Self::Pending => "PENDING",
			Self::Reserved => ParticipantPhase::Reserved.as_str(),
			Self::Prepared => ParticipantPhase::Prepared.as_str(),
			Self::Applied => ParticipantPhase::Applied.as_str(),
			Self::Committed => ParticipantPhase::Committed.as_str(),
			Self::Aborted => ParticipantPhase::Aborted.as_str(),
		}
	}
}

impl ParticipantPhase {
	pub fn parse(value: &str) -> Result<Self> {
		match value {
			"RESERVED" => Ok(Self::Reserved),
			"PREPARED" => Ok(Self::Prepared),
			"APPLIED" => Ok(Self::Applied),
			"COMMITTED" => Ok(Self::Committed),
			"ABORTED" => Ok(Self::Aborted),
			_ => Err(Error::Conflict(
				"participant returned an unexpected phase".into(),
			)),
		}
	}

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

/// A participant holds one share per transaction ID.
pub fn participant_matches(share: &Share, digest: &str, existing: &LocalStatus) -> bool {
	existing.coordinator == share.coordinator
		&& existing.digest == digest
		&& existing.manifest == json!(share)
}

pub fn abortable(existing: &LocalStatus) -> Result<bool> {
	Ok(matches!(
		existing.participant_phase()?,
		ParticipantPhase::Reserved | ParticipantPhase::Prepared | ParticipantPhase::Aborted
	))
}

pub fn commit_ready(existing: &LocalStatus) -> Result<bool> {
	Ok(matches!(
		existing.participant_phase()?,
		ParticipantPhase::Prepared | ParticipantPhase::Applied
	))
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
		let phase = vote.vote_phase()?;
		match (state.decision.as_deref(), state.visible, phase) {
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
	if response.participant_phase()? != operation.expected_phase(state) {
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
		if !allowed.contains(&vote.vote_phase()?) {
			return Err(Error::Conflict(error.into()));
		}
	}
	Ok((change, detail))
}

#[cfg(test)]
mod tests;
