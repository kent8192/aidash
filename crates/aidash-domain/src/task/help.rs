//! Who joins a Task after its first Runs: help an Agent asks for, and fresh Runs once everyone has
//! left (ADR 0283).
//!
//! Asking assigns no work. A Run that joins reads the Board and chooses for itself.
use super::{AgentRef, RunAuthority, RunKind, Task, TaskRun, TaskStatus};
use crate::budgets::Room;
use crate::candidate::{CandidateStatus, CompletionCandidate};
use crate::ids::{GoalRevision, RunId, TaskId};
use crate::text::{refusals, text_enum};
use crate::{Error, Result};
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

const MAX_NEED_CHARS: usize = 2_000;

text_enum! {
	pub enum HelpStatus {
		/// Eligible, and waits for a Slot. It counts as demand even with no Worker running.
		Waiting => "waiting",
		/// A Run has joined for it.
		Admitted => "admitted",
		/// The Task ended or its Goal changed first.
		Dropped => "dropped",
	}
}

refusals! {
	/// Why nobody joins for a request right now.
	pub enum HelpRefusal {
		AtConcurrencyLimit { limit: u16 } => (
			"concurrency_limit", MaySucceed,
			"All {limit} Runs the Task may have at work at the same time are at work."
		),
		NoBudget => (
			"no_budget", MaySucceed,
			"No Budget is left for more work beside what is kept for the Goal judge."
		),
	}
}

/// One need of a Task, whoever noticed it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HelpRequest {
	pub task_id: TaskId,
	pub goal_revision: GoalRevision,
	pub agent: AgentRef,
	pub need: String,
	/// Everyone who asked for the same. The request is one all the same.
	pub requested_by: Vec<RunId>,
	pub status: HelpStatus,
	pub admitted_run_id: Option<RunId>,
	pub created_at: DateTime<Utc>,
}

/// Case and spacing do not make another need.
fn normalized(need: &str) -> String {
	need.split_whitespace()
		.map(str::to_lowercase)
		.collect::<Vec<_>>()
		.join(" ")
}

impl HelpRequest {
	pub fn new(
		task: &Task,
		asking: &TaskRun,
		authority: &RunAuthority,
		agent: AgentRef,
		need: &str,
		now: DateTime<Utc>,
	) -> Result<Self> {
		task.require_active()?;
		asking.admits_work_on(task.workspace_id, task.id, authority, now)?;
		let need = need.trim();
		if need.is_empty() || need.chars().count() > MAX_NEED_CHARS {
			return Err(Error::Invalid(
				"a request for help says in 1 to 2000 characters what is needed".into(),
			));
		}
		Ok(Self {
			task_id: task.id,
			goal_revision: task.current_goal_revision,
			agent,
			need: need.to_owned(),
			requested_by: vec![asking.id],
			status: HelpStatus::Waiting,
			admitted_run_id: None,
			created_at: now,
		})
	}

	fn is_same_as(&self, other: &Self) -> bool {
		self.task_id == other.task_id
			&& self.goal_revision == other.goal_revision
			&& self.agent.agent_id == other.agent.agent_id
			&& normalized(&self.need) == normalized(&other.need)
	}

	/// Join `asked` to the open request for the same need, or keep it as a new one.
	///
	/// `open` holds the requests that wait and those whose Run is still at work: asking again for
	/// what someone has taken on brings no second Run.
	pub fn coalesce(asked: Self, open: &mut [Self]) -> Coalesced {
		let same = open
			.iter()
			.position(|r| r.status != HelpStatus::Dropped && r.is_same_as(&asked));
		match same {
			Some(index) => {
				for run in asked.requested_by {
					if !open[index].requested_by.contains(&run) {
						open[index].requested_by.push(run);
					}
				}
				Coalesced::Existing(index)
			}
			None => Coalesced::New(asked),
		}
	}

	/// Let a Run join, if the Task has room for it. The request stays as it is when no Slot is
	/// free: that is what tells Kubernetes to add one.
	pub fn admit(
		&mut self,
		task: &Task,
		at_work: u16,
		room: Room,
		free_slots: u64,
		id: RunId,
		now: DateTime<Utc>,
	) -> Result<Admission> {
		if let Some(run) = self.admitted_run_id {
			return Ok(Admission::Already(run));
		}
		if !task.status.is_open() || task.current_goal_revision != self.goal_revision {
			self.status = HelpStatus::Dropped;
			return Ok(Admission::Dropped);
		}
		task.require_active()?;
		if at_work >= task.max_concurrency {
			return Err(HelpRefusal::AtConcurrencyLimit {
				limit: task.max_concurrency,
			}
			.into());
		}
		if !room.for_participants {
			return Err(HelpRefusal::NoBudget.into());
		}
		if free_slots == 0 {
			return Ok(Admission::WaitsForSlot);
		}
		self.status = HelpStatus::Admitted;
		self.admitted_run_id = Some(id);
		let run = TaskRun::ready(id, task, RunKind::Participant, self.agent.clone(), now);
		Ok(Admission::Joined(Box::new(run)))
	}
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Coalesced {
	New(HelpRequest),
	/// The position of the open request that now covers it.
	Existing(usize),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Admission {
	Joined(Box<TaskRun>),
	Already(RunId),
	WaitsForSlot,
	Dropped,
}

/// What the host does for a Task whose participants may all have left.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Next {
	/// Somebody works or waits for an answer of their own, or the Task has ended or waits.
	Nothing,
	/// Let the judgment that is pending finish first.
	AwaitJudgment,
	/// Start this many fresh Runs that review the Board and the published Artifacts.
	Review { runs: u16 },
	/// No Budget is left for more work. It goes on once there is.
	AwaitBudget,
	/// Only the Requester can say how to go on.
	AskRequester,
}

/// Neither an empty Board nor everyone having left says that the Goal is met, so the only ways
/// out are a judgment, a review or a question. `judge_is_at_work` tells whether an attempt is
/// under way: at the attempt limit, that one still finishes.
pub fn next_after_leaving(
	task: &Task,
	runs: &[TaskRun],
	candidates: &[CompletionCandidate],
	judge_is_at_work: bool,
	room: Room,
) -> Next {
	let someone_is_left = runs.iter().any(|run| {
		run.workspace_id == task.workspace_id
			&& run.task_id == task.id
			&& run.role_kind == RunKind::Participant
			&& !run.phase.has_ended()
	});
	if task.status != TaskStatus::Active || someone_is_left {
		return Next::Nothing;
	}
	let any = |wanted: CandidateStatus| {
		candidates.iter().any(|c| {
			c.belongs_to(task)
				&& c.status == wanted
				&& c.goal_revision == task.current_goal_revision
		})
	};
	let can_judge = task.started_judgment_attempts < task.max_judgment_attempts;
	let is_submitted = any(CandidateStatus::PendingJudgment) || any(CandidateStatus::Queued);
	if judge_is_at_work || (is_submitted && can_judge) {
		return Next::AwaitJudgment;
	}
	let waits_for_person = is_submitted || any(CandidateStatus::NeedsHumanDecision);
	if waits_for_person || task.all_retired_review_rounds >= task.max_all_retired_review_rounds {
		return Next::AskRequester;
	}
	if !room.for_participants {
		return Next::AwaitBudget;
	}
	Next::Review {
		runs: task.initial_participants,
	}
}
