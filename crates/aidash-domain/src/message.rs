//! Messages of a Task, and the Board as a view of them (ADR 0283).
//!
//! There is one history. The Board picks the Messages that carry a [`BoardEntryKind`] and shows
//! beside each what is true now: who holds the claim it speaks of, and which exact versions it
//! names. It keeps no state of its own, so it cannot disagree with the conversation.
use crate::artifact::{Artifact, ArtifactVersionRef, require_published};
use crate::candidate::CompletionCandidate;
use crate::ids::{ClaimId, GoalRevision, IdentityId, MessageId, RunId, TaskId, WorkspaceId};
use crate::judgment::Defect;
use crate::notice::NoticePriority;
use crate::task::{Actor, Goal, Task};
use crate::text::{refusals, text_enum};
use crate::work_claims::{ClaimState, WorkClaim};
use crate::{Error, Result};
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

pub const MAX_MESSAGE_CHARS: usize = 32_000;
const MAX_REFERENCES: usize = 50;

text_enum! {
	/// Why a Message is on the Board.
	pub enum BoardEntryKind {
		/// What a Run is about to look into. It reserves nothing.
		Announcement => "announcement",
		/// A Work Claim was granted.
		Claim => "claim",
		Finding => "finding",
		Progress => "progress",
		/// What someone who leaves passes on.
		Handover => "handover",
		CandidateSubmitted => "candidate_submitted",
		/// What the Goal judge found missing.
		JudgeDefect => "judge_defect",
		GoalRevised => "goal_revised",
		Question => "question",
	}
}

impl BoardEntryKind {
	/// Whether a participant writes such an entry. Aidash writes the others when the thing they
	/// report happens, so the Board never reports what did not.
	pub fn is_written_by_participants(self) -> bool {
		match self {
			Self::Announcement
			| Self::Finding
			| Self::Progress
			| Self::Handover
			| Self::Question => true,
			Self::Claim | Self::CandidateSubmitted | Self::JudgeDefect | Self::GoalRevised => false,
		}
	}
}

refusals! {
	/// Why a Message was not posted.
	pub enum MessageRefusal {
		RecipientLeft { run_id: RunId } => (
			"recipient_left", FailsAgain, "The addressed Run has left the Task ({run_id}). Choose a current Participant."
		),
		RecipientNotParticipant { run_id: RunId } => (
			"recipient_not_participant", FailsAgain, "Run {run_id} is not a Participant of this Task."
		),
		SelfRecipient => ("self_recipient", FailsAgain, "A Run cannot address itself."),
		UrgentRequiresSingleRecipient => (
			"urgent_requires_single_recipient", FailsAgain,
			"Only the Requester and Aidash can send an urgent Message without exactly one recipient Run."
		),
		UrgentRequiresReason => (
			"urgent_requires_reason", FailsAgain, "Give a reason for the urgent Message."
		),
		KindIsAidashs => (
			"board_kind_not_open", FailsAgain,
			"Aidash itself posts this kind of Board entry when it happens."
		),
		ReplyOutsideTask => (
			"reply_not_found", FailsAgain,
			"The Message this replies to does not exist in the Task."
		),
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "author_kind", content = "author_id", rename_all = "snake_case")]
pub enum Author {
	Person(IdentityId),
	Run(RunId),
	/// Aidash, about something that happened.
	System,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Message {
	pub id: MessageId,
	#[serde(default)]
	pub recipient_run_ids: Vec<RunId>,
	#[serde(default)]
	pub priority: NoticePriority,
	#[serde(default)]
	pub reason: Option<String>,
	/// Assigned by the Task at commit. Zero on unsequenced input.
	#[serde(default)]
	pub task_seq: u64,
	pub workspace_id: WorkspaceId,
	pub task_id: TaskId,
	#[serde(flatten)]
	pub author: Author,
	#[serde(default)]
	pub goal_revision: Option<GoalRevision>,
	pub reply_to_id: Option<MessageId>,
	/// Set for a Message the Board shows.
	pub board_kind: Option<BoardEntryKind>,
	pub body: String,
	pub artifact_refs: Vec<ArtifactVersionRef>,
	pub claim_id: Option<ClaimId>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub mcp_client: Option<crate::identity::mcp_clients::McpClientProvenance>,
	pub created_at: DateTime<Utc>,
}

/// What a person or a participant writes.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct NewMessage {
	pub id: MessageId,
	#[serde(default)]
	pub recipient_run_ids: Vec<RunId>,
	#[serde(default)]
	pub priority: NoticePriority,
	#[serde(default)]
	pub reason: Option<String>,
	/// Assigned by the Task at commit. Zero on unsequenced input.
	#[serde(default)]
	pub task_seq: u64,
	pub reply_to: Option<MessageId>,
	pub board_kind: Option<BoardEntryKind>,
	pub body: String,
	pub artifact_refs: Vec<ArtifactVersionRef>,
}

impl Author {
	fn of(actor: Actor<'_>, task: &Task, now: DateTime<Utc>) -> Result<Self> {
		match actor {
			Actor::Person(access) => {
				access.within(task.workspace_id)?;
				Ok(Self::Person(access.identity_id()))
			}
			Actor::Run(run, authority) => {
				run.admits_work_on(task.workspace_id, task.id, authority, now)?;
				Ok(Self::Run(run.id))
			}
		}
	}
}

impl Message {
	/// Compare the original content, since distinct Messages can share an excerpt.
	pub fn same_cause(&self, other: &Self) -> bool {
		self.task_id == other.task_id
			&& self.workspace_id == other.workspace_id
			&& self.author == other.author
			&& self.body == other.body
			&& self.reason == other.reason
			&& self.board_kind == other.board_kind
			&& self.goal_revision == other.goal_revision
			&& self.artifact_refs == other.artifact_refs
			&& self.claim_id == other.claim_id
			&& self.reply_to_id == other.reply_to_id
			&& self.recipient_run_ids == other.recipient_run_ids
			&& self.priority == other.priority
	}

	/// `replied_to` is the Message that `new.reply_to` names, and `published` the versions it may
	/// refer to.
	pub fn post(
		new: NewMessage,
		by: Actor<'_>,
		task: &Task,
		replied_to: Option<&Self>,
		published: &[Artifact],
		now: DateTime<Utc>,
	) -> Result<Self> {
		let author = Author::of(by, task, now)?;
		let mut recipients = new.recipient_run_ids;
		let mut seen = BTreeSet::new();
		recipients.retain(|id| seen.insert(*id));
		let reply_run = replied_to.and_then(|m| match m.author {
			Author::Run(id) => Some(id),
			_ => None,
		});
		if let Author::Run(sender) = author
			&& (seen.contains(&sender) || reply_run == Some(sender))
		{
			return Err(MessageRefusal::SelfRecipient.into());
		}
		if new.priority == NoticePriority::Urgent
			&& author != Author::Person(task.requester_identity_id)
		{
			if recipients.len() != 1 || reply_run.is_some_and(|id| !seen.contains(&id)) {
				return Err(MessageRefusal::UrgentRequiresSingleRecipient.into());
			}
			if matches!(author, Author::Run(_))
				&& new.reason.as_deref().is_none_or(|s| s.trim().is_empty())
			{
				return Err(MessageRefusal::UrgentRequiresReason.into());
			}
		}
		if new.body.trim().is_empty()
			|| new.body.chars().count() > MAX_MESSAGE_CHARS
			|| new.artifact_refs.len() > MAX_REFERENCES
		{
			return Err(Error::Invalid(
				"a Message has 1 to 32000 characters and refers to at most 50 Artifact versions"
					.into(),
			));
		}
		if new
			.board_kind
			.is_some_and(|kind| !kind.is_written_by_participants())
		{
			return Err(MessageRefusal::KindIsAidashs.into());
		}
		if new.reply_to != replied_to.map(|m| m.id)
			|| replied_to
				.is_some_and(|m| m.task_id != task.id || m.workspace_id != task.workspace_id)
		{
			return Err(MessageRefusal::ReplyOutsideTask.into());
		}
		require_published(&new.artifact_refs, task, published)?;
		Ok(Self {
			id: new.id,
			recipient_run_ids: recipients,
			priority: new.priority,
			reason: new.reason,
			task_seq: new.task_seq,
			goal_revision: None,
			workspace_id: task.workspace_id,
			task_id: task.id,
			author,
			reply_to_id: new.reply_to,
			board_kind: new.board_kind,
			body: new.body,
			artifact_refs: new.artifact_refs,
			claim_id: None,
			mcp_client: None,
			created_at: now,
		})
	}

	fn from_aidash(
		id: MessageId,
		task: &Task,
		kind: BoardEntryKind,
		body: String,
		now: DateTime<Utc>,
	) -> Self {
		Self {
			id,
			workspace_id: task.workspace_id,
			task_id: task.id,
			author: Author::System,
			recipient_run_ids: vec![],
			priority: Default::default(),
			reason: None,
			task_seq: 0,
			goal_revision: None,
			reply_to_id: None,
			board_kind: Some(kind),
			body,
			artifact_refs: Vec::new(),
			claim_id: None,
			mcp_client: None,
			created_at: now,
		}
	}

	/// Posted with the grant, by the Run that holds it.
	pub fn of_claim(id: MessageId, task: &Task, claim: &WorkClaim) -> Self {
		let resource = &claim.resource;
		Self {
			author: Author::Run(claim.holder_run_id),
			claim_id: Some(claim.id),
			..Self::from_aidash(
				id,
				task,
				BoardEntryKind::Claim,
				format!(
					"Works on {} {} of input version {}.",
					resource.resource_kind, resource.resource_key, resource.input_version
				),
				claim.initial_granted_at,
			)
		}
	}

	pub fn of_candidate(id: MessageId, task: &Task, candidate: &CompletionCandidate) -> Self {
		Self {
			author: Author::Run(candidate.submitter_run_id),
			artifact_refs: candidate.artifact_versions.clone(),
			..Self::from_aidash(
				id,
				task,
				BoardEntryKind::CandidateSubmitted,
				format!(
					"Submitted for judgment against Goal revision {}:\n\n{}",
					candidate.goal_revision, candidate.answer_text
				),
				candidate.created_at,
			)
		}
	}

	/// What the judge found missing. It names nobody to repair it.
	pub fn of_defect(
		id: MessageId,
		task: &Task,
		judge: RunId,
		defect: &Defect,
		now: DateTime<Utc>,
	) -> Self {
		Self {
			author: Author::Run(judge),
			artifact_refs: defect.artifacts().to_vec(),
			..Self::from_aidash(id, task, BoardEntryKind::JudgeDefect, defect.body(), now)
		}
	}

	pub fn of_goal(id: MessageId, task: &Task, goal: &Goal) -> Self {
		Self {
			goal_revision: Some(goal.revision),
			priority: NoticePriority::Urgent,
			..Self::from_aidash(
				id,
				task,
				BoardEntryKind::GoalRevised,
				format!("Goal revision {}:\n\n{}", goal.revision, goal.text.as_str()),
				goal.created_at,
			)
		}
	}

	/// Literal text references only. Never route a Notice using `@` and an id.
	pub fn mentions(&self) -> BTreeSet<Uuid> {
		self.body
			.split('@')
			.skip(1)
			.filter_map(|rest| rest.get(..36))
			.filter_map(|id| Uuid::try_parse(id).ok())
			.collect()
	}
}

/// One entry of the Board: a Message with what is true now about what it names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct BoardEntry {
	pub message: Message,
	/// The claim it announced. A later holder shows here too: the entry is about the work.
	pub claim: Option<ClaimState>,
	pub artifacts: Vec<BoardArtifact>,
	pub replies: usize,
}

/// A version an entry refers to. A newer one is a hint: the entry still means its own.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct BoardArtifact {
	#[serde(flatten)]
	pub reference: ArtifactVersionRef,
	pub name: String,
	pub newest_version: i32,
}

/// The Board of a Task, oldest entry first.
pub fn board(
	messages: &[Message],
	claims: &[WorkClaim],
	artifacts: &[Artifact],
	now: DateTime<Utc>,
) -> Vec<BoardEntry> {
	let mut replies = BTreeMap::new();
	for message in messages {
		if let Some(id) = message.reply_to_id {
			*replies
				.entry((message.workspace_id, message.task_id, id))
				.or_insert(0) += 1;
		}
	}
	let shown = |m: &Message, reference: &ArtifactVersionRef| {
		let versions = artifacts.iter().filter(|a| {
			a.workspace_id == m.workspace_id
				&& a.task_id == m.task_id
				&& a.id == reference.artifact_id
		});
		let own = versions.clone().find(|a| a.version == reference.version)?;
		Some(BoardArtifact {
			reference: *reference,
			name: own.name.clone(),
			newest_version: versions.map(|a| a.version).max()?,
		})
	};
	let mut entries: Vec<BoardEntry> = messages
		.iter()
		.filter(|m| m.board_kind.is_some())
		.map(|m| BoardEntry {
			message: m.clone(),
			claim: m
				.claim_id
				.and_then(|id| {
					claims.iter().find(|c| {
						c.id == id
							&& c.workspace_id == m.workspace_id
							&& c.resource.task_id == m.task_id
					})
				})
				.map(|c| c.state(now)),
			artifacts: m
				.artifact_refs
				.iter()
				.filter_map(|reference| shown(m, reference))
				.collect(),
			replies: replies
				.get(&(m.workspace_id, m.task_id, m.id))
				.copied()
				.unwrap_or(0),
		})
		.collect();
	entries.sort_by_key(|e| (e.message.task_seq, e.message.created_at, e.message.id));
	entries
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_mention_is_an_id_after_an_at_sign_and_nothing_else_is() {
		let id = Uuid::from_u128(7);
		let message = |body: String| Message {
			id: MessageId::new(Uuid::from_u128(1)),
			workspace_id: WorkspaceId::new(Uuid::from_u128(2)),
			task_id: TaskId::new(Uuid::from_u128(3)),
			author: Author::System,
			recipient_run_ids: vec![],
			priority: Default::default(),
			reason: None,
			task_seq: 0,
			goal_revision: None,
			reply_to_id: None,
			board_kind: None,
			body,
			artifact_refs: vec![],
			claim_id: None,
			mcp_client: None,
			created_at: DateTime::UNIX_EPOCH,
		};
		assert_eq!(message(format!("@{id}, and @{id}")).mentions(), [id].into());
		for other in [
			format!("{id}"),
			"@reader".into(),
			"@日本語".into(),
			"@".into(),
		] {
			assert!(message(other.clone()).mentions().is_empty(), "{other}");
		}
	}

	#[test]
	fn the_author_is_two_plain_columns() {
		let run = RunId::new(Uuid::from_u128(4));
		assert_eq!(
			serde_json::to_value(Author::Run(run)).unwrap(),
			serde_json::json!({"author_kind": "run", "author_id": run})
		);
	}
}
