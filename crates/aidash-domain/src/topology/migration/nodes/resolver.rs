//! Progress owners derived from the durable migration protocol (ADR 0231 §3).

use super::{
	CoordinatorDecision, CoordinatorRecord, NodeAddress, NodeReadiness, ParticipantPhase,
	ParticipantRecord,
};
use chrono::{DateTime, Utc};
use std::collections::BTreeSet;
use uuid::Uuid;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CoordinatorWaitResolver {
	ParticipantReadiness {
		pending_nodes: BTreeSet<NodeAddress>,
	},
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CoordinatorActivity {
	Runnable,
	Suspended(CoordinatorWaitResolver),
	Terminal,
}

impl CoordinatorRecord {
	/// A durable decision ends coordination even if a participant missed delivery.
	/// Once every Node is ready the local coordinator must decide: it runs the
	/// final checks inline and records Commit or Abort with the decision, so no
	/// separate event exists to wait for.
	pub fn activity(&self) -> CoordinatorActivity {
		match self.decision {
			CoordinatorDecision::Committed { .. } | CoordinatorDecision::Aborted { .. } => {
				return CoordinatorActivity::Terminal;
			}
			CoordinatorDecision::Undecided => {}
		}

		let mut pending_nodes = BTreeSet::new();
		for node in self.shares.keys() {
			match self.readiness.get(node) {
				Some(NodeReadiness::Refused { .. }) => return CoordinatorActivity::Runnable,
				Some(NodeReadiness::Ready {
					prepared_digest, ..
				}) if prepared_digest == &self.plan_digest => {}
				None | Some(NodeReadiness::Pending | NodeReadiness::Ready { .. }) => {
					pending_nodes.insert(node.clone());
				}
			}
		}
		if pending_nodes.is_empty() {
			CoordinatorActivity::Runnable
		} else {
			CoordinatorActivity::Suspended(CoordinatorWaitResolver::ParticipantReadiness {
				pending_nodes,
			})
		}
	}

	/// Readiness does not track acknowledgements. Check the participant's current
	/// phase, including when its ready reply was lost before an abort.
	pub fn needs_outcome_delivery(&self, participant: &ParticipantRecord) -> bool {
		!matches!(self.decision, CoordinatorDecision::Undecided)
			&& self.coordinator == participant.coordinator
			&& self.migration_id == participant.migration_id
			&& self.plan_digest == participant.plan_digest
			&& self.shares.contains_key(&participant.participant)
			&& matches!(participant.phase, ParticipantPhase::Prepared { .. })
	}
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ParticipantWaitResolver {
	/// Retry the authenticated coordinator read after disconnect, timeout or
	/// Pending. Only an explicit commit or abort can release this wait.
	CoordinatorOutcomePoll {
		coordinator: NodeAddress,
		migration_id: String,
		prepared_at: DateTime<Utc>,
		stop_tasks: BTreeSet<Uuid>,
	},
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ParticipantActivity {
	Suspended(ParticipantWaitResolver),
	Terminal { local_stop_preserved: bool },
}

impl ParticipantRecord {
	pub fn activity(&self) -> ParticipantActivity {
		match self.phase {
			ParticipantPhase::Prepared { prepared_at } => {
				ParticipantActivity::Suspended(ParticipantWaitResolver::CoordinatorOutcomePoll {
					coordinator: self.coordinator.clone(),
					migration_id: self.migration_id.clone(),
					prepared_at,
					stop_tasks: self.stop_tasks.clone(),
				})
			}
			ParticipantPhase::Committed {
				local_stop_preserved,
				..
			} => ParticipantActivity::Terminal {
				local_stop_preserved,
			},
			ParticipantPhase::Refused { .. } | ParticipantPhase::Aborted { .. } => {
				ParticipantActivity::Terminal {
					local_stop_preserved: false,
				}
			}
		}
	}
}

#[cfg(test)]
mod tests;
