//! Durable recovery steps for federation transactions (ADR 0231 §3).
use super::{
	LocalStatus, ParticipantOperation, ParticipantPhase, Status, Vote, next_participant,
	next_transition,
};
use crate::{Result, transactions::CoordinatorTransition};
use uuid::Uuid;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Coordinator2pcWaitResolver {
	AwaitingParticipantAck {
		node_id: String,
		operation: ParticipantOperation,
	},
	ReadyToDecide,
	ReadyToPublishVisibility,
	/// Every participant acknowledged the outcome. The coordinator still has
	/// to record Complete; until it does, recovery must pick the step up.
	ReadyToComplete,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Coordinator2pcActivity {
	Runnable,
	Suspended(Coordinator2pcWaitResolver),
	Terminal,
}

impl Status {
	/// Only a recorded Complete ends the protocol. A restart after the final
	/// acknowledgement still owes that write.
	pub fn activity(&self, votes: &[Vote]) -> Result<Coordinator2pcActivity> {
		use Coordinator2pcWaitResolver::*;
		if self.complete {
			return Ok(Coordinator2pcActivity::Terminal);
		}
		let wait = if let Some((vote, operation)) = next_participant(self, votes)? {
			AwaitingParticipantAck {
				node_id: vote.node_id.clone(),
				operation,
			}
		} else {
			match next_transition(self, votes)?.0 {
				CoordinatorTransition::Decide(_) => ReadyToDecide,
				CoordinatorTransition::Publish => ReadyToPublishVisibility,
				CoordinatorTransition::Complete => ReadyToComplete,
			}
		};
		Ok(Coordinator2pcActivity::Suspended(wait))
	}
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Participant2pcWaitResolver {
	CoordinatorDecisionPoll {
		coordinator: String,
		tx_id: Uuid,
		phase: ParticipantPhase,
	},
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Participant2pcActivity {
	Suspended(Participant2pcWaitResolver),
	Terminal,
}

impl LocalStatus {
	/// Neither a prepared vote nor a durable application expires on restart.
	pub fn activity(&self) -> Result<Participant2pcActivity> {
		use ParticipantPhase::*;
		Ok(match self.participant_phase()? {
			phase @ (Reserved | Prepared | Applied) => Participant2pcActivity::Suspended(
				Participant2pcWaitResolver::CoordinatorDecisionPoll {
					coordinator: self.coordinator.clone(),
					tx_id: self.id,
					phase,
				},
			),
			Committed | Aborted => Participant2pcActivity::Terminal,
		})
	}
}

#[cfg(test)]
mod tests;
