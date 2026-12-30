//! What a Tenant, a Workspace and a Task may spend, and the reservation behind every paid model
//! call (ADR 0285).
//!
//! A call needs room in each Budget around it: the Tenant's for the month, the Workspace's for the
//! month where it has one, and the Task's where it has one.
//!
//! Money is reserved before a call leaves and settled against its receipt, under the attempt that
//! made it. Who still runs, which claim expired and how often a receipt arrives change nothing
//! about that. One credit is a billion nanocredits.
use crate::ids::{AttemptId, ExecutionGeneration, RunId, TaskId, TenantId, WorkspaceId};
use crate::task::{RunAuthority, RunKind};
use crate::text::{refusals, text_enum};
use crate::{Error, Result};
use chrono::{DateTime, Datelike, TimeZone, Utc};
use serde::{Deserialize, Serialize};
use std::fmt;

refusals! {
	/// Why a paid call may not leave.
	pub enum BudgetRefusal {
		TenantExhausted => (
			"tenant_budget_exhausted", MaySucceed,
			"The Tenant's Budget for this month has no room for this call beside what is kept for Goal judgment."
		),
		WorkspaceExhausted => (
			"workspace_budget_exhausted", MaySucceed,
			"The Workspace's Budget for this month has no room for this call beside what is kept for Goal judgment."
		),
		TaskExhausted => (
			"task_budget_exhausted", MaySucceed,
			"The Task's Budget has no room for this call beside what is kept for Goal judgment."
		),
		/// The attempt was reserved for another request, so neither can stand for the other.
		OtherRequest => (
			"attempt_for_another_request", FailsAgain,
			"This attempt was reserved for another request."
		),
	}
}

/// The calendar month in UTC a charge counts against: the one its attempt began in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct BudgetMonth {
	year: i32,
	month: u32,
}

impl BudgetMonth {
	pub fn of(at: DateTime<Utc>) -> Self {
		Self {
			year: at.year(),
			month: at.month(),
		}
	}

	pub fn starts_at(self) -> DateTime<Utc> {
		Utc.with_ymd_and_hms(self.year, self.month, 1, 0, 0, 0)
			.single()
			.expect("the first of a month at midnight UTC exists")
	}

	/// When a Tenant or Workspace may spend again after it has reached its limit.
	pub fn ends_at(self) -> DateTime<Utc> {
		let (year, month) = if self.month == 12 {
			(self.year + 1, 1)
		} else {
			(self.year, self.month + 1)
		};
		Self { year, month }.starts_at()
	}
}

impl fmt::Display for BudgetMonth {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(f, "{:04}-{:02}", self.year, self.month)
	}
}

impl From<BudgetMonth> for String {
	fn from(month: BudgetMonth) -> Self {
		month.to_string()
	}
}

impl TryFrom<String> for BudgetMonth {
	type Error = Error;

	fn try_from(text: String) -> Result<Self> {
		let parsed = text
			.split_once('-')
			.filter(|(year, month)| year.len() == 4 && month.len() == 2)
			.and_then(|(year, month)| Some((year.parse().ok()?, month.parse().ok()?)))
			.filter(|(_, month)| (1..=12).contains(month));
		match parsed {
			Some((year, month)) => Ok(Self { year, month }),
			None => Err(Error::Invalid("a Budget month reads YYYY-MM".into())),
		}
	}
}

/// A Budget as a person sets it.
pub(crate) fn limit(nanocredits: Option<i64>) -> Result<Option<i64>> {
	if nanocredits.is_some_and(|limit| limit < 0) {
		return Err(Error::Invalid("a Budget cannot be negative".into()));
	}
	Ok(nanocredits)
}

text_enum! {
	/// What a paid call is for. Only a Goal judge may use what is kept for judgments.
	pub enum Purpose {
		Participant => "work",
		GoalJudge => "judgment",
		/// Learning from a finished Task. It draws on the Workspace and the Tenant, and not on what
		/// the Task may spend.
		Dreaming => "dreaming",
	}
}

impl From<RunKind> for Purpose {
	fn from(kind: RunKind) -> Self {
		match kind {
			RunKind::Participant => Self::Participant,
			RunKind::GoalJudge => Self::GoalJudge,
			RunKind::Dreaming => Self::Dreaming,
		}
	}
}

/// One limit and what counts against it, read in the transaction that reserves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Allowance {
	/// `None` sets no limit.
	pub limit_nanocredits: Option<i64>,
	/// Settled charges: of this month for a Tenant or Workspace, of its whole life for a Task.
	pub spent_nanocredits: i64,
	/// Reservations whose outcome is not known yet.
	pub reserved_nanocredits: i64,
	/// What is kept for Goal judges: the Task's own amount, or the sum over all open Tasks of the
	/// Workspace or of the Tenant.
	pub judge_headroom_nanocredits: i64,
}

impl Allowance {
	pub const UNLIMITED: Self = Self {
		limit_nanocredits: None,
		spent_nanocredits: 0,
		reserved_nanocredits: 0,
		judge_headroom_nanocredits: 0,
	};

	/// What a call for `purpose` may still take. `None` sets no bound.
	fn left_for(&self, purpose: Purpose) -> Option<i64> {
		let left = self
			.limit_nanocredits?
			.saturating_sub(self.spent_nanocredits)
			.saturating_sub(self.reserved_nanocredits);
		Some(match purpose {
			Purpose::GoalJudge => left,
			Purpose::Participant | Purpose::Dreaming => {
				left.saturating_sub(self.judge_headroom_nanocredits)
			}
		})
	}

	pub fn has_room(&self, purpose: Purpose, amount: i64) -> bool {
		self.left_for(purpose).is_none_or(|left| amount <= left)
	}
}

/// What the Tenant may spend this month over all of its Workspaces.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TenantBudget(pub Allowance);

/// What one Workspace may spend this month.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkspaceBudget(pub Allowance);

/// What one Task may spend in its life, over all of its Runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TaskBudget(pub Allowance);

/// The Budgets around a call, read in the transaction that reserves. One that sets no limit of its
/// own is `None`; the call still draws on those around it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Budgets {
	pub tenant: TenantBudget,
	pub workspace: Option<WorkspaceBudget>,
	pub task: Option<TaskBudget>,
}

impl Budgets {
	/// The outermost Budget without room for `amount`, because raising one inside it helps nobody.
	pub fn admit(&self, purpose: Purpose, amount: i64) -> std::result::Result<(), BudgetRefusal> {
		let task = self.task.filter(|_| purpose != Purpose::Dreaming);
		let has_room = |allowance: Allowance| allowance.has_room(purpose, amount);
		if !has_room(self.tenant.0) {
			Err(BudgetRefusal::TenantExhausted)
		} else if !self.workspace.is_none_or(|budget| has_room(budget.0)) {
			Err(BudgetRefusal::WorkspaceExhausted)
		} else if !task.is_none_or(|budget| has_room(budget.0)) {
			Err(BudgetRefusal::TaskExhausted)
		} else {
			Ok(())
		}
	}
}

/// Whether anything can still be spent. Work that waits for money creates no demand for Workers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Room {
	pub for_participants: bool,
	pub for_judge: bool,
}

impl Room {
	pub fn left(budgets: &Budgets) -> Self {
		let some = |purpose| budgets.admit(purpose, 1).is_ok();
		Self {
			for_participants: some(Purpose::Participant),
			for_judge: some(Purpose::GoalJudge),
		}
	}
}

text_enum! {
	pub enum ReservationState {
		/// The call may have left. The amount stays taken until its outcome is known.
		Dispatched => "dispatched",
		Unknown => "unknown",
		Completed => "completed",
		/// Known not to have left.
		Rejected => "rejected",
	}
}

/// The money of one model call, from before it leaves to its receipt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reservation {
	pub attempt_id: AttemptId,
	/// Who pays, whichever of its Workspaces the call was made in.
	pub tenant_id: TenantId,
	pub workspace_id: WorkspaceId,
	pub task_id: TaskId,
	pub run_id: RunId,
	/// The execution that made the call. A receipt settles it whatever has become of that one.
	pub execution_generation: ExecutionGeneration,
	pub purpose: Purpose,
	pub month: BudgetMonth,
	pub request_digest: String,
	pub reserved_nanocredits: i64,
	pub state: ReservationState,
	pub actual_nanocredits: Option<i64>,
	pub created_at: DateTime<Utc>,
	pub settled_at: Option<DateTime<Utc>>,
}

/// A call about to be paid for.
#[derive(Debug, Clone)]
pub struct NewReservation {
	pub attempt_id: AttemptId,
	/// The Tenant of the Run's Workspace.
	pub tenant_id: TenantId,
	pub authority: RunAuthority,
	pub purpose: Purpose,
	pub request_digest: String,
	/// The most the call can cost.
	pub estimate_nanocredits: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reserved {
	Fresh(Reservation),
	/// The attempt was reserved before a crash or a retry. An open one may have left already, so
	/// it is reconciled and not sent again.
	Recovered(ReservationState),
}

impl Reservation {
	/// Take the money for one attempt. `existing` is the row with the same attempt id, if any.
	pub fn take(
		existing: Option<&Self>,
		new: NewReservation,
		budgets: &Budgets,
		now: DateTime<Utc>,
	) -> Result<Reserved> {
		if new.estimate_nanocredits < 0 {
			return Err(Error::Invalid(
				"an estimated cost cannot be negative".into(),
			));
		}
		if let Some(existing) = existing {
			let is_same = existing.attempt_id == new.attempt_id
				&& existing.tenant_id == new.tenant_id
				&& existing.workspace_id == new.authority.workspace_id
				&& existing.task_id == new.authority.task_id
				&& existing.request_digest == new.request_digest
				&& existing.run_id == new.authority.run_id
				&& existing.purpose == new.purpose;
			return if is_same {
				Ok(Reserved::Recovered(existing.state))
			} else {
				Err(BudgetRefusal::OtherRequest.into())
			};
		}
		budgets.admit(new.purpose, new.estimate_nanocredits)?;
		Ok(Reserved::Fresh(Self {
			attempt_id: new.attempt_id,
			tenant_id: new.tenant_id,
			workspace_id: new.authority.workspace_id,
			task_id: new.authority.task_id,
			run_id: new.authority.run_id,
			execution_generation: new.authority.generation,
			purpose: new.purpose,
			month: BudgetMonth::of(now),
			request_digest: new.request_digest,
			reserved_nanocredits: new.estimate_nanocredits,
			state: ReservationState::Dispatched,
			actual_nanocredits: None,
			created_at: now,
			settled_at: None,
		}))
	}

	/// A lost reply leaves the reservation outstanding. Recovery cannot dispatch it again.
	pub fn mark_unknown(&mut self) {
		if self.state == ReservationState::Dispatched {
			self.state = ReservationState::Unknown;
		}
	}

	/// Record what the provider says the call cost. Returns whether this receipt moved money: a
	/// repeated one does not. It takes no authority, because the money is spent either way.
	pub fn settle(&mut self, actual_nanocredits: i64, now: DateTime<Utc>) -> Result<bool> {
		if actual_nanocredits < 0 {
			return Err(Error::Invalid("a charge cannot be negative".into()));
		}
		if self.state == ReservationState::Completed {
			return Ok(false);
		}
		// A receipt outranks an earlier belief that nothing was sent.
		self.state = ReservationState::Completed;
		self.actual_nanocredits = Some(actual_nanocredits);
		self.settled_at = Some(now);
		Ok(true)
	}

	/// Give the money back. Only for a call that is known not to have left: a timeout, a lost Run
	/// or an expired claim is no such knowledge.
	pub fn release_unsent(&mut self, now: DateTime<Utc>) -> bool {
		if self.state != ReservationState::Dispatched {
			return false;
		}
		self.state = ReservationState::Rejected;
		self.actual_nanocredits = Some(0);
		self.settled_at = Some(now);
		true
	}

	/// What it takes from the allowance: `(spent, reserved)`.
	pub fn counts(&self) -> (i64, i64) {
		match self.state {
			ReservationState::Dispatched | ReservationState::Unknown => {
				(0, self.reserved_nanocredits)
			}
			ReservationState::Completed => (self.actual_nanocredits.unwrap_or(0), 0),
			ReservationState::Rejected => (0, 0),
		}
	}
}
