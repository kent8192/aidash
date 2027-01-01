//! What a model call cost, from before it leaves to its receipt (ADR 0285).
//!
//! A call is written down before it leaves and settled against its receipt, under the attempt that
//! made it. Who still runs, which claim expired and how often a receipt arrives change nothing
//! about that. No amount stops a call. One credit is a billion nanocredits.
use crate::ids::{AttemptId, ExecutionGeneration, RunId, TaskId, TenantId, WorkspaceId};
use crate::task::{RunAuthority, RunKind};
use crate::text::{refusals, text_enum};
use crate::{Error, Result};
use chrono::{DateTime, Datelike, TimeZone, Utc};
use serde::{Deserialize, Serialize};
use std::fmt;

refusals! {
	/// Why an attempt may not be made.
	pub enum AttemptRefusal {
		/// The attempt was made for another request, so neither can stand for the other.
		OtherRequest => (
			"attempt_for_another_request", FailsAgain,
			"This attempt was made for another request."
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

	/// The first moment of the next month.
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
			None => Err(Error::Invalid("a month reads YYYY-MM".into())),
		}
	}
}

text_enum! {
	/// What a call is for.
	pub enum Purpose {
		Participant => "work",
		GoalJudge => "judgment",
		/// Learning from a finished Task. It counts for the Workspace and not for the Task.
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

text_enum! {
	/// How a call is paid for.
	pub enum Payment {
		/// By use, with the key of a Connection.
		Metered => "metered",
		/// Not by use: a subscription covers it, or its endpoint asks for no key.
		Included => "included",
		/// A turn of an External Agent whose requests each have an attempt of their own.
		PerRequest => "per_request",
	}
}

/// What is known about the cost of a call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Charge {
	/// The call may still be under way.
	Pending,
	Known {
		nanocredits: i64,
	},
	/// See [`Payment::Included`].
	Included,
	/// Its answer was lost, or nobody knows its price.
	Unknown,
}

text_enum! {
	pub enum ReservationState {
		/// The call may have left. Nothing is sent again under this attempt.
		Dispatched => "dispatched",
		Unknown => "unknown",
		Completed => "completed",
		/// Known not to have left.
		Rejected => "rejected",
	}
}

/// One model call, from before it leaves to its receipt.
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
	pub payment: Payment,
	pub state: ReservationState,
	/// `None` in a completed call says that nobody told a price.
	pub actual_nanocredits: Option<i64>,
	pub created_at: DateTime<Utc>,
	pub settled_at: Option<DateTime<Utc>>,
}

/// A call about to leave.
#[derive(Debug, Clone)]
pub struct NewReservation {
	pub attempt_id: AttemptId,
	/// The Tenant of the Run's Workspace.
	pub tenant_id: TenantId,
	pub authority: RunAuthority,
	pub purpose: Purpose,
	pub request_digest: String,
	pub payment: Payment,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reserved {
	Fresh(Reservation),
	/// The attempt was written down before a crash or a retry. An open one may have left already, so
	/// it is reconciled and not sent again.
	Recovered(ReservationState),
}

impl Reservation {
	/// Write one attempt down. `existing` is the row with the same attempt id, if any.
	pub fn take(
		existing: Option<&Self>,
		new: NewReservation,
		now: DateTime<Utc>,
	) -> Result<Reserved> {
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
				Err(AttemptRefusal::OtherRequest.into())
			};
		}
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
			payment: new.payment,
			state: ReservationState::Dispatched,
			actual_nanocredits: None,
			created_at: now,
			settled_at: None,
		}))
	}

	/// A lost reply leaves the attempt open for a late receipt. Recovery cannot dispatch it again.
	pub fn mark_unknown(&mut self) {
		if self.state == ReservationState::Dispatched {
			self.state = ReservationState::Unknown;
		}
	}

	/// Record what the provider says the call cost; `None` if nobody knows its price. Returns
	/// whether this receipt changed anything: a repeated one does not. It takes no authority,
	/// because the money is spent either way.
	pub fn settle(&mut self, actual_nanocredits: Option<i64>, now: DateTime<Utc>) -> Result<bool> {
		if actual_nanocredits.is_some_and(|cost| cost < 0) {
			return Err(Error::Invalid("a charge cannot be negative".into()));
		}
		if self.state == ReservationState::Completed {
			return Ok(false);
		}
		// A receipt outranks an earlier belief that nothing was sent.
		self.state = ReservationState::Completed;
		self.actual_nanocredits = actual_nanocredits;
		self.settled_at = Some(now);
		Ok(true)
	}

	/// Say that it cost nothing. Only for a call that is known not to have left: a timeout, a lost
	/// Run or an expired claim is no such knowledge. The proof can come after the attempt was
	/// [given up](Self::mark_unknown).
	pub fn release_unsent(&mut self, now: DateTime<Utc>) -> bool {
		if !matches!(
			self.state,
			ReservationState::Dispatched | ReservationState::Unknown
		) {
			return false;
		}
		self.state = ReservationState::Rejected;
		self.actual_nanocredits = Some(0);
		self.settled_at = Some(now);
		true
	}

	pub fn charge(&self) -> Charge {
		match (self.state, self.actual_nanocredits) {
			(ReservationState::Rejected, _) => Charge::Known { nanocredits: 0 },
			(ReservationState::Completed, Some(nanocredits)) => Charge::Known { nanocredits },
			(ReservationState::Dispatched, _) => Charge::Pending,
			_ => match self.payment {
				Payment::Metered => Charge::Unknown,
				Payment::Included => Charge::Included,
				Payment::PerRequest => Charge::Known { nanocredits: 0 },
			},
		}
	}
}
