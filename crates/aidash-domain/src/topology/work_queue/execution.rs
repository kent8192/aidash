//! Durable work and delivery state for a single item (ADR 0209).
use super::QueueEvent;
use crate::{
	agent_result::NoticeText,
	media::MediaSourceRef,
	role_prompts::Pinned as RolePrompt,
	topology::{
		EvidenceRequirement, EvidenceSource, Topology,
		journal::ParticipantBinding,
		team::{PieceContent, Work},
	},
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

/// Only references cross the Journal. Attachment reads use current access.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Exchange {
	pub source: Uuid,
	pub thread: Uuid,
	pub publisher: Uuid,
	pub sender: String,
	/// The Ask these files belong to. Its receiver must not use them for another one.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub request_id: Option<String>,
	/// How many files `source` was stored with, or 0 when this is not known.
	#[serde(default)]
	pub files: usize,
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
	JudgmentHold,
	AwaitingFold,
	Completed,
	Failed,
	Cancelled,
}

impl ItemPhase {
	pub fn as_str(self) -> &'static str {
		match self {
			Self::Pending => "pending",
			Self::Running => "running",
			Self::ReadyForCrossQueue => "ready_for_cross_queue",
			Self::WaitingForCorrection => "waiting_for_correction",
			Self::WaitingForRecovery => "waiting_for_recovery",
			Self::ReadyToJudge => "ready_to_judge",
			Self::JudgmentHold => "judgment_hold",
			Self::AwaitingFold => "awaiting_fold",
			Self::Completed => "completed",
			Self::Failed => "failed",
			Self::Cancelled => "cancelled",
		}
	}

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
	/// Pinned seat snapshot when this item participant is an External Agent (ADR 0252).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub external_agent: Option<crate::external_agent::ExternalAgentSnapshot>,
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
	/// The files sent with an Ask to a seat outside the item. A replacement Run of
	/// that seat gets them again with the Ask, for as long as it is open.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub files: Option<Exchange>,
}

/// Cross-queue pass or corrective Back Pass staged until the local Item Tasks complete cleanly.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PendingCrossQueue {
	pub from_queue: String,
	pub target_queue: String,
	pub entries: BTreeSet<String>,
	pub is_back: bool,
	/// The member's words.
	pub summary: String,
	/// What Aidash says about the completion whose words `summary` holds.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub report: Option<NoticeText>,
	pub work: Work,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub source_member: Option<String>,
}

impl PendingCrossQueue {
	/// What the entries of the target queue receive.
	pub fn messages(&self) -> Vec<NoticeText> {
		std::iter::once(NoticeText::unrecorded(self.summary.clone()))
			.chain(self.report.clone())
			.collect()
	}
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

/// A seat can be replaced without replacing the Item Task.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ItemSource {
	pub task: Uuid,
	pub run: Uuid,
	pub attempt: u32,
}

impl ItemParticipant {
	pub fn source(&self) -> Option<ItemSource> {
		Some(ItemSource {
			task: self.task,
			run: self.run?,
			attempt: self.attempts,
		})
	}
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FirstReading {
	pub participant: String,
	pub origin: ItemSource,
	pub image: crate::media::PageImageSelection,
	pub text: String,
}

/// A routed answer proves what the outside expert sent, never how they obtained it.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RoutedReply {
	pub sender: String,
	pub recipient: ItemSource,
	pub task: Uuid,
	pub run: Option<Uuid>,
	pub text: String,
}

/// What one attempt runs with for as long as it lasts (ADR 0260). A later
/// Topology revision, member replacement or Playbook edit reaches the item only
/// when it starts a new attempt. The confirmed plan inputs are not repeated
/// here, since `AppliedTopology` keeps them unchanged after the start.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PinnedRevision {
	/// Attempt numbers are reused after a capacity return and reset by a
	/// Breaker Hold resume, so only the Item Task names an attempt.
	pub item_task_id: Uuid,
	pub revision: u64,
	/// Without `load_balancing[*].source`, which can hold sibling inputs.
	pub document: Topology,
	/// The queue members' resolved Agents, models and allowances.
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	pub bindings: BTreeMap<String, ParticipantBinding>,
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	pub playbook_instructions: BTreeMap<String, String>,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub evidence_requirements: Vec<EvidenceRequirement>,
}

/// Whether an item has an attempt. An unstarted item follows the latest
/// revision. A started one keeps its pin through judgment holds, corrections,
/// retries, recovery and completion, whatever its queue status says.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ItemAttempt {
	#[default]
	Unstarted,
	Started(Box<PinnedRevision>),
}

/// A text another Run wrote that a Migration carries to a seat's successor.
/// It stays apart from the host's own notice, so the successor receives it as
/// a message of its producer and access is rechecked along it (ADR 0221).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CarriedText {
	/// Names the text within the item, so no Run receives it twice.
	pub id: String,
	/// The Run that wrote it; `None` for a text of the host.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub producer: Option<Uuid>,
	pub text: NoticeText,
}

/// Historical `(item_task_id, ItemSource)` provenances preserved for a seat
/// across one or more image recoveries (ADR 0238 §6). Accepts both the current
/// sequence format and legacy single-entry tuples during deserialization.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct PreservedOrigins(pub Vec<(Uuid, ItemSource)>);

impl<'de> Deserialize<'de> for PreservedOrigins {
	fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
	where
		D: serde::Deserializer<'de>,
	{
		#[derive(Deserialize)]
		#[serde(untagged)]
		enum Repr {
			Many(Vec<(Uuid, ItemSource)>),
			One((Uuid, ItemSource)),
		}
		match Repr::deserialize(deserializer)? {
			Repr::Many(entries) => Ok(Self(entries)),
			Repr::One(entry) => Ok(Self(vec![entry])),
		}
	}
}

impl PreservedOrigins {
	pub fn is_empty(&self) -> bool {
		self.0.is_empty()
	}

	pub fn len(&self) -> usize {
		self.0.len()
	}

	pub fn iter(&self) -> std::slice::Iter<'_, (Uuid, ItemSource)> {
		self.0.iter()
	}

	pub fn contains_source(&self, source: &ItemSource) -> bool {
		self.0.iter().any(|(_, old)| old == source)
	}

	pub fn contains_run(&self, run: Uuid) -> bool {
		self.0.iter().any(|(_, old)| old.run == run)
	}

	pub fn insert(&mut self, task: Uuid, source: ItemSource) {
		if !self
			.0
			.iter()
			.any(|(old_task, old_source)| *old_task == task && *old_source == source)
		{
			self.0.push((task, source));
		}
	}

	pub fn retain_sources<F: FnMut(&ItemSource) -> bool>(&mut self, mut keep: F) {
		self.0.retain(|(_, source)| keep(source));
	}
}

/// Isolated durable runtime state for one Work Queue Item's internal Topology (ADR 0209).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ItemExecution {
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub investigate: bool,
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub evidence_gates_retired: bool,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub predecessor: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub acceptance_wait: Option<AcceptanceWait>,
	/// References are scoped to this execution, including when a notice batches results.
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	pub deliveries: BTreeMap<Uuid, super::delivery::Delivery>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub submitter_task: Option<Uuid>,
	pub item_id: String,
	/// Private, so that only the Journal pins a revision: at `ItemDispatched`,
	/// and at the `ItemMigrated` that starts a successor attempt.
	#[serde(default)]
	attempt: ItemAttempt,
	#[serde(default)]
	pub entries: BTreeSet<String>,
	#[serde(default)]
	pub links: BTreeMap<String, Uuid>,
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	pub files: BTreeMap<String, Vec<Exchange>>,
	/// Exchanges already delivered to a Participant's current Run. A replacement
	/// Run cannot read them, so it receives them again under its own key.
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	pub delivered_files: BTreeMap<String, Vec<Exchange>>,
	/// Texts a Migration owes each seat. Every Run the seat gets during the
	/// attempt receives them: one that ended may never have read them.
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	pub carried_texts: BTreeMap<String, Vec<CarriedText>>,
	/// What a Migration found out about external changes of earlier Runs whose
	/// outcome was lost. Any Run of the item could repeat one, so each gets
	/// them, in later attempts too (ADR 0213).
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub outcome_warnings: Vec<CarriedText>,
	pub phase: ItemPhase,
	/// Only the Journal sets the seat blocking judgment. A release requires
	/// an explicit Migration to a validated successor revision.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub held_image_reader: Option<String>,
	/// Original Item Tasks and sources, captured before each Migration releases
	/// the seats. Progress cannot confer this provenance.
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	pub preserved_readers: BTreeMap<String, PreservedOrigins>,
	#[serde(default)]
	pub work: Work,
	#[serde(default)]
	pub held_outside: Work,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub initial_work: Option<Work>,
	#[serde(default)]
	pub participants: BTreeMap<String, ItemParticipant>,
	/// Attempts a seat used before a Migration released it. The seat's next
	/// Task counts on from here, so a Migration never adds retries.
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	pub carried_attempts: BTreeMap<String, u32>,
	#[serde(default)]
	pub participant_outputs: BTreeMap<String, String>,
	#[serde(default)]
	pub output_sources: BTreeMap<String, ItemSource>,
	/// Only a forward exit submission shares the submitter's conversation.
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	pub final_submissions: BTreeMap<String, ItemSource>,
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	pub routed_replies: BTreeMap<String, RoutedReply>,
	#[serde(default)]
	pub participant_start: BTreeMap<String, u64>,
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	pub correction_links: BTreeMap<String, String>,
	#[serde(default)]
	pub readings: Vec<FirstReading>,
	#[serde(default)]
	pub evidence_history: Vec<serde_json::Value>,
	#[serde(default)]
	pub judge_generation: u64,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub judge_until: Option<chrono::DateTime<chrono::Utc>>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub judgment_hold_cause: Option<crate::goal::machine::HoldCause>,
	#[serde(default)]
	pub deferred_notices: Vec<PendingItemNotice>,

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
	/// What the pieces named in `pending_notices` are. The recipient can end its turn while
	/// a notice is held back, and its work, which has this record until then, goes with
	/// that turn.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub held_pieces: Vec<HeldPiece>,
}

/// One piece of a held notice.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeldPiece {
	/// The seat whose work numbered the piece.
	pub seat: String,
	pub piece: u64,
	pub content: PieceContent,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PendingItemNotice {
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub recipient: Option<String>,
	pub messages: Vec<NoticeText>,
	/// As in [`Notice::pieces`](crate::topology::team::Notice::pieces).
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub pieces: Vec<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AcceptanceWait {
	pub deadline: chrono::DateTime<chrono::Utc>,
	pub remaining: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecipientStatus {
	Live,
	Ended,
	HoldUnresolvable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DownstreamStatus {
	Satisfied,
	NeedsBudget,
	Waiting {
		deadline: chrono::DateTime<chrono::Utc>,
	},
	ReferConductor,
}

impl ItemExecution {
	/// An active item can still need a reply from a member outside its own team.
	pub fn awaits_external_reply_from(&self, member: &str) -> bool {
		!self.phase.is_terminal()
			&& self
				.open_requests
				.iter()
				.any(|req| req.target == member && req.kind == OpenRequestKind::ExternalMember)
	}

	/// The phase a running item enters once no Participant can still deliver.
	pub fn ready_phase(&self) -> Option<ItemPhase> {
		if self.phase != ItemPhase::Running
			|| !self.work.is_empty()
			|| !self.open_requests.is_empty()
			|| self.participants.values().any(|p| {
				matches!(
					p.status,
					ItemParticipantStatus::Working | ItemParticipantStatus::RetryPending
				)
			}) {
			return None;
		}
		Some(if self.pending_cross_queue.is_some() {
			ItemPhase::ReadyForCrossQueue
		} else {
			ItemPhase::ReadyToJudge
		})
	}

	/// Whether `name` still keeps the item from settling: unfinished work, an
	/// open Ask, or a Run under way or due. A seat that handed its work on and
	/// came back idle keeps nothing, as in [`Self::ready_phase`].
	pub fn held_by(&self, name: &str) -> bool {
		self.work.unfinished(name)
			|| self.open_requests.iter().any(|ask| ask.asker == name)
			|| self.participants.get(name).is_some_and(|seat| {
				matches!(
					seat.status,
					ItemParticipantStatus::Working | ItemParticipantStatus::RetryPending
				)
			})
	}

	/// Whether the Conductor's transition pass selects this running item:
	/// pending notices to deliver, Participants to retry or a ready phase.
	pub fn transition_due(&self) -> bool {
		self.phase == ItemPhase::Running
			&& (!self.pending_notices.is_empty()
				|| self.ready_phase().is_some()
				|| self
					.participants
					.values()
					.any(|p| p.status == ItemParticipantStatus::RetryPending))
	}

	/// Whether the reply to the item's Back Pass is here. The item then needs a
	/// slot of its queue again.
	pub fn correction_ready(&self) -> bool {
		self.phase == ItemPhase::WaitingForCorrection && !self.pending_notices.is_empty()
	}

	/// What the current attempt runs with, or `None` while the item is unstarted.
	pub fn pinned(&self) -> Option<&PinnedRevision> {
		match &self.attempt {
			ItemAttempt::Unstarted => None,
			ItemAttempt::Started(pin) => Some(pin),
		}
	}

	/// The document the current attempt runs with.
	pub fn pinned_document(&self) -> Option<&Topology> {
		self.pinned().map(|pin| &pin.document)
	}

	/// The evidence the current attempt has to produce. An unstarted item has
	/// produced nothing yet, so it owes none.
	pub fn evidence_requirements(&self) -> &[EvidenceRequirement] {
		if self.evidence_gates_retired {
			return &[];
		}
		self.pinned()
			.map_or(&[], |pin| pin.evidence_requirements.as_slice())
	}

	pub(in crate::topology) fn start_attempt(&mut self, pin: PinnedRevision) {
		self.attempt = ItemAttempt::Started(Box::new(pin));
	}

	/// The attempt ended and the item waits for a fresh Item Task.
	pub(in crate::topology) fn unstart(&mut self) {
		self.attempt = ItemAttempt::Unstarted;
	}

	pub fn requirement(&self, queue: &str) -> Option<&crate::topology::AcceptanceRequirement> {
		self.pinned_document()?
			.load_balancing
			.iter()
			.find(|q| q.queue == queue)?
			.acceptance
			.as_ref()
	}

	pub fn acceptance_met(&self, queue: &str) -> bool {
		let Some(required) = self.requirement(queue) else {
			return true;
		};
		required.recipients.iter().all(|name| {
			let mut matching = self
				.deliveries
				.values()
				.filter(|d| d.recipient == *name)
				.peekable();
			matching.peek().is_some()
				&& matching.all(|d| {
					d.delivered()
						&& (!self.evidence_gates_retired || d.lost_message.is_none())
						&& d.state() == super::delivery::DecisionState::Accepted
						&& (self.evidence_gates_retired
							|| !required.require_evidence
							|| d.verified_at_acceptance)
				})
		})
	}

	pub fn needs_follow_up(&self, queue: &str) -> bool {
		self.phase == ItemPhase::Completed
			&& (self.deliveries.values().any(|d| d.waiting_for_evidence)
				|| !self.acceptance_met(queue)
					&& self.deliveries.values().any(|d| {
						!d.reported_block
							&& self
								.requirement(queue)
								.is_some_and(|r| r.recipients.contains(&d.recipient))
							&& d.state() != super::delivery::DecisionState::Accepted
					}))
	}

	pub fn new(item_id: impl Into<String>, entries: BTreeSet<String>) -> Self {
		Self {
			investigate: false,
			evidence_gates_retired: false,
			predecessor: None,
			acceptance_wait: None,
			held_image_reader: None,
			preserved_readers: Default::default(),
			deliveries: BTreeMap::new(),
			submitter_task: None,
			item_id: item_id.into(),
			attempt: ItemAttempt::Unstarted,
			links: BTreeMap::new(),
			files: BTreeMap::new(),
			delivered_files: BTreeMap::new(),
			carried_texts: BTreeMap::new(),
			outcome_warnings: Vec::new(),
			entries,
			phase: ItemPhase::Pending,
			work: Default::default(),
			held_outside: Default::default(),
			initial_work: None,
			participants: BTreeMap::new(),
			participant_outputs: BTreeMap::new(),
			output_sources: Default::default(),
			final_submissions: Default::default(),
			routed_replies: Default::default(),
			participant_start: Default::default(),
			correction_links: Default::default(),
			readings: Default::default(),
			carried_attempts: BTreeMap::new(),
			evidence_history: Default::default(),
			judge_generation: Default::default(),
			judge_until: None,
			judgment_hold_cause: None,
			deferred_notices: Default::default(),

			open_requests: Vec::new(),
			judge_not_yet_attempts: 0,
			pending_cross_queue: None,
			last_exit_participant: None,
			source_link: None,
			history: Vec::new(),
			next_seq: 0,
			last_error: None,
			pending_notices: Vec::new(),
			held_pieces: Vec::new(),
		}
	}

	pub fn record_output(&mut self, name: &str, text: String) {
		if let Some(origin) = self
			.participants
			.get(name)
			.and_then(ItemParticipant::source)
		{
			self.output_sources.insert(name.into(), origin);
		} else {
			self.output_sources.remove(name);
			self.final_submissions.remove(name);
		}
		self.participant_outputs.insert(name.into(), text);
	}

	pub fn record_reply(
		&mut self,
		request: &str,
		sender: &str,
		task: Uuid,
		run: Option<Uuid>,
		text: &str,
	) {
		if let Some(open) = self
			.open_requests
			.iter()
			.find(|r| r.request_id == request && r.target == sender)
			&& let Some(recipient) = self
				.participants
				.get(&open.asker)
				.and_then(ItemParticipant::source)
			&& recipient.task == open.asker_task
		{
			self.routed_replies.insert(
				request.into(),
				RoutedReply {
					sender: sender.into(),
					recipient,
					task,
					run,
					text: text.into(),
				},
			);
		}
	}

	/// A legacy result needs an exact Exit output, a pinned binding, and
	/// a receipt identifying this Attempt's immutable Deliverable. Never
	/// substitute the current holder of a seat for the historical source.
	fn recorded_producer(
		&self,
		delivery: &super::delivery::Delivery,
	) -> Option<super::delivery::DeliveryProducer> {
		let pin = self.pinned()?;
		let name = self.last_exit_participant.as_ref()?;
		let source = self.output_sources.get(name)?;
		let binding = &pin.bindings.get(name)?.agent;
		let file = &delivery.consumer_receipt.as_ref()?.binding().delivery;
		if binding.is_latest()
			|| file.item_id != self.item_id
			|| file.attempt_id != crate::settlement::AttemptId::for_queue_item(pin.item_task_id)
			|| self.participants.get(name)?.source().as_ref() != Some(source)
		{
			return None;
		}
		Some(super::delivery::DeliveryProducer {
			participant: name.clone(),
			task_id: source.task,
			run_id: source.run,
			attempt_id: file.attempt_id,
			agent_binding: binding.clone(),
			deliverable_id: file.deliverable_id,
		})
	}

	pub fn retire_evidence_gates(&mut self) {
		if !self.evidence_gates_retired {
			let resolved: Vec<_> = self
				.deliveries
				.iter()
				.filter(|(_, d)| d.producer.is_none())
				.filter_map(|(id, d)| Some((*id, self.recorded_producer(d)?)))
				.collect();
			for (id, producer) in resolved {
				if let Some(d) = self.deliveries.get_mut(&id) {
					d.producer = Some(producer);
				}
			}
		}
		self.evidence_gates_retired = true;
		for d in self.deliveries.values_mut() {
			if d.delivered() && d.lost_message.is_none() {
				d.waiting_for_evidence = false;
			}
		}
	}

	/// Only the downstream Goal can start a decision wait. A terminal item
	/// stays terminal and an accepted decision always takes precedence.
	pub fn downstream_status(
		&self,
		queue: &str,
		now: chrono::DateTime<chrono::Utc>,
		mut recipient: impl FnMut(&str) -> RecipientStatus,
	) -> DownstreamStatus {
		use super::delivery::DecisionState;
		if self.acceptance_met(queue) {
			return DownstreamStatus::Satisfied;
		}
		let Some(required) = self.requirement(queue) else {
			return DownstreamStatus::Satisfied;
		};
		for name in &required.recipients {
			let deliveries: Vec<_> = self
				.deliveries
				.values()
				.filter(|d| d.recipient == *name)
				.collect();
			if !deliveries.is_empty()
				&& deliveries.iter().all(|d| {
					d.delivered()
						&& d.lost_message.is_none()
						&& d.state() == DecisionState::Accepted
				}) {
				continue;
			}
			let status = recipient(name);
			if status == RecipientStatus::Ended
				|| deliveries.iter().any(|d| {
					d.state() == DecisionState::Rejected
						|| (d.state() == DecisionState::OnHold
							&& status == RecipientStatus::HoldUnresolvable)
				}) {
				return DownstreamStatus::ReferConductor;
			}
		}
		match &self.acceptance_wait {
			Some(wait) if now >= wait.deadline || wait.remaining == 0 => {
				DownstreamStatus::ReferConductor
			}
			Some(wait) => DownstreamStatus::Waiting {
				deadline: wait.deadline,
			},
			None => DownstreamStatus::NeedsBudget,
		}
	}

	pub fn reading_source(&self, name: &str, source: &ItemSource) -> bool {
		self.participants
			.get(name)
			.and_then(ItemParticipant::source)
			.as_ref() == Some(source)
			|| self
				.preserved_readers
				.get(name)
				.is_some_and(|origins| origins.contains_source(source))
	}

	fn matches_evidence_source(source: &EvidenceSource, target: &MediaSourceRef) -> bool {
		match source {
			EvidenceSource::Bound(bound) => bound == target,
			EvidenceSource::LegacyUnqualified(raw) => MediaSourceRef::legacy_drive(raw)
				.map_or_else(
					|| {
						matches!(target, MediaSourceRef::Drive { .. })
							&& target.location() == raw.trim_matches('/')
					},
					|drive| drive == *target,
				),
			EvidenceSource::Input => false,
		}
	}

	fn has_unsatisfied_independent_reading_for(
		&self,
		requirements: &[EvidenceRequirement],
		name: &str,
	) -> bool {
		requirements.iter().any(|req| match req {
			EvidenceRequirement::IndependentReading {
				source,
				page,
				participants,
			} if participants.iter().any(|p| p == name) => !self.readings.iter().any(|r| {
				r.participant == name
					&& r.image.page == *page
					&& Self::matches_evidence_source(source, &r.image.origin.source_ref())
					&& self.reading_source(name, &r.origin)
			}),
			_ => false,
		})
	}

	/// Preserve completed first-reading and accepted `PageImage` provenance with
	/// their original Task and Run identities, never the successor's. Only seats
	/// that still owe unsatisfied required independent readings under the prior
	/// pin start blind (ADR 0238 §6).
	pub(in crate::topology) fn prepare_image_recovery(
		&mut self,
		task: Uuid,
		prior_requirements: &[EvidenceRequirement],
	) {
		let Some(held_reader) = self.held_image_reader.take() else {
			return;
		};
		let mut page_image_participants = BTreeSet::new();
		let mut all_readers = BTreeSet::new();
		for req in prior_requirements {
			match req {
				EvidenceRequirement::IndependentReading { participants, .. } => {
					all_readers.extend(participants.iter().cloned());
				}
				EvidenceRequirement::PageImage { participant, .. } => {
					page_image_participants.insert(participant.clone());
					all_readers.insert(participant.clone());
				}
				_ => {}
			}
		}
		// Preserve accepted `PageImage` views needed by newly added successor
		// requirements as well, since `migrate_item` does not restart a finished
		// seat whose existing accepted view already satisfies the successor pin.
		for req in self.evidence_requirements() {
			if let EvidenceRequirement::PageImage { participant, .. } = req {
				page_image_participants.insert(participant.clone());
			}
		}
		all_readers.insert(held_reader.clone());

		let mut unsatisfied_readers = BTreeSet::new();
		for name in &all_readers {
			if self.has_unsatisfied_independent_reading_for(prior_requirements, name) {
				unsatisfied_readers.insert(name.clone());
			}
		}
		for name in &unsatisfied_readers {
			let keeps_standalone = page_image_participants.contains(name);
			let retained_origins: Vec<ItemSource> = self
				.readings
				.iter()
				.filter(|r| {
					r.participant == *name
						&& if name == &held_reader {
							self.preserved_readers
								.get(name)
								.is_some_and(|origins| origins.contains_source(&r.origin))
						} else {
							self.reading_source(name, &r.origin)
						}
				})
				.map(|r| r.origin.clone())
				.collect();
			if retained_origins.is_empty() && !keeps_standalone {
				self.replace_participant(name);
				self.preserved_readers.remove(name);
			} else {
				// Some prior pages or standalone `PageImage` provenances remain
				// valid while other pages are unsatisfied. Preserve surviving
				// readings and standalone `PageImage` origins so authorized
				// standalone views are never pruned for lacking a `FirstReading`,
				// while pruning stale non-standalone origins.
				self.readings
					.retain(|r| r.participant != *name || retained_origins.contains(&r.origin));
				if name != &held_reader
					&& let Some(current) = self
						.participants
						.get(name)
						.and_then(ItemParticipant::source)
					&& (retained_origins.contains(&current) || keeps_standalone)
				{
					self.preserved_readers
						.entry(name.clone())
						.or_default()
						.insert(task, current);
				}
				if !keeps_standalone && let Some(origins) = self.preserved_readers.get_mut(name) {
					origins.retain_sources(|src| retained_origins.contains(src));
					if origins.is_empty() {
						self.preserved_readers.remove(name);
					}
				}
				self.replace_participant_keeping_readings(name);
			}
		}
		for reading in &self.readings {
			let name = &reading.participant;
			if !unsatisfied_readers.contains(name)
				&& self
					.participants
					.get(name)
					.and_then(ItemParticipant::source)
					.as_ref() == Some(&reading.origin)
			{
				self.preserved_readers
					.entry(name.clone())
					.or_default()
					.insert(task, reading.origin.clone());
			}
		}
		for name in page_image_participants {
			if !unsatisfied_readers.contains(&name)
				&& let Some(source) = self
					.participants
					.get(&name)
					.and_then(ItemParticipant::source)
			{
				self.preserved_readers
					.entry(name)
					.or_default()
					.insert(task, source);
			}
		}
	}

	/// Release every seat so a Migration can bind it on the successor
	/// attempt's Tasks (ADR 0213). Outputs, open Asks and work stay, and
	/// each seat keeps the attempts it already used.
	pub fn release_seats_for_migration(&mut self) {
		for (name, seat) in std::mem::take(&mut self.participants) {
			self.carried_attempts.insert(name, seat.attempts);
		}
	}

	/// Start a Breaker Hold retry of this failed item (#1849). The attempt
	/// starts over, but the previous Participants stay recorded, so each
	/// replacement Task continues from its predecessor's Task Layer. So does
	/// what a Migration learned about lost outcomes (ADR 0213).
	pub fn retry(&mut self) {
		let previous =
			std::mem::replace(self, Self::new(self.item_id.clone(), self.entries.clone()));
		self.investigate = previous.investigate;
		self.judge_not_yet_attempts = previous.judge_not_yet_attempts;
		self.predecessor = previous.predecessor;
		self.evidence_gates_retired = previous.evidence_gates_retired;
		self.participants = previous.participants;
		self.submitter_task = previous.submitter_task;
		self.source_link = previous.source_link;
		self.history = previous.history;
		self.next_seq = previous.next_seq;
		// Retain input attachment exchanges across breaker retries, re-queueing
		// previously delivered exchanges ahead of any still-undelivered ones.
		self.files = previous.files;
		for (name, mut replay) in previous.delivered_files {
			let pending = self.files.entry(name).or_default();
			replay.append(pending);
			*pending = replay;
		}
		self.outcome_warnings = previous.outcome_warnings;
		self.push_event("retry", None, None, None, None, None, None);
	}

	fn replace_participant_keeping_readings(&mut self, name: &str) {
		if let Some(old) = self
			.participants
			.get(name)
			.and_then(ItemParticipant::source)
		{
			self.routed_replies
				.retain(|_, reply| reply.recipient != old);
		}
		self.participant_start
			.insert(name.into(), self.next_seq + 1);
		// Exchanges are visible only to the Run they were delivered to. Queue
		// them again, ahead of any still undelivered, for the replacement Run.
		if let Some(mut replay) = self.delivered_files.remove(name) {
			let pending = self.files.entry(name.into()).or_default();
			replay.append(pending);
			*pending = replay;
		}
		self.participant_outputs.remove(name);
		self.output_sources.remove(name);
		self.final_submissions.remove(name);
	}

	pub fn replace_participant(&mut self, name: &str) {
		self.replace_participant_keeping_readings(name);
		self.readings.retain(|r| r.participant != name);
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
			judgment_run: None,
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

#[cfg(test)]
mod tests {
	use super::*;

	fn exchange(source: Uuid) -> Exchange {
		Exchange {
			source,
			thread: Uuid::new_v4(),
			publisher: Uuid::new_v4(),
			sender: "agent:a".into(),
			request_id: None,
			files: 0,
		}
	}

	#[test]
	fn a_replacement_run_receives_every_exchange_its_predecessor_received() {
		let (delivered, waiting) = (Uuid::new_v4(), Uuid::new_v4());
		let mut exec = ItemExecution::new("i1", BTreeSet::from(["ocr".to_owned()]));
		exec.delivered_files
			.insert("ocr".into(), vec![exchange(delivered)]);
		exec.files.insert("ocr".into(), vec![exchange(waiting)]);

		exec.replace_participant("ocr");

		let queued: Vec<_> = exec.files["ocr"].iter().map(|e| e.source).collect();
		assert_eq!(queued, [delivered, waiting]);
		assert!(exec.delivered_files.is_empty());
	}
}
