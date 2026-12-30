//! Submissions for judgment, one at a time (ADR 0288).
//!
//! A Completion Candidate names one Goal revision, one answer and exact Artifact versions. Only
//! its own submitter can put another in its place, and only by naming the one it means. Everyone
//! else's submission waits its turn, so no Agent can stop a judgment of another's work.
use crate::artifact::{Artifact, ArtifactVersionRef, require_published};
use crate::ids::{CandidateId, GoalRevision, RunId, TaskId, WorkspaceId};
use crate::registry::digest;
use crate::task::{Goal, RunAuthority, Task, TaskRefusal, TaskRun};
use crate::text::{refusals, text_enum};
use crate::workspace::Access;
use crate::{Error, Result};
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;

const MAX_ANSWER_CHARS: usize = 100_000;
const MAX_VERSIONS: usize = 200;

text_enum! {
	pub enum CandidateStatus {
		/// The one the Goal judge examines, or will next.
		PendingJudgment => "pending_judgment",
		/// Waits for the judgment of another submission.
		Queued => "queued",
		/// Its submitter replaced it, or the Goal changed.
		Superseded => "superseded",
		/// The Goal judge found the Goal met.
		Accepted => "accepted",
		DefectReported => "defect_reported",
		/// The judge could not decide without a person.
		NeedsHumanDecision => "needs_human_decision",
	}
}

refusals! {
	/// Why a submission was not taken.
	pub enum CandidateRefusal {
		/// The caller named a submission that is not the one being judged any more.
		Stale { current: CandidateId } => (
			"candidate_stale", FailsAgain,
			"Another submission is the one under judgment now: {current}."
		),
		NothingToReplace => (
			"candidate_not_pending", FailsAgain,
			"No submission is under judgment that this one could replace."
		),
		NotSubmitter { current: CandidateId } => (
			"candidate_not_yours", FailsAgain,
			"Only the Run that submitted {current} can replace it. Another submission waits in the queue."
		),
		NoQuestion => (
			"candidate_asks_nothing", FailsAgain,
			"The submission does not wait for a person."
		),
	}
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CompletionCandidate {
	pub id: CandidateId,
	pub workspace_id: WorkspaceId,
	pub task_id: TaskId,
	pub goal_revision: GoalRevision,
	pub submitter_run_id: RunId,
	/// Equal for equal answers and versions, whoever submits them.
	pub content_fingerprint: String,
	pub answer_text: String,
	pub artifact_versions: Vec<ArtifactVersionRef>,
	pub status: CandidateStatus,
	pub created_at: DateTime<Utc>,
}

impl CompletionCandidate {
	pub(crate) fn belongs_to(&self, task: &Task) -> bool {
		self.workspace_id == task.workspace_id && self.task_id == task.id
	}
	fn pending_for(&self, task: &Task) -> bool {
		self.belongs_to(task)
			&& self.goal_revision == task.current_goal_revision
			&& self.status == CandidateStatus::PendingJudgment
	}
}

/// What a Run submits.
#[derive(Debug, Clone)]
pub struct Submission {
	pub id: CandidateId,
	/// The Goal the Agent worked for.
	pub goal_revision: GoalRevision,
	pub answer_text: String,
	pub artifact_versions: Vec<ArtifactVersionRef>,
	/// The submission under judgment this one takes the place of.
	pub replaces: Option<CandidateId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Submitted {
	/// The next one to judge.
	Pending(CandidateId),
	/// Judged after the one under judgment, if the Task still needs a result then.
	Queued(CandidateId),
	/// The same content was submitted before, by anyone: that submission stands for this one, with
	/// the verdict it may have.
	Same(CandidateId),
}

fn fingerprint(answer: &str, versions: &[ArtifactVersionRef]) -> String {
	digest(&json!({ "answer": answer, "artifact_versions": versions }))
}

/// The submission under judgment, or next for it. There is at most one.
pub fn active<'a>(
	task: &Task,
	candidates: &'a [CompletionCandidate],
) -> Option<&'a CompletionCandidate> {
	candidates.iter().find(|c| c.pending_for(task))
}

/// Take a submission. `candidates` holds all of the Task's, read and written in one transaction
/// with the Task: that is what lets exactly one of two racing replacements through.
pub fn submit(
	task: &Task,
	candidates: &mut Vec<CompletionCandidate>,
	new: Submission,
	by: &TaskRun,
	authority: &RunAuthority,
	published: &[Artifact],
	now: DateTime<Utc>,
) -> Result<Submitted> {
	task.require_active()?;
	by.admits_work_on(task.workspace_id, task.id, authority, now)?;
	if new.goal_revision != task.current_goal_revision {
		return Err(TaskRefusal::GoalMoved {
			current: task.current_goal_revision,
		}
		.into());
	}
	if new.answer_text.trim().is_empty()
		|| new.answer_text.chars().count() > MAX_ANSWER_CHARS
		|| new.artifact_versions.len() > MAX_VERSIONS
	{
		return Err(Error::Invalid(
			"a submission has an answer of 1 to 100000 characters and at most 200 Artifact versions"
				.into(),
		));
	}
	require_published(&new.artifact_versions, task, published)?;
	let mut versions = new.artifact_versions;
	versions.sort_unstable();
	versions.dedup();
	let content_fingerprint = fingerprint(&new.answer_text, &versions);

	let active = candidates.iter().position(|c| c.pending_for(task));
	if let Some(expected) = new.replaces {
		let current = active
			.map(|index| &candidates[index])
			.ok_or(CandidateRefusal::NothingToReplace)?;
		if current.id != expected {
			return Err(CandidateRefusal::Stale {
				current: current.id,
			}
			.into());
		}
		if current.submitter_run_id != by.id {
			return Err(CandidateRefusal::NotSubmitter {
				current: current.id,
			}
			.into());
		}
	}
	if let Some(same) = candidates.iter().find(|c| {
		c.belongs_to(task)
			&& c.status != CandidateStatus::Superseded
			&& c.goal_revision == new.goal_revision
			&& c.content_fingerprint == content_fingerprint
	}) {
		return Ok(Submitted::Same(same.id));
	}
	let status = match (active, new.replaces) {
		(Some(index), Some(_)) => {
			candidates[index].status = CandidateStatus::Superseded;
			CandidateStatus::PendingJudgment
		}
		(Some(_), None) => CandidateStatus::Queued,
		(None, _) => CandidateStatus::PendingJudgment,
	};
	candidates.push(CompletionCandidate {
		id: new.id,
		workspace_id: task.workspace_id,
		task_id: task.id,
		goal_revision: new.goal_revision,
		submitter_run_id: by.id,
		content_fingerprint,
		answer_text: new.answer_text,
		artifact_versions: versions,
		status,
		created_at: now,
	});
	Ok(if status == CandidateStatus::Queued {
		Submitted::Queued(new.id)
	} else {
		Submitted::Pending(new.id)
	})
}

/// The Goal changed with its Requester's consent: what was submitted for a former revision is not
/// judged any more, queued or not. Returns what this ended.
pub fn invalidate_former(
	candidates: &mut [CompletionCandidate],
	current: &Goal,
) -> Vec<CandidateId> {
	candidates
		.iter_mut()
		.filter(|c| {
			c.workspace_id == current.workspace_id
				&& c.task_id == current.task_id
				&& c.goal_revision < current.revision
		})
		.filter(|c| {
			matches!(
				c.status,
				CandidateStatus::PendingJudgment
					| CandidateStatus::Queued
					| CandidateStatus::NeedsHumanDecision
			)
		})
		.map(|c| {
			c.status = CandidateStatus::Superseded;
			c.id
		})
		.collect()
}

/// Move the oldest waiting submission up once nothing is under judgment, if the Task still needs a
/// result.
pub fn promote_next(task: &Task, candidates: &mut [CompletionCandidate]) -> Option<CandidateId> {
	if !task.status.is_open() || active(task, candidates).is_some() {
		return None;
	}
	let next = candidates
		.iter_mut()
		.filter(|c| {
			c.belongs_to(task)
				&& c.status == CandidateStatus::Queued
				&& c.goal_revision == task.current_goal_revision
		})
		.min_by_key(|c| (c.created_at, c.id))?;
	next.status = CandidateStatus::PendingJudgment;
	Some(next.id)
}

/// What a person can say about a gap the judge could not close.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", content = "words", rename_all = "snake_case")]
pub enum GapAnswer {
	/// A choice the Goal left to them. It is evidence of that choice and of nothing else.
	Preference(String),
	/// Something the judge could not find out.
	Information(String),
	/// They find the result good as it is. That is an opinion: the Goal says what is needed.
	AcceptsAsIs(String),
}

/// What an answer leads to. None of them completes the Task.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AfterAnswer {
	/// The judge examines the submission again, with the answer in the conversation.
	JudgeAgain(Submitted),
	/// The gap is still there. The Requester can revise the Goal instead.
	StillOpen,
}

/// The Requester or an Administrator answers for a submission the judge could not decide.
pub fn answer_gap(
	task: &Task,
	candidates: &mut [CompletionCandidate],
	candidate: CandidateId,
	by: Access,
	answer: &GapAnswer,
) -> Result<AfterAnswer> {
	by.within(task.workspace_id)?;
	by.require_requester_or_administrator(task.requester_identity_id)?;
	task.require_open()?;
	let is_taken = active(task, candidates).is_some();
	let waiting = candidates
		.iter_mut()
		.find(|c| {
			c.id == candidate
				&& c.belongs_to(task)
				&& c.goal_revision == task.current_goal_revision
				&& c.status == CandidateStatus::NeedsHumanDecision
		})
		.ok_or(CandidateRefusal::NoQuestion)?;
	let (GapAnswer::Preference(words)
	| GapAnswer::Information(words)
	| GapAnswer::AcceptsAsIs(words)) = answer;
	if words.trim().is_empty() {
		return Err(Error::Invalid("an answer has words".into()));
	}
	Ok(match answer {
		GapAnswer::AcceptsAsIs(_) => AfterAnswer::StillOpen,
		GapAnswer::Preference(_) | GapAnswer::Information(_) if is_taken => {
			waiting.status = CandidateStatus::Queued;
			AfterAnswer::JudgeAgain(Submitted::Queued(candidate))
		}
		GapAnswer::Preference(_) | GapAnswer::Information(_) => {
			waiting.status = CandidateStatus::PendingJudgment;
			AfterAnswer::JudgeAgain(Submitted::Pending(candidate))
		}
	})
}
