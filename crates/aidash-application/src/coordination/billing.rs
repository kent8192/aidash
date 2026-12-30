//! The adapter serializes reservations on the Tenant, not just on a Run.
use super::*;
use crate::registry::Payer;
use aidash_domain::{
	budgets::{
		Allowance, BudgetMonth, Budgets, NewReservation, Purpose, ReservationState, Reserved,
		TaskBudget, TenantBudget, WorkspaceBudget,
	},
	provider::usage::ReportedUsage,
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InferenceRoute {
	pub model: String,
	pub connection_id: Option<ConnectionId>,
}

/// The rest of the inference_attempts row. Reports belong to the original
/// route even if the Run has since moved to another account.
#[derive(Clone)]
pub struct InferenceUsage {
	pub route: InferenceRoute,
	pub input_tokens: Option<u64>,
	pub output_tokens: Option<u64>,
	pub cache_read_tokens: Option<u64>,
}

/// What counts against a Budget: of one month for a Workspace or a whole Tenant.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Spending {
	pub settled_nanocredits: i64,
	pub reserved_nanocredits: i64,
	/// What the open Tasks keep for their Goal judges.
	pub judge_headroom_nanocredits: i64,
}

impl Spending {
	fn of<'a>(
		rows: impl Iterator<Item = &'a Reservation>,
		judge_headroom_nanocredits: i64,
	) -> Self {
		rows.fold(
			Self {
				judge_headroom_nanocredits,
				..Self::default()
			},
			|sum, row| {
				let (settled_nanocredits, reserved_nanocredits) = row.counts();
				sum.and(Self {
					settled_nanocredits,
					reserved_nanocredits,
					judge_headroom_nanocredits: 0,
				})
			},
		)
	}

	pub fn and(self, other: Self) -> Self {
		self.with(other, i64::saturating_add)
	}

	fn without(self, part: Self) -> Self {
		self.with(part, |all, part| all.saturating_sub(part).max(0))
	}

	fn with(self, other: Self, combine: fn(i64, i64) -> i64) -> Self {
		Self {
			settled_nanocredits: combine(self.settled_nanocredits, other.settled_nanocredits),
			reserved_nanocredits: combine(self.reserved_nanocredits, other.reserved_nanocredits),
			judge_headroom_nanocredits: combine(
				self.judge_headroom_nanocredits,
				other.judge_headroom_nanocredits,
			),
		}
	}

	pub fn under(self, limit_nanocredits: Option<i64>) -> Allowance {
		Allowance {
			limit_nanocredits,
			spent_nanocredits: self.settled_nanocredits,
			reserved_nanocredits: self.reserved_nanocredits,
			judge_headroom_nanocredits: self.judge_headroom_nanocredits,
		}
	}
}

impl WorkspaceState {
	/// What this Workspace counts this month.
	pub fn spending(&self, now: DateTime<Utc>) -> Spending {
		let month = BudgetMonth::of(now);
		let headroom = self
			.tasks
			.values()
			.filter(|s| s.task.status.is_open())
			.map(|s| s.task.judge_headroom_nanocredits)
			.fold(0i64, i64::saturating_add);
		Spending::of(
			self.reservations.values().filter(|r| r.month == month),
			headroom,
		)
	}
	/// What of this the Tenant counts. A Task may keep any amount for its judges, but they cannot
	/// spend more than is left of the Workspace's own Budget.
	pub fn tenant_share(&self, now: DateTime<Utc>) -> Spending {
		let own = self.spending(now);
		let left = self.workspace.monthly_budget_nanocredits.map(|limit| {
			limit
				.saturating_sub(own.settled_nanocredits)
				.saturating_sub(own.reserved_nanocredits)
				.max(0)
		});
		Spending {
			judge_headroom_nanocredits: left.map_or(own.judge_headroom_nanocredits, |left| {
				own.judge_headroom_nanocredits.min(left)
			}),
			..own
		}
	}
	/// Take in what the whole Tenant counts this month, with the part of this Workspace as it is
	/// stored. What changes here from now on is added to the rest.
	pub fn share_tenant_spending(&mut self, tenant: Spending, now: DateTime<Utc>) {
		self.elsewhere = tenant.without(self.tenant_share(now));
	}
	pub fn task_allowance(&self, task: &Task) -> Allowance {
		Spending::of(
			self.reservations
				.values()
				.filter(|r| r.task_id == task.id && r.purpose != Purpose::Dreaming),
			task.judge_headroom_nanocredits,
		)
		.under(task.budget_limit_nanocredits)
	}
	/// The Budgets around every call of this month, before that of a Task.
	pub fn month_budgets(&self, now: DateTime<Utc>) -> Budgets {
		Budgets {
			tenant: TenantBudget(
				self.tenant_share(now)
					.and(self.elsewhere)
					.under(self.tenant.monthly_budget_nanocredits),
			),
			workspace: Some(WorkspaceBudget(
				self.spending(now)
					.under(self.workspace.monthly_budget_nanocredits),
			)),
			task: None,
		}
	}
	pub fn budgets(&self, task: &Task, now: DateTime<Utc>) -> Budgets {
		Budgets {
			task: Some(TaskBudget(self.task_allowance(task))),
			..self.month_budgets(now)
		}
	}
	/// Only Fresh authorizes sending. The original Run and month retain the charge
	/// across lease changes, Task termination and transport recovery.
	pub fn reserve_inference(
		&mut self,
		new: NewReservation,
		route: InferenceRoute,
		now: DateTime<Utc>,
	) -> Result<Reserved> {
		if route.model.trim().is_empty() {
			return Err(Error::Invalid("Missing inference model".into()));
		}
		let id = new.attempt_id;
		match self.inference_usage.get(&id) {
			Some(saved) if saved.route != route => {
				return Err(Error::Conflict("Inference route changed".into()));
			}
			Some(_) => {}
			None => {
				let payer = match self.payer(self.admit(new.authority, now)?)? {
					Payer::Connection { connection, .. } => Some(connection.id()),
					Payer::Subscription(_) | Payer::Nobody => None,
				};
				if payer != route.connection_id {
					return Err(denied());
				}
			}
		}
		let result = self.reserve(new, now)?;
		if matches!(result, Reserved::Fresh(_)) {
			self.inference_usage.insert(
				id,
				InferenceUsage {
					route,
					input_tokens: None,
					output_tokens: None,
					cache_read_tokens: None,
				},
			);
		}
		Ok(result)
	}

	pub fn record_usage(
		&mut self,
		id: AttemptId,
		report: ReportedUsage,
		now: DateTime<Utc>,
	) -> Result<bool> {
		let attempt = self.attempt_mut(id)?;
		if attempt.state == ReservationState::Completed {
			return Ok(false);
		}
		let free = attempt.reserved_nanocredits == 0;
		if !self.inference_usage.contains_key(&id) {
			return Err(missing("Inference route"));
		}
		let changed = match report.cost {
			Some(cost) => self.settle(id, cost.nanocredits, now)?,
			None if free => self.settle(id, 0, now)?,
			None => {
				self.mark_unknown(id)?;
				false
			}
		};
		let usage = self
			.inference_usage
			.get_mut(&id)
			.expect("checked inference route");
		usage.input_tokens = report.input_tokens.or(usage.input_tokens);
		usage.output_tokens = report.output_tokens.or(usage.output_tokens);
		usage.cache_read_tokens = report.cache_read_tokens.or(usage.cache_read_tokens);
		Ok(changed)
	}
	pub(crate) fn reserve(&mut self, new: NewReservation, now: DateTime<Utc>) -> Result<Reserved> {
		let auth = new.authority;
		let run = self.admit(auth, now)?;
		if new.purpose != Purpose::from(run.role_kind) || new.tenant_id != self.tenant.id {
			return Err(denied());
		}
		let existing = self.reservations.get(&new.attempt_id);
		let budgets = self.budgets(&self.tasks[&auth.task_id].task, now);
		if existing.is_none()
			&& let Err(refusal) = budgets.admit(new.purpose, new.estimate_nanocredits)
		{
			return Err(Error::BudgetExhausted {
				stop: false,
				message: refusal.to_string(),
			});
		}
		let reserved = Reservation::take(existing, new, &budgets, now)?;
		if let Reserved::Fresh(row) = &reserved {
			if row.purpose == Purpose::GoalJudge {
				let s = self.task_mut(auth.task_id)?;
				let attempt = s
					.judgments
					.iter_mut()
					.find(|a| a.judge_run_id == auth.run_id && a.is_open())
					.ok_or_else(|| missing("Judgment"))?;
				attempt.begin_dispatch(&s.runs[&auth.run_id], &auth, now)?;
			}
			self.reservations.insert(row.attempt_id, row.clone());
		}
		Ok(reserved)
	}
	fn attempt_mut(&mut self, id: AttemptId) -> Result<&mut Reservation> {
		self.reservations
			.get_mut(&id)
			.filter(|r| r.workspace_id == self.workspace.id && r.attempt_id == id)
			.ok_or_else(|| missing("Inference attempt"))
	}
	/// A dispatch that outlived its execution may have reached the provider.
	/// Keep its reservation until the provider reports the actual charge.
	pub fn reconcile_stale_dispatches(&mut self, now: DateTime<Utc>) -> Result<Vec<AttemptId>> {
		let mut outstanding = Vec::new();
		for row in self.reservations.values() {
			if row.workspace_id != self.workspace.id {
				return Err(denied());
			}
			if row.state != ReservationState::Dispatched {
				continue;
			}
			if !still_calls(self.task(row.task_id)?.run(row.run_id)?, row, now) {
				outstanding.push(row.attempt_id);
			}
		}
		for id in &outstanding {
			self.mark_unknown(*id)?;
		}
		Ok(outstanding)
	}
	pub fn mark_unknown(&mut self, id: AttemptId) -> Result<()> {
		self.attempt_mut(id)?.mark_unknown();
		Ok(())
	}
	pub fn release_unsent(&mut self, id: AttemptId, now: DateTime<Utc>) -> Result<bool> {
		let changed = self.attempt_mut(id)?.release_unsent(now);
		if changed {
			self.resume_inference(id, now)?
		}
		Ok(changed)
	}
	pub fn settle(&mut self, id: AttemptId, actual: i64, now: DateTime<Utc>) -> Result<bool> {
		let changed = self.attempt_mut(id)?.settle(actual, now)?;
		if changed {
			self.resume_inference(id, now)?
		}
		Ok(changed)
	}
	fn resume_inference(&mut self, id: AttemptId, now: DateTime<Utc>) -> Result<()> {
		let row = &self.reservations[&id];
		let (run, task, state) = (row.run_id, row.task_id, row.state);
		if let Some(s) = self.tasks.get_mut(&task)
			&& s.wait_keys.get(&run) == Some(&format!("inference:{id}"))
			&& !s.run(run)?.phase.has_ended()
		{
			s.resolve_wait(run, serde_json::json!({"attempt_id":id,"state":state}), now)?;
		}
		Ok(())
	}
}

/// Whether the execution of `run` that made the call of `row` still holds its lease.
pub(super) fn still_calls(run: &TaskRun, row: &Reservation, now: DateTime<Utc>) -> bool {
	run.phase == aidash_domain::RunPhase::Running
		&& !run.lease_has_expired(now)
		&& run.execution_generation == row.execution_generation
}
