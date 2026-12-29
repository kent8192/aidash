use super::*;
use aidash_domain::{
	Notice, RunPhase,
	budgets::Purpose,
	notice::{Interrupt, NoticeKind},
	task::{
		Leave, MoreRoom, Stall,
		help::{self, Admission, Coalesced, HelpStatus, Next},
		run::RECLAIM_AFTER_WARNING,
		specialist::NewSpecialist,
	},
};
use chrono::Duration;

impl WorkspaceState {
	fn check_access(&self, task: TaskId, run: RunId) -> Result<&TaskRun> {
		let state = self.task(task)?;
		self.access(state.task.requester_identity_id)?;
		let run = state.run(run)?;
		if run.role_kind == RunKind::Dreaming {
			if !self.workspace.dreaming_enabled || state.task.status.is_open() {
				return Err(denied());
			}
		} else {
			state
				.task
				.require_active()
				.map_err(aidash_domain::Error::from)?;
		}
		Ok(run)
	}
	pub fn admit(&self, auth: RunAuthority, now: DateTime<Utc>) -> Result<&TaskRun> {
		let run = self.check_access(auth.task_id, auth.run_id)?;
		run.admits(&auth, now).map_err(aidash_domain::Error::from)?;
		Ok(run)
	}
	pub fn participant(&self, auth: RunAuthority, now: DateTime<Utc>) -> Result<&TaskRun> {
		let run = self.admit(auth, now)?;
		run.admits_work_on(self.workspace.id, auth.task_id, &auth, now)
			.map_err(aidash_domain::Error::from)?;
		self.check_budget(run, now)?;
		Ok(run)
	}
	pub(super) fn check_budget(&self, run: &TaskRun, now: DateTime<Utc>) -> Result<()> {
		let state = self.task(run.task_id)?;
		let amount = state.budget_waits.get(&run.id).copied().unwrap_or(1);
		let purpose = Purpose::from(run.role_kind);
		let allowed = self.allowance(now).has_room(purpose, amount)
			&& (purpose == Purpose::Dreaming
				|| self.task_allowance(&state.task).has_room(purpose, amount));
		if allowed {
			Ok(())
		} else {
			Err(Error::BudgetExhausted {
				stop: false,
				message: "No allowance remains for this Run".into(),
			})
		}
	}
	pub fn acquire(
		&mut self,
		task: TaskId,
		id: RunId,
		worker: &str,
		lease: Duration,
		now: DateTime<Utc>,
	) -> Result<RunAuthority> {
		let run = self.check_access(task, id)?;
		self.check_budget(run, now)?;
		let state = self.task_mut(task)?;
		let busy = state
			.runs
			.values()
			.filter(|r| r.id != id && r.phase == RunPhase::Running && !r.lease_has_expired(now))
			.count();
		if busy >= usize::from(state.task.max_concurrency) {
			return Err(Error::Conflict("No free Task Slot".into()));
		}
		if state.budget_waits.contains_key(&id) {
			state.resolve_wait(id, serde_json::json!({"budget_available":true}), now)?;
		}
		let run = state.runs.get_mut(&id).ok_or_else(|| missing("Run"))?;
		let auth = run.acquire(worker, lease, now)?;
		crate::egress::revoke_stale(&mut state.grants, run, now);
		state.grants.push(EgressGrant::issue(run, &auth, now)?);
		state.released_waits.remove(&id);
		Ok(auth)
	}
	pub fn heartbeat(
		&mut self,
		auth: RunAuthority,
		lease: Duration,
		now: DateTime<Utc>,
	) -> Result<Stall> {
		self.admit(auth, now)?;
		if lease <= Duration::zero() {
			return Err(Error::Invalid("Lease must be positive".into()));
		}
		let state = self.task_mut(auth.task_id)?;
		let run = state
			.runs
			.get_mut(&auth.run_id)
			.ok_or_else(|| missing("Run"))?;
		run.renew_lease(&auth, lease, now)
			.map_err(aidash_domain::Error::from)?;
		self.detect_stall(auth.task_id, auth.run_id, now)
	}

	/// The scheduler also runs this independently of Worker heartbeats.
	pub fn detect_stall(&mut self, task: TaskId, id: RunId, now: DateTime<Utc>) -> Result<Stall> {
		let state = self.task_mut(task)?;
		let run = state.runs.get_mut(&id).ok_or_else(|| missing("Run"))?;
		if run.lease_has_expired(now) {
			return Ok(Stall::None);
		}
		let stall = run.act_on_stall(now);
		match stall {
			Stall::Warn => state.notify(
				id,
				NoticeKind::StallWarning {
					reclaimed_at: now + RECLAIM_AFTER_WARNING,
				},
				now,
			)?,
			Stall::Reclaim => {
				state.cleanup(id, now);
				self.advance(task, now)?;
			}
			Stall::None => {}
		}
		Ok(stall)
	}
	pub fn leave(&mut self, auth: RunAuthority, next: Leave, now: DateTime<Utc>) -> Result<()> {
		self.admit(auth, now)?;
		let state = self.task_mut(auth.task_id)?;
		let run = state
			.runs
			.get_mut(&auth.run_id)
			.ok_or_else(|| missing("Run"))?;
		run.leave(&auth, next, now)
			.map_err(aidash_domain::Error::from)?;
		let ended = run.phase.has_ended();
		state.cleanup(auth.run_id, now);
		if ended {
			self.advance(auth.task_id, now)?
		}
		Ok(())
	}
	pub fn wait_operation(
		&mut self,
		auth: RunAuthority,
		key: String,
		now: DateTime<Utc>,
	) -> Result<()> {
		if key.trim().is_empty() {
			return Err(Error::Invalid("Missing wait key".into()));
		}
		self.leave(auth, Leave::ForOperation, now)?;
		self.task_mut(auth.task_id)?
			.wait_keys
			.insert(auth.run_id, key);
		Ok(())
	}
	pub fn answer_run(
		&mut self,
		task: TaskId,
		run: RunId,
		person: IdentityId,
		input: Value,
		now: DateTime<Utc>,
	) -> Result<()> {
		let by = self.access(person)?;
		let state = self.task_mut(task)?;
		by.require_requester_or_owner(state.task.requester_identity_id)?;
		if state.run(run)?.phase != RunPhase::WaitingForHuman {
			return Err(Error::Conflict("No human wait".into()));
		}
		state.resolve_wait(run, input, now)
	}
	pub fn stop_task(
		&mut self,
		task: TaskId,
		person: IdentityId,
		now: DateTime<Utc>,
	) -> Result<()> {
		let by = self.access(person)?;
		let state = self.task_mut(task)?;
		state.task.stop(by, now)?;
		state.end_all(now);
		Ok(())
	}
	/// Persist the refused estimate so a small balance cannot spin up Workers.
	pub fn wait_budget(
		&mut self,
		auth: RunAuthority,
		amount: i64,
		now: DateTime<Utc>,
	) -> Result<()> {
		self.interrupt(auth, Interrupt::BudgetExhausted, now)?;
		self.task_mut(auth.task_id)?
			.budget_waits
			.insert(auth.run_id, amount.max(1));
		Ok(())
	}
	pub fn interrupt(
		&mut self,
		auth: RunAuthority,
		cause: Interrupt,
		now: DateTime<Utc>,
	) -> Result<()> {
		let state = self.task_mut(auth.task_id)?;
		state
			.run(auth.run_id)?
			.admits(&auth, now)
			.map_err(aidash_domain::Error::from)?;
		state.notify(auth.run_id, NoticeKind::Interrupt { cause }, now)?;
		let run = state
			.runs
			.get_mut(&auth.run_id)
			.ok_or_else(|| missing("Run"))?;
		if cause == Interrupt::BudgetExhausted {
			run.leave(&auth, Leave::ForOperation, now)
				.map_err(aidash_domain::Error::from)?;
			state.budget_waits.insert(auth.run_id, 1);
		} else {
			run.stop();
		}
		state.cleanup(auth.run_id, now);
		Ok(())
	}
	pub fn create_specialist(
		&mut self,
		auth: RunAuthority,
		new: NewSpecialist,
		now: DateTime<Utc>,
	) -> Result<AgentRef> {
		let run = self.participant(auth, now)?;
		let state = self.task(auth.task_id)?;
		if state.agents.contains(&new.agent)
			|| self.agents.contains_key(&new.agent)
			|| new.agent.agent_id == "goal-judge"
			|| self
				.tasks
				.values()
				.any(|s| s.specialists.contains_key(&new.agent))
		{
			return Err(Error::Conflict("Agent version already exists".into()));
		}
		let specialist = Specialist::create(&state.task, run, &auth, &state.available, new, now)?;
		let agent = specialist.agent.clone();
		self.task_mut(auth.task_id)?
			.specialists
			.insert(agent.clone(), specialist);
		Ok(agent)
	}
	pub fn save_specialist(
		&mut self,
		task: TaskId,
		agent: &AgentRef,
		person: IdentityId,
	) -> Result<Specialist> {
		let by = self.access(person)?;
		let specialist = self
			.task_mut(task)?
			.specialists
			.get_mut(agent)
			.ok_or_else(|| missing("Specialist"))?;
		specialist.save(by)?;
		let saved = specialist.clone();
		self.agents
			.entry(agent.clone())
			.or_insert_with(|| crate::definitions::SavedAgent {
				id: Uuid::new_v4(),
				workspace_id: saved.workspace_id,
				created_by_run_id: Some(saved.created_by_run_id),
				saved_by: saved.saved_by.unwrap_or(person),
				created_at: saved.created_at,
				definition: NewSpecialist {
					agent: saved.agent.clone(),
					name: saved.name.clone(),
					instructions: saved.instructions.clone(),
					uses: saved.uses.clone(),
				},
			});
		Ok(saved)
	}
	pub fn request_help(
		&mut self,
		auth: RunAuthority,
		agent: AgentRef,
		need: &str,
		free_slots: u64,
		now: DateTime<Utc>,
	) -> Result<Admission> {
		let asking = self.participant(auth, now)?;
		let state = self.task(auth.task_id)?;
		if !state.agents.contains(&agent) && !state.specialists.contains_key(&agent) {
			return Err(denied());
		}
		let request = HelpRequest::new(&state.task, asking, &auth, agent, need, now)?;
		let state = self.task_mut(auth.task_id)?;
		let index = match HelpRequest::coalesce(request, &mut state.help) {
			Coalesced::Existing(index) => index,
			Coalesced::New(request) => {
				state.help.push(request);
				state.help.len() - 1
			}
		};
		self.admit_help(auth.task_id, index, free_slots, now)
	}
	pub fn admit_help(
		&mut self,
		task: TaskId,
		index: usize,
		free_slots: u64,
		now: DateTime<Utc>,
	) -> Result<Admission> {
		self.access(self.task(task)?.task.requester_identity_id)?;
		let room = self.room(task, now)?;
		let state = self.task_mut(task)?;
		let at_work = state
			.runs
			.values()
			.filter(|r| r.phase.is_executing())
			.count();
		let request = state
			.help
			.get_mut(index)
			.ok_or_else(|| missing("Help request"))?;
		let admission = request.admit(
			&state.task,
			u16::try_from(at_work).unwrap_or(u16::MAX),
			room,
			free_slots,
			Uuid::new_v4().into(),
			now,
		)?;
		if let Admission::Joined(run) = admission {
			let id = run.id;
			state.insert_run(*run);
			return Ok(Admission::Joined(Box::new(state.run(id)?.clone())));
		}
		Ok(admission)
	}
	pub fn continue_task(
		&mut self,
		task: TaskId,
		person: IdentityId,
		allow: MoreRoom,
		now: DateTime<Utc>,
	) -> Result<()> {
		let by = self.access(person)?;
		self.task_mut(task)?.task.go_on(by, allow, now)?;
		self.advance(task, now)
	}

	/// Re-evaluate pending submissions and finite reviews after a departure,
	/// verdict, approved Goal change or spending limit increase.
	pub fn advance(&mut self, task: TaskId, now: DateTime<Utc>) -> Result<()> {
		let room = self.room(task, now)?;
		let state = self.task_mut(task)?;
		if state.task.status != TaskStatus::Active {
			return Ok(());
		}
		state.schedule_judge(room, now)?;
		let runs = state.runs.values().cloned().collect::<Vec<_>>();
		match help::next_after_leaving(
			&state.task,
			&runs,
			&state.candidates,
			state.judgments.iter().any(JudgmentAttempt::is_open),
			room,
		) {
			Next::Review { runs } => {
				let agents = state.task.first_participants(&state.agents)?;
				state
					.task
					.begin_review(now)
					.map_err(aidash_domain::Error::from)?;
				for agent in agents.into_iter().take(runs.into()) {
					state.add_run(RunKind::Participant, agent, now);
				}
			}
			Next::AskRequester => {
				state.pause("All participants have left. How should work continue?", now)?
			}
			Next::Nothing | Next::AwaitJudgment | Next::AwaitBudget => {}
		}
		Ok(())
	}
}
impl TaskState {
	pub fn resolve_wait(&mut self, id: RunId, input: Value, now: DateTime<Utc>) -> Result<()> {
		let run = self.runs.get_mut(&id).ok_or_else(|| missing("Run"))?;
		run.resume(now).map_err(aidash_domain::Error::from)?;
		self.wait_inputs.insert(id, input);
		self.wait_keys.remove(&id);
		self.budget_waits.remove(&id);
		self.operation_waits.remove(&id);
		self.released_waits.insert(id);
		Ok(())
	}
	pub(super) fn notify(&mut self, id: RunId, kind: NoticeKind, now: DateTime<Utc>) -> Result<()> {
		self.inboxes
			.get_mut(&id)
			.ok_or_else(|| missing("Run inbox"))?
			.receive(Notice {
				id: Uuid::new_v4().into(),
				kind,
				created_at: now,
			});
		Ok(())
	}
	pub(super) fn cleanup(&mut self, id: RunId, now: DateTime<Utc>) {
		let run = &self.runs[&id];
		crate::egress::revoke_stale(&mut self.grants, run, now);
		if run.phase.has_ended() {
			for claim in &mut self.claims {
				claim.forget(id, now)
			}
			for request in &mut self.help {
				if request.admitted_run_id == Some(id) {
					request.status = HelpStatus::Dropped
				}
			}
			for attempt in &mut self.judgments {
				if attempt.judge_run_id == id {
					attempt.give_up(now)
				}
			}
			self.wait_keys.remove(&id);
			self.budget_waits.remove(&id);
			self.wait_inputs.remove(&id);
			self.operation_waits.remove(&id);
			self.released_waits.remove(&id);
		}
	}
	pub(crate) fn end_all(&mut self, now: DateTime<Utc>) {
		for id in self.runs.keys().copied().collect::<Vec<_>>() {
			let run = self.runs.get_mut(&id).expect("existing Run");
			if self.task.status == TaskStatus::Completed {
				run.wind_down()
			} else {
				run.stop()
			}
			self.cleanup(id, now);
		}
		for request in &mut self.help {
			request.status = HelpStatus::Dropped
		}
	}
}
