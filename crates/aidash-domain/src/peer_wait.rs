//! A Participant may give back its Slot until one of several events (ADR 0294).
use crate::{
	ids::{ArtifactId, ClaimGeneration, ClaimId, MessageId, NoticeId, RunId},
	text::refusals,
};
use chrono::{DateTime, Duration, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum PeerWaitCondition {
	Reply {
		message_id: MessageId,
	},
	Artifact {
		artifact_id: ArtifactId,
		minimum_version: i32,
	},
	MessageFrom {
		run_id: RunId,
	},
	Mention,
	ClaimReleased {
		claim_id: ClaimId,
		claim_generation: Option<ClaimGeneration>,
	},
	Elapsed {
		seconds: u32,
	},
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PeerWait {
	pub any_of: Vec<PeerWaitCondition>,
	#[schemars(range(min = 1, max = 1800))]
	pub timeout_seconds: Option<u32>,
}

refusals! {
	pub enum PeerWaitRefusal {
		InvalidConditions => ("invalid_peer_wait", FailsAgain,
			"Give at least one condition, positive versions and elapsed times, and a timeout from 1 to 1800 seconds."),
		CircularWait => ("peer_wait_cycle", FailsAgain,
			"These Participants would wait for one another. Choose an independent condition or continue working."),
		RepeatedTimeoutWithoutProgress => ("peer_wait_repeated_timeout", FailsAgain,
			"The same conditions timed out three times without progress. Change approach, do other work or retire.")
	}
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ImpossibleReason {
	MissingMessage,
	RunUnavailable,
	ArtifactWithdrawn,
	ClaimUnavailable,
	NoOtherParticipant,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ImpossibleCondition {
	pub condition: PeerWaitCondition,
	pub reason: ImpossibleReason,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PeerWaitRegistration {
	pub any_of: Vec<PeerWaitCondition>,
	pub registered_at: DateTime<Utc>,
	pub registered_at_task_seq: u64,
	pub deadline_at: DateTime<Utc>,
	pub impossible: Vec<ImpossibleCondition>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PeerWaitResolution {
	Matched {
		condition: PeerWaitCondition,
		message_id: Option<MessageId>,
		task_seq: Option<u64>,
		artifact_version: Option<i32>,
		claim_generation: Option<ClaimGeneration>,
	},
	Urgent {
		notice_id: NoticeId,
	},
	TimedOut {
		deadline_at: DateTime<Utc>,
	},
	Impossible {
		conditions: Vec<ImpossibleCondition>,
	},
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum PeerWaitOutcome {
	Waiting(PeerWaitRegistration),
	Resolved(PeerWaitResolution),
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PeerWaitHistory {
	pub timed_out_conditions: Vec<PeerWaitCondition>,
	pub consecutive_timeouts: u8,
	/// Do not match the same Message twice when the Agent resumes and waits again.
	pub last_match_task_seq: u64,
}

impl PeerWait {
	pub fn register(
		mut self,
		history: &PeerWaitHistory,
		task_seq: u64,
		now: DateTime<Utc>,
	) -> Result<PeerWaitRegistration, PeerWaitRefusal> {
		let timeout = self.timeout_seconds.unwrap_or(300);
		if !(1..=1800).contains(&timeout)
			|| self.any_of.is_empty()
			|| self.any_of.iter().any(|condition| {
				matches!(
					condition,
					PeerWaitCondition::Elapsed { seconds: 0 }
						| PeerWaitCondition::Artifact {
							minimum_version: ..=0,
							..
						}
				)
			}) {
			return Err(PeerWaitRefusal::InvalidConditions);
		}
		self.any_of.sort();
		self.any_of.dedup();
		if history.consecutive_timeouts >= 3 && history.timed_out_conditions == self.any_of {
			return Err(PeerWaitRefusal::RepeatedTimeoutWithoutProgress);
		}
		Ok(PeerWaitRegistration {
			any_of: self.any_of,
			registered_at: now,
			registered_at_task_seq: task_seq,
			deadline_at: now + Duration::seconds(timeout.into()),
			impossible: vec![],
		})
	}
}

impl PeerWaitHistory {
	pub fn progressed(&mut self) {
		self.timed_out_conditions.clear();
		self.consecutive_timeouts = 0;
	}

	pub fn record(&mut self, wait: &PeerWaitRegistration, resolution: &PeerWaitResolution) {
		if let PeerWaitResolution::Matched {
			task_seq: Some(seq),
			..
		} = resolution
		{
			self.last_match_task_seq = self.last_match_task_seq.max(*seq);
		}
		if matches!(resolution, PeerWaitResolution::TimedOut { .. }) {
			if self.timed_out_conditions != wait.any_of {
				self.timed_out_conditions.clone_from(&wait.any_of);
				self.consecutive_timeouts = 0;
			}
			self.consecutive_timeouts = self.consecutive_timeouts.saturating_add(1);
		}
	}
}
