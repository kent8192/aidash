//! The adapter serializes reservations on the Workspace, not just on a Run.
use super::*;
use aidash_domain::budgets::{Allowance, BudgetMonth, NewReservation, Purpose, Reserved, Room};

use aidash_domain::{ids::ConnectionId, provider::usage::ReportedUsage};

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

fn account<'a>(mut allowance: Allowance, rows: impl Iterator<Item = &'a Reservation>) -> Allowance {
	for row in rows {
		let (spent, reserved) = row.counts();
		allowance.spent_nanocredits = allowance.spent_nanocredits.saturating_add(spent);
		allowance.reserved_nanocredits = allowance.reserved_nanocredits.saturating_add(reserved);
	}
	allowance
}
impl WorkspaceState {
	pub fn allowance(&self, now: DateTime<Utc>) -> Allowance {
		let month = BudgetMonth::of(now);
		let headroom = self
			.tasks
			.values()
			.filter(|s| s.task.status.is_open())
			.map(|s| s.task.judge_headroom_nanocredits)
			.fold(0i64, i64::saturating_add);
		account(
			Allowance {
				limit_nanocredits: self.workspace.monthly_budget_nanocredits,
				judge_headroom_nanocredits: headroom,
				..Allowance::UNLIMITED
			},
			self.reservations.values().filter(|r| r.month == month),
		)
	}
	pub fn task_allowance(&self, task: &Task) -> Allowance {
		account(
			Allowance {
				limit_nanocredits: task.budget_limit_nanocredits,
				judge_headroom_nanocredits: task.judge_headroom_nanocredits,
				..Allowance::UNLIMITED
			},
			self.reservations
				.values()
				.filter(|r| r.task_id == task.id && r.purpose != Purpose::Dreaming),
		)
	}
	pub(super) fn room(&self, id: TaskId, now: DateTime<Utc>) -> Result<Room> {
		Ok(Room::left(
			&self.allowance(now),
			&self.task_allowance(&self.task(id)?.task),
		))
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
		if let Some(saved) = self.inference_usage.get(&id) {
			if saved.route != route {
				return Err(Error::Conflict("Inference route changed".into()));
			}
		} else if let Some(id) = route.connection_id {
			self.require_connection(id)?;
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
		use aidash_domain::budgets::ReservationState;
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
		if new.purpose != Purpose::from(run.role_kind) {
			return Err(denied());
		}
		let existing = self.reservations.get(&new.attempt_id);
		let workspace = self.allowance(now);
		let task = (new.purpose != Purpose::Dreaming)
			.then(|| self.task_allowance(&self.tasks[&auth.task_id].task));
		let cost = new.estimate_nanocredits;
		if existing.is_none()
			&& (!workspace.has_room(new.purpose, cost)
				|| task.is_some_and(|t| !t.has_room(new.purpose, cost)))
		{
			return Err(Error::BudgetExhausted {
				stop: false,
				message: "Insufficient allowance for this dispatch".into(),
			});
		}
		let reserved = Reservation::take(existing, new, &workspace, task.as_ref(), now)?;
		if let Reserved::Fresh(row) = &reserved {
			if row.purpose == Purpose::Judgment {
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
		use aidash_domain::budgets::ReservationState;
		let mut outstanding = Vec::new();
		for row in self.reservations.values() {
			if row.workspace_id != self.workspace.id {
				return Err(denied());
			}
			if row.state != ReservationState::Dispatched {
				continue;
			}
			let run = self.task(row.task_id)?.run(row.run_id)?;
			if run.phase != aidash_domain::RunPhase::Running
				|| run.lease_has_expired(now)
				|| run.execution_generation != row.execution_generation
			{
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
