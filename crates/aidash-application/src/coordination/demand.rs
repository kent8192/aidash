//! The always-on server can count these rows without a Worker or a broker.
use super::{billing::still_calls, *};
use crate::memory::Dreaming;
use aidash_domain::{
	budgets::ReservationState,
	memory::dreaming::Learning,
	scaling::{ActionableUnits, RunDemand, SlotFacts, WorkerDemand},
	task::help::{self, Admission, HelpStatus, Next},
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
	/// Learn from a Task that has ended.
	Dreaming,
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
				let Admission::Joined(run) = self.admit_help(task, index, 1, now)? else {
					return Ok(None);
				};
				run.id
			}
			Ready::Dreaming => match self.start_dreaming(task, now)? {
				Dreaming::Started(run) | Dreaming::AlreadyScheduled(run) => run,
				Dreaming::WaitsForModel | Dreaming::DisabledOrOpen => return Ok(None),
			},
			Ready::Deferred => {
				self.advance(task, now)?;
				let state = self.task(task)?;
				let Some(run) = state
					.runs
					.values()
					.find(|r| r.phase == aidash_domain::RunPhase::Ready)
				else {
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
		let mut earliest = None;
		let mut units = ActionableUnits::NONE;
		units.due_duties = self.duties.due(&self.tasks, now);
		let mut counted = BTreeSet::new();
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
			let mut queue = Vec::new();
			let mut free = usize::from(task.max_concurrency);
			for run in state.runs.values() {
				let eligible = match run.role_kind {
					RunKind::Dreaming => !task.status.is_open() && self.workspace.dreaming_enabled,
					RunKind::Participant | RunKind::GoalJudge => task.status == TaskStatus::Active,
				};
				let over = self.wait_is_over(state, run, now);
				let resolved = over.is_some() || state.released_waits.contains(&run.id);
				match RunDemand::of(run, resolved, now) {
					Some(RunDemand::Active) => {
						units.add(RunDemand::Active);
						counted.insert(run.id);
						free = free.saturating_sub(1);
					}
					Some(kind) if eligible => {
						let kind = if resolved {
							RunDemand::ReleasedWait
						} else {
							kind
						};
						queue.push((
							over.unwrap_or(run.last_progress_at),
							kind,
							Ready::Run(run.id),
						));
					}
					_ => {}
				}
			}
			if state.dreaming_pending
				&& state.dreaming_run().is_none()
				&& self.learning(state) == Learning::Start
			{
				queue.push((task.updated_at, RunDemand::Ready, Ready::Dreaming));
			}
			if task.status == TaskStatus::Active {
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
			// A Requester whose access came back can have a Task without a live
			// judge or participant to wake. Materialize one on admission.
			if task.status == TaskStatus::Active
				&& !state.judgments.iter().any(JudgmentAttempt::is_open)
			{
				if aidash_domain::candidate::active(task, &state.candidates).is_some() {
					queue.push((task.updated_at, RunDemand::ReleasedWait, Ready::Deferred));
				} else if !state
					.runs
					.values()
					.any(|r| r.role_kind == RunKind::Participant && !r.phase.has_ended())
					&& let Next::Review { runs } =
						help::next_after_leaving(task, &[], &state.candidates, false)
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
				if let Ready::Run(run) = ready {
					counted.insert(run);
				}
				units.add(kind);
				units.oldest_wait = units.oldest_wait.max(now - since);
			}
		}
		self.count_leftovers(&mut units, counted, now)?;
		Ok((units, earliest.map(|(_, entry)| entry)))
	}

	/// What a Worker's maintenance clears, whoever left it behind: the pieces of finished uploads,
	/// abandoned ones, and model calls that nobody waits for any more. `counted` are the Runs that
	/// bring a Worker here already.
	fn count_leftovers(
		&self,
		units: &mut ActionableUnits,
		mut counted: BTreeSet<RunId>,
		now: DateTime<Utc>,
	) -> Result<()> {
		for upload in self.files.uploads.values().filter(|u| u.cleanup_due(now)) {
			units.add(RunDemand::ExpiredLease);
			if upload.completed.is_none() {
				units.oldest_wait = units.oldest_wait.max(now - upload.expires_at);
			}
		}
		for row in self.reservations.values() {
			if row.state == ReservationState::Dispatched
				&& !still_calls(self.task(row.task_id)?.run(row.run_id)?, row, now)
				&& counted.insert(row.run_id)
			{
				units.add(RunDemand::ExpiredLease);
			}
		}
		Ok(())
	}
}

impl TaskState {
	/// The server can index the returned timestamp independently of a live Worker lease.
	pub fn earliest_deadline(&self) -> Option<DateTime<Utc>> {
		self.deadlines().min()
	}

	/// Once overdue demand has been counted, arm the next timer independently.
	pub fn earliest_deadline_after(&self, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
		self.deadlines().filter(|due| *due > now).min()
	}

	fn deadlines(&self) -> impl Iterator<Item = DateTime<Utc>> + '_ {
		self.runs
			.values()
			.filter_map(|r| r.lease_expires_at)
			.chain(self.retry_waits.values().copied())
			.chain(
				self.runs
					.values()
					.filter_map(|run| run.peer_wait.as_ref())
					.map(|wait| self.peer_wait_deadline(wait)),
			)
			.chain(
				self.claims
					.iter()
					.filter(|c| !c.waiting_run_ids.is_empty() && c.released_at.is_none())
					.map(|c| c.expires_at),
			)
	}
}

impl WorkspaceState {
	pub fn earliest_deadline(&self) -> Option<DateTime<Utc>> {
		self.deadlines().min()
	}

	/// Once overdue demand has been counted, arm the next timer independently.
	pub fn earliest_deadline_after(&self, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
		self.deadlines().filter(|due| *due > now).min()
	}

	fn deadlines(&self) -> impl Iterator<Item = DateTime<Utc>> + '_ {
		self.tasks
			.values()
			.flat_map(TaskState::deadlines)
			.chain(self.duties.deadlines(&self.tasks))
			.chain(
				self.files
					.uploads
					.values()
					.filter(|u| u.completed.is_none())
					.map(|u| u.expires_at),
			)
	}
}
