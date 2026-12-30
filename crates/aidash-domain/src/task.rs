//! The shared Task: one Goal, one outcome and one set of limits for all of its Runs (ADR 0283).
//!
//! Its participants are equal peers. None assigns work to another, and none decides that the Goal
//! is met. Only an independent judgment completes a Task ([`crate::judgment`]).
use crate::ids::{CandidateId, DutyEventId, GoalRevision, IdentityId, TaskId, WorkspaceId};
use crate::text::{refusals, text_enum};
use crate::workspace::Access;
use crate::{Error, ForbiddenReason, Result};
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

pub mod goal;
pub mod help;
pub mod run;
pub mod specialist;

pub use goal::{Goal, GoalChange, GoalProposal, GoalText};
pub use run::{
	AgentRef, Leave, RunAuthority, RunKind, RunPhase, RunRefusal, Stall, TaskRun, WaitReason,
};

/// How many participants start on a new Task unless its Requester says otherwise.
pub const DEFAULT_INITIAL_PARTICIPANTS: u16 = 3;
pub const DEFAULT_MAX_CONCURRENCY: u16 = 8;
pub const DEFAULT_MAX_JUDGMENT_ATTEMPTS: u32 = 5;
pub const DEFAULT_MAX_REVIEW_ROUNDS: u32 = 3;
/// What a Task without its own amount keeps for its Goal judge: half a credit.
pub const DEFAULT_JUDGE_HEADROOM_NANOCREDITS: i64 = 500_000_000;
/// The most Runs of one Task that execute at the same time (ADR 0287).
pub const MAX_CONCURRENCY: u16 = 1024;
const MAX_ATTEMPTS: u32 = 100;
const MAX_TITLE_CHARS: usize = 200;

text_enum! {
	pub enum TaskStatus {
		Active => "active",
		/// Nothing can go on until the Requester answers. Holds no Slot.
		WaitingForHuman => "waiting_for_human",
		/// The independent Goal judge found the Goal met.
		Completed => "completed",
		/// A person ended it.
		Stopped => "stopped",
		/// Aidash could not carry it on.
		Failed => "failed",
	}
}

impl TaskStatus {
	pub fn is_open(self) -> bool {
		matches!(self, Self::Active | Self::WaitingForHuman)
	}
}

refusals! {
	/// Why a Task did not take a change.
	pub enum TaskRefusal {
		Closed => ("task_closed", FailsAgain, "The Task has ended."),
		Waiting => ("task_waiting", MaySucceed, "The Task waits for an answer from its Requester."),
		NotWaiting => ("task_not_waiting", FailsAgain, "The Task does not wait for an answer."),
		GoalMoved { current: GoalRevision } => (
			"goal_moved", FailsAgain,
			"The Goal has changed since. Its current revision is {current}."
		),
		JudgmentLimit { attempts: u32 } => (
			"judgment_limit", FailsAgain,
			"All {attempts} judgment attempts of the Task have been started. Its Requester decides how to go on."
		),
		ReviewLimit { rounds: u32 } => (
			"review_limit", FailsAgain,
			"All {rounds} reviews of the Task have been started. Its Requester decides how to go on."
		),
	}
}

/// The limits a Requester sets before work begins.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct TaskLimits {
	/// How many participants start at once: 1 to [`MAX_CONCURRENCY`].
	pub initial_participants: u16,
	/// How many of its Runs may execute at the same time, with peers that join later: from
	/// `initial_participants` to [`MAX_CONCURRENCY`].
	pub max_concurrency: u16,
	/// What the Task may spend inside the limits of its Workspace and Tenant; `None` sets no lower
	/// one.
	pub budget_limit_nanocredits: Option<i64>,
	/// The part of the allowance only the Goal judge may use. `None` takes a tenth of the Task's
	/// limit, or [`DEFAULT_JUDGE_HEADROOM_NANOCREDITS`] without one.
	pub judge_headroom_nanocredits: Option<i64>,
	/// How many judgments may start, with those whose verdict is discarded.
	pub max_judgment_attempts: u32,
	/// How many times fresh Runs look for missed work after everyone has left.
	pub max_all_retired_review_rounds: u32,
}

impl Default for TaskLimits {
	fn default() -> Self {
		Self {
			initial_participants: DEFAULT_INITIAL_PARTICIPANTS,
			max_concurrency: DEFAULT_MAX_CONCURRENCY,
			budget_limit_nanocredits: None,
			judge_headroom_nanocredits: None,
			max_judgment_attempts: DEFAULT_MAX_JUDGMENT_ATTEMPTS,
			max_all_retired_review_rounds: DEFAULT_MAX_REVIEW_ROUNDS,
		}
	}
}

impl TaskLimits {
	fn headroom(&self) -> i64 {
		self.judge_headroom_nanocredits.unwrap_or_else(|| {
			self.budget_limit_nanocredits
				.map_or(DEFAULT_JUDGE_HEADROOM_NANOCREDITS, |limit| limit / 10)
		})
	}

	pub fn validate(&self) -> Result<()> {
		let refuse = |why: &str| Err(Error::Invalid(why.into()));
		if self.initial_participants == 0 {
			return refuse("a Task starts with one participant or more");
		}
		if self.max_concurrency < self.initial_participants
			|| self.max_concurrency > MAX_CONCURRENCY
		{
			return refuse("max_concurrency covers the initial participants and is at most 1024");
		}
		if !(1..=MAX_ATTEMPTS).contains(&self.max_judgment_attempts)
			|| self.max_all_retired_review_rounds > MAX_ATTEMPTS
		{
			return refuse("a Task has 1 to 100 judgment attempts and at most 100 reviews");
		}
		let headroom = self.headroom();
		if headroom < 0 {
			return refuse("the Goal judge's headroom cannot be negative");
		}
		require_room_for_work(self.budget_limit_nanocredits, headroom)
	}
}

/// With no room beside the judge's headroom, only the judge could ever spend.
fn require_room_for_work(limit: Option<i64>, headroom: i64) -> Result<()> {
	if limit.is_some_and(|limit| limit <= headroom) {
		return Err(Error::Invalid(
			"the Task's Budget must exceed the headroom kept for its Goal judge".into(),
		));
	}
	Ok(())
}

/// What starts a Task. A Duty event and a direct request use the same entry point (ADR 0290).
#[derive(Debug, Clone)]
pub struct NewTask {
	pub id: TaskId,
	pub workspace_id: WorkspaceId,
	/// Whoever asked, or whoever answers for the Duty.
	pub requester: IdentityId,
	pub title: String,
	pub goal: GoalText,
	pub limits: TaskLimits,
	pub duty_event_id: Option<DutyEventId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Task {
	pub id: TaskId,
	pub workspace_id: WorkspaceId,
	/// Who asked for it, and the one person who agrees to a change of its Goal.
	pub requester_identity_id: IdentityId,
	pub title: String,
	pub status: TaskStatus,
	pub current_goal_revision: GoalRevision,
	pub initial_participants: u16,
	pub max_concurrency: u16,
	pub budget_limit_nanocredits: Option<i64>,
	pub judge_headroom_nanocredits: i64,
	pub max_judgment_attempts: u32,
	/// Counts every judgment that began, with those whose verdict was discarded. Never lowered.
	pub started_judgment_attempts: u32,
	pub max_all_retired_review_rounds: u32,
	/// Counts every review that began, across restarts and replacements. Never lowered.
	pub all_retired_review_rounds: u32,
	/// The submission the Goal judge accepted.
	pub deliverable_candidate_id: Option<CandidateId>,
	pub duty_event_id: Option<DutyEventId>,
	pub created_at: DateTime<Utc>,
	pub updated_at: DateTime<Utc>,
}

impl Task {
	/// Work starts at once on the first Goal; nobody confirms it.
	pub fn start(new: NewTask, now: DateTime<Utc>) -> Result<(Self, Goal)> {
		new.limits.validate()?;
		let title = new.title.trim();
		if title.is_empty()
			|| title.chars().count() > MAX_TITLE_CHARS
			|| title.chars().any(char::is_control)
		{
			return Err(Error::Invalid(
				"a Task title has 1 to 200 printable characters".into(),
			));
		}
		let goal = Goal {
			workspace_id: new.workspace_id,
			task_id: new.id,
			revision: GoalRevision::FIRST,
			text: new.goal,
			agreed_by: new.requester,
			created_at: now,
		};
		let task = Self {
			id: new.id,
			workspace_id: new.workspace_id,
			requester_identity_id: new.requester,
			title: title.to_owned(),
			status: TaskStatus::Active,
			current_goal_revision: GoalRevision::FIRST,
			initial_participants: new.limits.initial_participants,
			max_concurrency: new.limits.max_concurrency,
			budget_limit_nanocredits: new.limits.budget_limit_nanocredits,
			judge_headroom_nanocredits: new.limits.headroom(),
			max_judgment_attempts: new.limits.max_judgment_attempts,
			started_judgment_attempts: 0,
			max_all_retired_review_rounds: new.limits.max_all_retired_review_rounds,
			all_retired_review_rounds: 0,
			deliverable_candidate_id: None,
			duty_event_id: new.duty_event_id,
			created_at: now,
			updated_at: now,
		};
		Ok((task, goal))
	}

	/// The Agents of the first Runs. Fewer Agents than participants means that several Runs of one
	/// Agent version take part, each on its own.
	pub fn first_participants(&self, agents: &[AgentRef]) -> Result<Vec<AgentRef>> {
		if agents.is_empty() {
			return Err(Error::Invalid("a Task needs an Agent to work on it".into()));
		}
		Ok(agents
			.iter()
			.cycle()
			.take(self.initial_participants.into())
			.cloned()
			.collect())
	}

	pub fn require_open(&self) -> std::result::Result<(), TaskRefusal> {
		if self.status.is_open() {
			Ok(())
		} else {
			Err(TaskRefusal::Closed)
		}
	}

	/// New work, a new Run and a new judgment need this. A Run that waits for its own answer does
	/// not change it.
	pub fn require_active(&self) -> std::result::Result<(), TaskRefusal> {
		self.require_open()?;
		match self.status {
			TaskStatus::WaitingForHuman => Err(TaskRefusal::Waiting),
			_ => Ok(()),
		}
	}

	/// Nothing can go on without an answer: its Runs give their Slots back.
	pub fn ask_requester(&mut self, now: DateTime<Utc>) -> std::result::Result<(), TaskRefusal> {
		self.require_open()?;
		self.set(TaskStatus::WaitingForHuman, now);
		Ok(())
	}

	/// The Requester or an Administrator says to go on, with more judgments or reviews if the Task
	/// ran out of them. Counts already used stay used.
	pub fn go_on(&mut self, by: Access, allow: MoreRoom, now: DateTime<Utc>) -> Result<()> {
		by.within(self.workspace_id)?;
		by.require_requester_or_administrator(self.requester_identity_id)?;
		self.require_open()?;
		if self.status != TaskStatus::WaitingForHuman {
			return Err(TaskRefusal::NotWaiting.into());
		}
		let judgments = self
			.max_judgment_attempts
			.saturating_add(allow.judgment_attempts);
		let reviews = self
			.max_all_retired_review_rounds
			.saturating_add(allow.review_rounds);
		if judgments > MAX_ATTEMPTS || reviews > MAX_ATTEMPTS {
			return Err(Error::Invalid(
				"a Task has at most 100 judgment attempts and 100 reviews".into(),
			));
		}
		self.max_judgment_attempts = judgments;
		self.max_all_retired_review_rounds = reviews;
		self.set(TaskStatus::Active, now);
		Ok(())
	}

	/// Change what the open Task may spend, so that Runs that wait for money can go on. What it
	/// keeps for its Goal judge stays the same.
	///
	/// It does not ask who wants the change: the caller has checked that the person may answer for
	/// the Task ([`Access::require_requester_or_administrator`]).
	pub fn update_budget_limit(
		&mut self,
		budget_limit_nanocredits: Option<i64>,
		now: DateTime<Utc>,
	) -> Result<()> {
		self.require_open()?;
		require_room_for_work(budget_limit_nanocredits, self.judge_headroom_nanocredits)?;
		self.budget_limit_nanocredits = budget_limit_nanocredits;
		self.updated_at = now;
		Ok(())
	}

	/// Its Requester or an Administrator ends it. Published Artifacts, costs and pending external
	/// operations stay as they are.
	pub fn stop(&mut self, by: Access, now: DateTime<Utc>) -> Result<()> {
		by.within(self.workspace_id)?;
		by.require_requester_or_administrator(self.requester_identity_id)?;
		self.require_open()?;
		self.set(TaskStatus::Stopped, now);
		Ok(())
	}

	/// Aidash cannot carry it on, whoever would answer.
	pub fn fail(&mut self, now: DateTime<Utc>) -> std::result::Result<(), TaskRefusal> {
		self.require_open()?;
		self.set(TaskStatus::Failed, now);
		Ok(())
	}

	/// Count a judgment before it starts, so that a crash cannot hide it.
	pub(crate) fn begin_judgment(
		&mut self,
		now: DateTime<Utc>,
	) -> std::result::Result<u32, TaskRefusal> {
		self.require_active()?;
		if self.started_judgment_attempts >= self.max_judgment_attempts {
			return Err(TaskRefusal::JudgmentLimit {
				attempts: self.max_judgment_attempts,
			});
		}
		self.started_judgment_attempts += 1;
		self.updated_at = now;
		Ok(self.started_judgment_attempts)
	}

	/// Count a review by fresh Runs before they start.
	pub fn begin_review(&mut self, now: DateTime<Utc>) -> std::result::Result<u32, TaskRefusal> {
		self.require_active()?;
		if self.all_retired_review_rounds >= self.max_all_retired_review_rounds {
			return Err(TaskRefusal::ReviewLimit {
				rounds: self.max_all_retired_review_rounds,
			});
		}
		self.all_retired_review_rounds += 1;
		self.updated_at = now;
		Ok(self.all_retired_review_rounds)
	}

	/// The Goal judge found the Goal met by this submission. Only [`crate::judgment`] calls it: a
	/// person's acceptance has no way here.
	pub(crate) fn complete(&mut self, candidate: CandidateId, now: DateTime<Utc>) {
		self.deliverable_candidate_id = Some(candidate);
		self.set(TaskStatus::Completed, now);
	}

	fn set(&mut self, status: TaskStatus, now: DateTime<Utc>) {
		self.status = status;
		self.updated_at = now;
	}

	fn require_requester(&self, by: Access) -> Result<()> {
		by.within(self.workspace_id)?;
		if by.identity_id() == self.requester_identity_id {
			Ok(())
		} else {
			Err(Error::ForbiddenBecause(ForbiddenReason::RequesterOnly))
		}
	}
}

/// Who acts, with the current proof that they may.
#[derive(Debug, Clone, Copy)]
pub enum Actor<'a> {
	Person(Access),
	Run(&'a TaskRun, &'a RunAuthority),
}

impl Actor<'_> {
	/// Whether they may act in `workspace` right now.
	pub fn within(self, workspace: WorkspaceId, now: DateTime<Utc>) -> Result<()> {
		match self {
			Self::Person(access) => access.within(workspace),
			Self::Run(run, authority) => {
				run.admits(authority, now)?;
				if run.workspace_id == workspace {
					Ok(())
				} else {
					Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope))
				}
			}
		}
	}
}

/// What a person adds when they tell a waiting Task to go on.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct MoreRoom {
	pub judgment_attempts: u32,
	pub review_rounds: u32,
}
