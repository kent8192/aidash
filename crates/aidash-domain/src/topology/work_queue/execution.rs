//! Durable work and delivery state for a single item (ADR 0209).
use super::QueueEvent;
use crate::{
	role_prompts::Pinned as RolePrompt,
	topology::{Topology, team::Work},
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

/// Only references cross the Journal. Attachment reads use current access.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Exchange {
	pub source: Uuid,
	pub thread: Uuid,
	pub publisher: Uuid,
	pub sender: String,
}

/// Lifecycle phase of one isolated Work Queue Item internal Topology execution (ADR 0209).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemPhase {
	Pending,
	Running,
	ReadyForCrossQueue,
	WaitingForCorrection,
	WaitingForRecovery,
	ReadyToJudge,
	AwaitingFold,
	Completed,
	Failed,
	Cancelled,
}

impl ItemPhase {
	pub fn is_terminal(self) -> bool {
		matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
	}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemParticipantKind {
	Agent,
	ExternalAgent,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemParticipantStatus {
	Waiting,
	Working,
	Returned,
	RetryPending,
	Completed,
	Failed,
	Cancelled,
}

impl ItemParticipantStatus {
	pub fn as_str(self) -> &'static str {
		match self {
			Self::Waiting => "waiting",
			Self::Working => "running",
			Self::Returned => "returned",
			Self::RetryPending => "retry_pending",
			Self::Completed => "completed",
			Self::Failed => "failed",
			Self::Cancelled => "cancelled",
		}
	}

	pub fn is_terminal(self) -> bool {
		matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
	}
}

/// A Participant child Task created on demand inside one Work Queue Item.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ItemParticipant {
	pub name: String,
	pub kind: ItemParticipantKind,
	pub task: Uuid,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub run: Option<Uuid>,
	pub status: ItemParticipantStatus,
	#[serde(default)]
	pub attempts: u32,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub wait_reason: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub role_prompt: Option<RolePrompt>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpenRequestKind {
	Internal,
	ExternalMember,
	ExternalNode,
}

/// Active `ask` request originating inside a Work Queue Item, identified by `request_id`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OpenRequest {
	pub request_id: String,
	pub asker: String,
	pub asker_task: Uuid,
	pub target: String,
	pub thread: String,
	pub kind: OpenRequestKind,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub child_task_id: Option<Uuid>,
}

/// Cross-queue pass or corrective Back Pass staged until the local Item Tasks complete cleanly.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PendingCrossQueue {
	pub from_queue: String,
	pub target_queue: String,
	pub entries: BTreeSet<String>,
	pub is_back: bool,
	pub summary: String,
	pub work: Work,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub source_member: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ItemSourceLink {
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub from_queue: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub from_item_id: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub member: Option<String>,
	#[serde(default)]
	pub is_back: bool,
}

/// Isolated durable runtime state for one Work Queue Item's internal Topology (ADR 0209).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ItemExecution {
	pub item_id: String,
	pub revision: i64,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub document: Option<Topology>,
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	pub playbook_instructions: BTreeMap<String, String>,
	#[serde(default)]
	pub entries: BTreeSet<String>,
	#[serde(default)]
	pub links: BTreeMap<String, Uuid>,
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	pub files: BTreeMap<String, Vec<Exchange>>,
	pub phase: ItemPhase,
	#[serde(default)]
	pub work: Work,
	#[serde(default)]
	pub held_outside: Work,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub initial_work: Option<Work>,
	#[serde(default)]
	pub participants: BTreeMap<String, ItemParticipant>,
	#[serde(default)]
	pub participant_outputs: BTreeMap<String, String>,
	#[serde(default)]
	pub open_requests: Vec<OpenRequest>,
	#[serde(default)]
	pub judge_not_yet_attempts: u32,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub pending_cross_queue: Option<PendingCrossQueue>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub last_exit_participant: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub source_link: Option<ItemSourceLink>,
	#[serde(default)]
	pub history: Vec<QueueEvent>,
	#[serde(default)]
	pub next_seq: u64,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub last_error: Option<String>,
	#[serde(default)]
	pub pending_notices: Vec<PendingItemNotice>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PendingItemNotice {
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub recipient: Option<String>,
	pub messages: Vec<String>,
}

impl ItemExecution {
	pub fn new(item_id: impl Into<String>, revision: i64, entries: BTreeSet<String>) -> Self {
		Self {
			item_id: item_id.into(),
			revision,
			document: None,
			playbook_instructions: BTreeMap::new(),
			links: BTreeMap::new(),
			files: BTreeMap::new(),
			entries,
			phase: ItemPhase::Pending,
			work: Default::default(),
			held_outside: Default::default(),
			initial_work: None,
			participants: BTreeMap::new(),
			participant_outputs: BTreeMap::new(),
			open_requests: Vec::new(),
			judge_not_yet_attempts: 0,
			pending_cross_queue: None,
			last_exit_participant: None,
			source_link: None,
			history: Vec::new(),
			next_seq: 0,
			last_error: None,
			pending_notices: Vec::new(),
		}
	}

	#[allow(clippy::too_many_arguments)]
	pub fn push_event(
		&mut self,
		operation: impl Into<String>,
		from: Option<String>,
		to: Option<String>,
		thread: Option<String>,
		round: Option<u64>,
		request_id: Option<String>,
		reason: Option<String>,
	) {
		self.next_seq = self.next_seq.max(self.history.len() as u64) + 1;
		let operation = operation.into();
		// Graph View and Replay expose routing metadata. Message text stays
		// on the corresponding Thread, under its own access checks.
		let reason = match operation.as_str() {
			"ask" | "work_return" | "pass" | "back_pass" | "write_note" | "host_return" => None,
			_ => reason,
		};
		self.history.push(QueueEvent {
			seq: self.next_seq,
			operation,
			from,
			to,
			thread,
			round,
			request_id,
			reason,
		});
	}
}
