//! Judging one submission against the whole Goal (ADR 0285).
//!
//! The Goal judge is a Run of its own. It may look at everything the submitter could, repairs
//! nothing and assigns nothing. A judgment is counted when it begins and paid for as it goes; its
//! verdict decides only the submission and the Goal revision it was begun for. This module is the
//! only way to a completed Task, and no answer of a person leads into it.
use crate::candidate::{CandidateStatus, CompletionCandidate, promote_next};
use crate::ids::{CandidateId, GoalRevision, JudgmentId, RunId, TaskId, WorkspaceId};
use crate::task::{RunAuthority, RunKind, Task, TaskRun};
use crate::text::{refusals, text_enum};
use crate::{Error, Result};
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

pub mod policy;
pub mod verdict;

pub use policy::{
	GoalJudgePolicy, JudgeCandidateModel, JudgeSelection, MAX_GOAL_JUDGE_MODELS, select_goal_judge,
};
pub use verdict::{Affected, Defect, Verdict};

/// How many model calls one judgment may make, retries included (ADR 0273).
pub const MAX_JUDGE_DISPATCHES: u32 = 40;

text_enum! {
	pub enum AttemptState {
		/// The judge investigates.
		Investigating => "investigating",
		/// The verdict is stored and paid for, and not applied yet. Recovery applies it.
		VerdictRecorded => "verdict_recorded",
		/// The verdict decided the submission.
		Adopted => "adopted",
		/// The submission or the Goal moved on first. Still counted, still paid for.
		Discarded => "discarded",
		/// It ended without a verdict.
		Inconclusive => "inconclusive",
	}
}

refusals! {
	/// Why a judgment did not begin, go on or decide.
	pub enum JudgmentRefusal {
		NotUnderJudgment => (
			"candidate_not_under_judgment", FailsAgain,
			"The submission is not the one under judgment for the current Goal."
		),
		/// Recovery continues it. A second one would be counted and paid for twice.
		Underway { judgment: JudgmentId } => (
			"judgment_underway", MaySucceed,
			"Judgment {judgment} of this submission is still going on."
		),
		NotItsJudge => (
			"not_its_judge", FailsAgain,
			"This Run is not the Goal judge of this submission."
		),
		Decided => ("judgment_decided", FailsAgain, "The judgment has its verdict already."),
		AllowanceUsed { calls: u32 } => (
			"judge_allowance_used", FailsAgain,
			"The judgment has made all {calls} of its model calls."
		),
	}
}

/// One started judgment of one submission.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct JudgmentAttempt {
	pub id: JudgmentId,
	pub workspace_id: WorkspaceId,
	pub task_id: TaskId,
	pub candidate_id: CandidateId,
	pub goal_revision: GoalRevision,
	pub judge_run_id: RunId,
	/// Which of the Task's attempts it is.
	pub number: u32,
	pub state: AttemptState,
	/// Model calls made so far. A restart gives none back.
	pub dispatches: u32,
	pub verdict: Option<Verdict>,
	pub started_at: DateTime<Utc>,
	pub settled_at: Option<DateTime<Utc>>,
}

/// What applying a verdict did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Applied {
	/// The Goal is met: the submitted versions are the Deliverable, and the Runs wind down.
	Completed,
	/// Post each defect on the Board. `next` is the waiting submission that moved up.
	Defects {
		defects: Vec<Defect>,
		next: Option<CandidateId>,
	},
	/// Ask the Requester. No Slot is held meanwhile.
	AskHuman {
		question: String,
		next: Option<CandidateId>,
	},
	/// It came too late to decide anything.
	Discarded,
	/// It was applied before.
	Repeated,
}

impl JudgmentAttempt {
	/// Begin a judgment. The Task's count goes up in the same transaction, before the judge's first
	/// call: a crash cannot make an attempt free. `earlier` holds the attempts at this submission.
	pub fn begin(
		id: JudgmentId,
		task: &mut Task,
		candidate: &CompletionCandidate,
		earlier: &[Self],
		judge: RunId,
		now: DateTime<Utc>,
	) -> Result<Self> {
		if !is_under_judgment(task, candidate) {
			return Err(JudgmentRefusal::NotUnderJudgment.into());
		}
		if let Some(open) = earlier
			.iter()
			.find(|a| a.candidate_id == candidate.id && a.is_open())
		{
			return Err(JudgmentRefusal::Underway { judgment: open.id }.into());
		}
		let number = task.begin_judgment(now)?;
		Ok(Self {
			id,
			workspace_id: task.workspace_id,
			task_id: task.id,
			candidate_id: candidate.id,
			goal_revision: candidate.goal_revision,
			judge_run_id: judge,
			number,
			state: AttemptState::Investigating,
			dispatches: 0,
			verdict: None,
			started_at: now,
			settled_at: None,
		})
	}

	/// Whether it still has something to do.
	pub fn is_open(&self) -> bool {
		matches!(
			self.state,
			AttemptState::Investigating | AttemptState::VerdictRecorded
		)
	}

	fn require_judge(
		&self,
		judge: &TaskRun,
		authority: &RunAuthority,
		now: DateTime<Utc>,
	) -> Result<()> {
		if judge.id != self.judge_run_id
			|| judge.workspace_id != self.workspace_id
			|| judge.task_id != self.task_id
			|| judge.role_kind != RunKind::GoalJudge
		{
			return Err(JudgmentRefusal::NotItsJudge.into());
		}
		judge.admits(authority, now)?;
		Ok(())
	}

	/// Count a model call before it leaves. A retry of the same call is counted here too, and is
	/// no new attempt of the Task.
	pub fn begin_dispatch(
		&mut self,
		judge: &TaskRun,
		authority: &RunAuthority,
		now: DateTime<Utc>,
	) -> Result<()> {
		self.require_judge(judge, authority, now)?;
		if self.state != AttemptState::Investigating {
			return Err(JudgmentRefusal::Decided.into());
		}
		if self.dispatches >= MAX_JUDGE_DISPATCHES {
			return Err(JudgmentRefusal::AllowanceUsed {
				calls: MAX_JUDGE_DISPATCHES,
			}
			.into());
		}
		self.dispatches += 1;
		Ok(())
	}

	/// Store what the judge returned, before anything is decided by it. If applying it then fails,
	/// recovery finds the verdict here and pays for no second one.
	pub fn record(
		&mut self,
		judge: &TaskRun,
		authority: &RunAuthority,
		candidate: &CompletionCandidate,
		verdict: Verdict,
		now: DateTime<Utc>,
	) -> Result<()> {
		self.require_judge(judge, authority, now)?;
		if self.state != AttemptState::Investigating {
			return Err(JudgmentRefusal::Decided.into());
		}
		if candidate.id != self.candidate_id
			|| candidate.workspace_id != self.workspace_id
			|| candidate.task_id != self.task_id
			|| candidate.goal_revision != self.goal_revision
		{
			return Err(Error::Invalid(
				"the verdict is about another submission".into(),
			));
		}
		verdict.validate_for(candidate)?;
		self.verdict = Some(verdict);
		self.state = AttemptState::VerdictRecorded;
		Ok(())
	}

	/// The judge ended without a verdict: its allowance is used up, or its Run failed.
	pub fn give_up(&mut self, now: DateTime<Utc>) {
		if self.state == AttemptState::Investigating {
			self.state = AttemptState::Inconclusive;
			self.settled_at = Some(now);
		}
	}

	/// Let the recorded verdict decide, if it still can. The submission and the Goal revision are
	/// compared here, in the transaction that writes all of them.
	pub fn apply(
		&mut self,
		task: &mut Task,
		candidates: &mut [CompletionCandidate],
		now: DateTime<Utc>,
	) -> Result<Applied> {
		if task.workspace_id != self.workspace_id || task.id != self.task_id {
			return Err(JudgmentRefusal::NotUnderJudgment.into());
		}
		let verdict = match self.state {
			AttemptState::VerdictRecorded => self.verdict.clone(),
			AttemptState::Adopted | AttemptState::Discarded => return Ok(Applied::Repeated),
			AttemptState::Investigating | AttemptState::Inconclusive => None,
		}
		.ok_or_else(|| Error::Conflict("the judgment has no verdict to apply".into()))?;
		let candidate = candidates
			.iter_mut()
			.find(|c| c.id == self.candidate_id && c.belongs_to(task))
			.ok_or_else(|| Error::Invalid("the judged submission is missing".into()))?;
		self.settled_at = Some(now);
		if candidate.goal_revision != self.goal_revision || !is_under_judgment(task, candidate) {
			self.state = AttemptState::Discarded;
			return Ok(Applied::Discarded);
		}
		self.state = AttemptState::Adopted;
		Ok(match verdict {
			Verdict::Met { .. } => {
				candidate.status = CandidateStatus::Accepted;
				task.complete(self.candidate_id, now);
				Applied::Completed
			}
			Verdict::Defect { defects } => {
				candidate.status = CandidateStatus::DefectReported;
				Applied::Defects {
					defects,
					next: promote_next(task, candidates),
				}
			}
			Verdict::NeedsHuman { question, .. } => {
				candidate.status = CandidateStatus::NeedsHumanDecision;
				Applied::AskHuman {
					question,
					next: promote_next(task, candidates),
				}
			}
		})
	}
}

/// Whether a verdict about `candidate` can still decide something.
fn is_under_judgment(task: &Task, candidate: &CompletionCandidate) -> bool {
	task.status.is_open()
		&& candidate.belongs_to(task)
		&& candidate.status == CandidateStatus::PendingJudgment
		&& candidate.goal_revision == task.current_goal_revision
}
