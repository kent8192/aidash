//! Every model call of a Workspace, and what they cost together. No amount stops one (ADR 0285).
use super::*;
use crate::registry::Payer;
use aidash_domain::{
	budgets::{BudgetMonth, Charge, NewReservation, Payment, Purpose, ReservationState, Reserved},
	provider::usage::{ReportedUsage, UsageOutcome},
	run_activity::{ActivityUsage, NewActivity, RunActivityKind},
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InferenceRoute {
	pub model: String,
	pub connection_id: Option<ConnectionId>,
}

impl InferenceRoute {
	/// How a single call by this route is paid for.
	pub fn payment(&self) -> Payment {
		if self.connection_id.is_some() {
			Payment::Metered
		} else {
			Payment::Included
		}
	}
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

/// What calls cost together: those of one month for a Workspace or a whole Tenant.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Spending {
	/// The sum of the costs that are known.
	pub spent_nanocredits: i64,
	/// Calls that are over without anybody knowing what they cost.
	pub unknown_cost_calls: i64,
	/// Calls that nobody pays for by use.
	pub included_calls: i64,
	pub input_tokens: i64,
	pub output_tokens: i64,
}

impl Spending {
	pub fn of_call(charge: Charge, input_tokens: Option<u64>, output_tokens: Option<u64>) -> Self {
		// Token counts are stored as `bigint`.
		let tokens =
			|count: Option<u64>| i64::try_from(count.unwrap_or_default()).unwrap_or(i64::MAX);
		Self {
			spent_nanocredits: match charge {
				Charge::Known { nanocredits } => nanocredits,
				_ => 0,
			},
			unknown_cost_calls: (charge == Charge::Unknown).into(),
			included_calls: (charge == Charge::Included).into(),
			input_tokens: tokens(input_tokens),
			output_tokens: tokens(output_tokens),
		}
	}

	pub fn and(self, other: Self) -> Self {
		self.with(other, i64::saturating_add)
	}

	/// Take back `part`, which was added before.
	pub(crate) fn without(self, part: Self) -> Self {
		self.with(part, |all, part| all.saturating_sub(part).max(0))
	}

	fn with(self, other: Self, combine: fn(i64, i64) -> i64) -> Self {
		Self {
			spent_nanocredits: combine(self.spent_nanocredits, other.spent_nanocredits),
			unknown_cost_calls: combine(self.unknown_cost_calls, other.unknown_cost_calls),
			included_calls: combine(self.included_calls, other.included_calls),
			input_tokens: combine(self.input_tokens, other.input_tokens),
			output_tokens: combine(self.output_tokens, other.output_tokens),
		}
	}
}

impl WorkspaceState {
	/// What the calls that began this month cost.
	pub fn spending(&self, now: DateTime<Utc>) -> Spending {
		let month = BudgetMonth::of(now);
		self.sum(|row| row.month == month)
	}
	/// What the Task has cost so far. Learning from it afterwards counts for the Workspace alone.
	pub fn task_spending(&self, task: TaskId) -> Spending {
		self.sum(|row| row.task_id == task && row.purpose != Purpose::Dreaming)
	}
	fn sum(&self, counts: impl Fn(&Reservation) -> bool) -> Spending {
		self.reservations
			.values()
			.filter(|row| counts(row))
			.map(|row| {
				let usage = self.inference_usage.get(&row.attempt_id);
				Spending::of_call(
					row.charge(),
					usage.and_then(|usage| usage.input_tokens),
					usage.and_then(|usage| usage.output_tokens),
				)
			})
			.fold(Spending::default(), Spending::and)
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
				if payer != route.connection_id
					|| (new.payment != Payment::PerRequest && new.payment != route.payment())
				{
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
		if !self.inference_usage.contains_key(&id) {
			return Err(missing("Inference route"));
		}
		let cost = report.cost.map(|cost| cost.nanocredits);
		let changed = self.settle(id, cost, now)?;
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
		let reserved = Reservation::take(existing, new, now)?;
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
	/// Keep it open until the provider reports the actual charge.
	pub fn reconcile_stale_dispatches(&mut self, now: DateTime<Utc>) -> Result<Vec<AttemptId>> {
		let outstanding = self.stale_dispatches(now)?;
		for id in &outstanding {
			self.mark_unknown(*id, now)?;
		}
		Ok(outstanding)
	}
	pub(super) fn stale_dispatches(&self, now: DateTime<Utc>) -> Result<Vec<AttemptId>> {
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
		Ok(outstanding)
	}
	/// Give up waiting for the answer of a call, which ends it for whoever watches the Run. Only the
	/// first time changes anything.
	pub fn mark_unknown(&mut self, id: AttemptId, now: DateTime<Utc>) -> Result<()> {
		let row = self.attempt_mut(id)?;
		if row.state != ReservationState::Dispatched {
			return Ok(());
		}
		row.mark_unknown();
		let (task, run, started_at) = (row.task_id, row.run_id, row.created_at);
		// This one stands for a whole turn of an External Agent, which ends with its own step.
		if self.task(task)?.alert_tracker(run)?.open_turn() == Some(id.get()) {
			return Ok(());
		}
		let label = self
			.inference_usage
			.get(&id)
			.map(|usage| usage.route.model.clone())
			.unwrap_or_default();
		self.record_activity(
			task,
			run,
			NewActivity {
				kind: RunActivityKind::DispatchFinished,
				label,
				status: Some(UsageOutcome::Unknown.as_str().into()),
				started_at,
				finished_at: Some(now),
				usage: ActivityUsage::default(),
				payload: serde_json::Map::from_iter([(
					"attempt_id".to_owned(),
					serde_json::json!(id),
				)]),
			},
		)
	}
	pub fn release_unsent(&mut self, id: AttemptId, now: DateTime<Utc>) -> Result<bool> {
		let changed = self.attempt_mut(id)?.release_unsent(now);
		if changed {
			self.resume_inference(id, now)?
		}
		Ok(changed)
	}
	/// `None` says that nobody knows the price.
	pub fn settle(
		&mut self,
		id: AttemptId,
		actual: Option<i64>,
		now: DateTime<Utc>,
	) -> Result<bool> {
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
