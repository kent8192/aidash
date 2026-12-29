//! The Goal of a Task, revision by revision.
//!
//! Anyone may propose a change. It takes effect once the Requester agrees, and then as a new
//! revision: work submitted for the former one is no longer judged.
use super::{Task, TaskRefusal, TaskStatus};
use crate::ids::{GoalRevision, IdentityId, RunId, TaskId, WorkspaceId};
use crate::workspace::Access;
use crate::{Error, Result};
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

const MAX_GOAL_BYTES: usize = 64 * 1024;

/// What the Task is to achieve, in the Requester's words.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "String", into = "String")]
pub struct GoalText(String);

impl GoalText {
	pub fn parse(text: impl AsRef<str>) -> Result<Self> {
		let text = text.as_ref().trim();
		if text.is_empty() || text.len() > MAX_GOAL_BYTES || text.contains('\0') {
			return Err(Error::Invalid(
				"a Goal has 1 to 65536 bytes of text without NUL".into(),
			));
		}
		Ok(Self(text.to_owned()))
	}

	pub fn as_str(&self) -> &str {
		&self.0
	}
}

impl TryFrom<String> for GoalText {
	type Error = Error;

	fn try_from(text: String) -> Result<Self> {
		Self::parse(text)
	}
}

impl From<GoalText> for String {
	fn from(goal: GoalText) -> Self {
		goal.0
	}
}

/// One revision. Never edited.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Goal {
	pub workspace_id: WorkspaceId,
	pub task_id: TaskId,
	pub revision: GoalRevision,
	pub text: GoalText,
	/// The Requester who asked for it or agreed to it.
	pub agreed_by: IdentityId,
	pub created_at: DateTime<Utc>,
}

/// What an Agent suggests the Goal should become. It changes nothing by itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct GoalProposal {
	pub task_id: TaskId,
	/// The revision it was written against.
	pub base: GoalRevision,
	pub text: GoalText,
	pub proposed_by: RunId,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GoalChange {
	/// The same Goal in other whitespace. Submissions for it stay valid.
	Unchanged,
	Revised(Goal),
}

impl Task {
	/// The Requester changes the Goal. `expected` is the revision they had in front of them.
	///
	/// A revision answers a Task that waits for its Requester. It gives back no judgment attempt.
	pub fn revise_goal(
		&mut self,
		current: &Goal,
		by: Access,
		expected: GoalRevision,
		text: GoalText,
		now: DateTime<Utc>,
	) -> Result<GoalChange> {
		self.require_requester(by)?;
		self.require_open()?;
		if expected != self.current_goal_revision {
			return Err(TaskRefusal::GoalMoved {
				current: self.current_goal_revision,
			}
			.into());
		}
		if current.workspace_id != self.workspace_id
			|| current.task_id != self.id
			|| current.revision != expected
		{
			return Err(Error::Invalid(
				"the current Goal is not the Task's current revision".into(),
			));
		}
		if text == current.text {
			return Ok(GoalChange::Unchanged);
		}
		let revision = expected.next()?;
		self.current_goal_revision = revision;
		self.set(TaskStatus::Active, now);
		Ok(GoalChange::Revised(Goal {
			workspace_id: self.workspace_id,
			task_id: self.id,
			revision,
			text,
			agreed_by: by.identity_id(),
			created_at: now,
		}))
	}

	/// The Requester agrees to what an Agent proposed.
	pub fn accept_proposal(
		&mut self,
		current: &Goal,
		by: Access,
		proposal: GoalProposal,
		now: DateTime<Utc>,
	) -> Result<GoalChange> {
		if proposal.task_id != self.id {
			return Err(Error::Invalid("the proposal is about another Task".into()));
		}
		self.revise_goal(current, by, proposal.base, proposal.text, now)
	}
}
