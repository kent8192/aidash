//! The always-on server can count these rows without a Worker or a broker.
use super::*;
use aidash_domain::{
	budgets::Purpose,
	scaling::{ActionableUnits, RunDemand, SlotFacts, WorkerDemand},
	task::help::HelpStatus,
};

/// Apply physical capacity once, after combining the disjoint Workspace counts.
/// A missing measurement must propagate as an error from the scan.
pub fn worker_demand(
	rows: impl IntoIterator<Item = ActionableUnits>,
	slots: SlotFacts,
) -> WorkerDemand {
	let mut all = ActionableUnits::NONE;
	for row in rows {
		all.ready_runs = all.ready_runs.saturating_add(row.ready_runs);
		all.active_runs = all.active_runs.saturating_add(row.active_runs);
		all.released_waits = all.released_waits.saturating_add(row.released_waits);
		all.due_duties = all.due_duties.saturating_add(row.due_duties);
		all.expired_leases = all.expired_leases.saturating_add(row.expired_leases);
		all.undelivered_outcomes = all
			.undelivered_outcomes
			.saturating_add(row.undelivered_outcomes);
		all.oldest_wait = all.oldest_wait.max(row.oldest_wait);
	}
	WorkerDemand::calculate(all, slots)
}

#[derive(Clone, Copy)]
enum Ready {
	Run(RunId),
	Help(usize),
	Deferred,
}

impl WorkspaceState {
	/// Called with a free Slot under the Workspace lock. The same selection
	/// rules produce the scale metric even when no Worker exists.
	pub fn acquire_next(
		&mut self,
		worker: &str,
		lease: chrono::Duration,
		now: DateTime<Utc>,
	) -> Result<Option<RunAuthority>> {
		let (_, Some((task, ready))) = self.scan(now)? else {
			return Ok(None);
		};
		let run = match ready {
			Ready::Run(id) => id,
			Ready::Help(index) => {
				let aidash_domain::task::help::Admission::Joined(run) =
					self.admit_help(task, index, 1, now)?
				else {
					return Ok(None);
				};
				run.id
			}
			Ready::Deferred => {
				self.advance(task, now)?;
				let state = self.task(task)?;
				let Some(run) = state.runs.values().find(|r| {
					r.phase == aidash_domain::RunPhase::Ready && self.check_budget(r, now).is_ok()
				}) else {
					return Ok(None);
				};
				run.id
			}
		};
		self.acquire(task, run, worker, lease, now).map(Some)
	}

	pub fn actionable_units(&self, now: DateTime<Utc>) -> Result<ActionableUnits> {
		Ok(self.scan(now)?.0)
	}

	fn scan(&self, now: DateTime<Utc>) -> Result<(ActionableUnits, Option<(TaskId, Ready)>)> {
		use aidash_domain::task::help::{self, Next};
		let mut earliest = None;
		let mut units = ActionableUnits::NONE;
		units.due_duties = self.duties.due(&self.tasks, now);
		let workspace = self.allowance(now);
		for state in self.tasks.values() {
			let task = &state.task;
			if task.workspace_id != self.workspace.id {
				return Err(denied());
			}
			if state.outcome().is_some() {
				units.undelivered_outcomes += 1;
				units.oldest_wait = units.oldest_wait.max(now - task.updated_at);
			}
			if self.access(task.requester_identity_id).is_err() {
				continue;
			}
			let remaining = self.task_allowance(task);
			let room = aidash_domain::budgets::Room::left(&workspace, &remaining);
			let mut queue = Vec::new();
			let mut free = usize::from(task.max_concurrency);
			for run in state.runs.values() {
				let eligible = match run.role_kind {
					RunKind::Dreaming => {
						!task.status.is_open()
							&& self.workspace.dreaming_enabled
							&& workspace.has_room(Purpose::Dreaming, 1)
					}
					RunKind::Participant => {
						task.status == TaskStatus::Active && room.for_participants
					}
					RunKind::GoalJudge => task.status == TaskStatus::Active && room.for_judge,
				};
				let resolved = state.released_waits.contains(&run.id)
					|| state.budget_waits.get(&run.id).is_some_and(|&amount| {
						let purpose = Purpose::from(run.role_kind);
						workspace.has_room(purpose, amount)
							&& (purpose == Purpose::Dreaming || remaining.has_room(purpose, amount))
					});
				match RunDemand::of(run, resolved, now) {
					Some(RunDemand::Active) => {
						units.add(RunDemand::Active);
						free = free.saturating_sub(1);
					}
					Some(kind) if eligible => {
						let kind = if resolved {
							RunDemand::ReleasedWait
						} else {
							kind
						};
						queue.push((run.last_progress_at, kind, Ready::Run(run.id)));
					}
					_ => {}
				}
			}
			if task.status == TaskStatus::Active && room.for_participants {
				queue.extend(
					state
						.help
						.iter()
						.enumerate()
						.filter(|(_, h)| {
							h.status == HelpStatus::Waiting
								&& h.goal_revision == task.current_goal_revision
						})
						.take(
							usize::from(task.max_concurrency).saturating_sub(
								state
									.runs
									.values()
									.filter(|r| r.phase.is_executing())
									.count(),
							),
						)
						.map(|(index, h)| (h.created_at, RunDemand::Ready, Ready::Help(index))),
				);
			}
			// A month change or a late receipt can release a Task that has
			// no live judge or participant to wake. Materialize it on admission.
			if task.status == TaskStatus::Active
				&& !state.judgments.iter().any(JudgmentAttempt::is_open)
			{
				if room.for_judge
					&& aidash_domain::candidate::active(task, &state.candidates).is_some()
				{
					queue.push((task.updated_at, RunDemand::ReleasedWait, Ready::Deferred));
				} else if room.for_participants
					&& !state
						.runs
						.values()
						.any(|r| r.role_kind == RunKind::Participant && !r.phase.has_ended())
					&& let Next::Review { runs } =
						help::next_after_leaving(task, &[], &state.candidates, false, room)
				{
					queue.extend(std::iter::repeat_n(
						(task.updated_at, RunDemand::ReleasedWait, Ready::Deferred),
						usize::from(runs),
					));
				}
			}
			queue.sort_by_key(|row| row.0);
			for (since, kind, ready) in queue.into_iter().take(free) {
				if earliest.is_none_or(|(time, _)| since < time) {
					earliest = Some((since, (task.id, ready)))
				}
				units.add(kind);
				units.oldest_wait = units.oldest_wait.max(now - since);
			}
		}
		Ok((units, earliest.map(|(_, entry)| entry)))
	}
}
