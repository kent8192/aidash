use super::*;
use crate::registry::is_host_agent;
use aidash_domain::{
	Notice,
	identity::Principal,
	notice::{Interrupt, NoticeKind},
	task::{
		Leave, MoreRoom, Stall,
		help::{self, Admission, Coalesced, HelpStatus, Next},
		run::{RECLAIM_AFTER_WARNING, RunRefusal},
		specialist::NewSpecialist,
	},
};
use chrono::Duration;

/// What is to be done about `run`. One whose lease ran out has nobody to warn, and whoever takes it
/// over goes on. One actively retrying a bounded release save is waiting on storage, not stalled.
fn stall(state: &TaskState, run: &TaskRun, now: DateTime<Utc>) -> Stall {
	if run.lease_has_expired(now) || state.is_retrying_release_save(run.id, now) {
		Stall::None
	} else {
		run.stall(now)
	}
}

impl WorkspaceState {
	pub(super) fn check_access(&self, task: TaskId, run: RunId) -> Result<&TaskRun> {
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
		Ok(run)
	}
	/// The Run, if it may read what the Workspace offers its Task: one that takes part in the work,
	/// or the Goal judge that examines it. A Dreaming Run calls nothing.
	pub fn reader(&self, auth: RunAuthority, now: DateTime<Utc>) -> Result<&TaskRun> {
		let run = self.admit(auth, now)?;
		match run.role_kind {
			RunKind::Participant => self.participant(auth, now),
			RunKind::GoalJudge => Ok(run),
			RunKind::Dreaming => {
				Err(aidash_domain::Error::from(RunRefusal::NotAParticipant).into())
			}
		}
	}
	/// One published version, if `by` may read it now. A Goal judge reads those alone that the
	/// candidate it is judging names.
	pub fn readable_artifact(
		&self,
		by: Principal,
		reference: ArtifactVersionRef,
		now: DateTime<Utc>,
	) -> Result<&Artifact> {
		let absent = || missing("Artifact version");
		match by {
			Principal::Person(person) => {
				self.access(person)?;
			}
			Principal::Run(auth) => {
				if self.reader(auth, now)?.role_kind == RunKind::GoalJudge {
					let task = self.task(auth.task_id)?;
					let attempt = task
						.judgments
						.iter()
						.find(|j| j.judge_run_id == auth.run_id && j.is_open())
						.ok_or_else(absent)?;
					if !task.candidates.iter().any(|c| {
						c.id == attempt.candidate_id
							&& c.goal_revision == attempt.goal_revision
							&& c.artifact_versions.contains(&reference)
					}) {
						return Err(absent());
					}
				}
			}
		}
		self.tasks
			.values()
			.filter(|t| !t.withdrawn.contains(&reference))
			.flat_map(|t| &t.artifacts)
			.find(|a| a.workspace_id == self.workspace.id && a.reference() == reference)
			.ok_or_else(absent)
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
		let peer = run.wait_reason == Some(aidash_domain::WaitReason::Peer);
		let is_over = self.wait_is_over(self.task(task)?, run, now).is_some();
		let state = self.task_mut(task)?;
		if state.busy(id, now) >= usize::from(state.task.max_concurrency) {
			return Err(Error::Conflict("No free Task Slot".into()));
		}
		if peer && is_over {
			state.resolve_peer_waits(now)?;
		} else if is_over {
			state.wake(id, now)?;
		}
		let run = state.runs.get_mut(&id).ok_or_else(|| missing("Run"))?;
		let auth = run.acquire(worker, lease, now)?;
		crate::egress::revoke_stale(&mut state.grants, run, now);
		state.grants.push(EgressGrant::issue(run, &auth, now)?);
		state.released_waits.remove(&id);
		state.pod_leaves.remove(&id);
		self.keep_engine(auth)?;
		Ok(auth)
	}
	pub fn heartbeat(
		&mut self,
		auth: RunAuthority,
		lease: Duration,
		now: DateTime<Utc>,
	) -> Result<Stall> {
		if lease <= Duration::zero() {
			return Err(Error::Invalid("Lease must be positive".into()));
		}
		if self.admit(auth, now).is_err() {
			self.admit_settling(auth, now)?;
			if self.task(auth.task_id)?.is_settling_for(
				auth,
				aidash_domain::SettlingReason::Stop,
				now,
			) {
				return Ok(Stall::Stop);
			}
			return Err(aidash_domain::Error::from(RunRefusal::Superseded).into());
		}
		let state = self.task_mut(auth.task_id)?;
		let run = state
			.runs
			.get_mut(&auth.run_id)
			.ok_or_else(|| missing("Run"))?;
		run.renew_lease(&auth, lease, now)
			.map_err(aidash_domain::Error::from)?;
		if run.paused_at.is_some() {
			return Ok(Stall::Pause);
		}
		self.detect_stall(auth.task_id, auth.run_id, now)
	}

	/// Whether [`keep_up`](Self::keep_up) would change anything now.
	pub fn upkeep_is_due(&self, now: DateTime<Utc>) -> Result<bool> {
		let mut runs = self
			.tasks
			.values()
			.flat_map(|task| task.runs.values().map(move |run| (task, run)));
		Ok(runs.any(|(task, run)| stall(task, run, now) != Stall::None)
			|| !self.stale_dispatches(now)?.is_empty())
	}

	/// What comes due by the clock alone, for all Runs of the Workspace.
	pub fn keep_up(&mut self, now: DateTime<Utc>) -> Result<()> {
		self.reconcile_stale_dispatches(now)?;
		let stalled: Vec<_> = self
			.tasks
			.values()
			.flat_map(|task| task.runs.values().map(move |run| (task, run)))
			.filter(|(task, run)| stall(task, run, now) != Stall::None)
			.map(|(_, run)| (run.task_id, run.id))
			.collect();
		for (task, run) in stalled {
			self.detect_stall(task, run, now)?;
		}
		Ok(())
	}

	/// The ended Tasks whose outcome nobody has been sent yet.
	pub fn undelivered(&self) -> Vec<TaskId> {
		self.tasks
			.values()
			.filter(|task| task.outcome().is_some())
			.map(|task| task.task.id)
			.collect()
	}

	/// The scheduler also runs this independently of Worker heartbeats.
	pub fn detect_stall(&mut self, task: TaskId, id: RunId, now: DateTime<Utc>) -> Result<Stall> {
		let state = self.task_mut(task)?;
		if stall(state, state.run(id)?, now) == Stall::None {
			return Ok(Stall::None);
		}
		let run = state.runs.get_mut(&id).ok_or_else(|| missing("Run"))?;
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
			Stall::None | Stall::Pause | Stall::Stop => {}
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

	/// Record the Execution Pod state transition (`Idle` or `Release`) to commit in the same
	/// transaction as the Run's lease release so no crash or stop signal can separate them.
	pub fn note_pod_leave(&mut self, auth: RunAuthority, leave: PodLeave) -> Result<()> {
		let state = self.task_mut(auth.task_id)?;
		let run = state.run(auth.run_id)?;
		if run.execution_generation != auth.generation {
			return Err(aidash_domain::Error::from(RunRefusal::Superseded).into());
		}
		if !run.phase.has_ended() {
			state
				.pod_leaves
				.insert(auth.run_id, (auth.generation, leave));
		}
		Ok(())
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
		let learns = self.workspace.dreaming_enabled;
		let state = self.task_mut(task)?;
		state.end_all_explicit_stop(now)?;
		state.dreaming_pending = learns;
		Ok(())
	}
	/// Let go of everyone who worked on a Task that has just ended, and note that there is something
	/// to learn from it. That outlives the delivery of its outcome.
	pub(crate) fn end_task(&mut self, task: TaskId, now: DateTime<Utc>) -> Result<()> {
		let learns = self.workspace.dreaming_enabled;
		let state = self.task_mut(task)?;
		state.end_all(now);
		state.dreaming_pending = learns;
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
		let malware_quarantined = state.is_malware_quarantined(auth.run_id);
		state.notify(auth.run_id, NoticeKind::Interrupt { cause }, now)?;
		let run = state
			.runs
			.get_mut(&auth.run_id)
			.ok_or_else(|| missing("Run"))?;
		if cause == Interrupt::Paused {
			let _ = run.pause(now);
			run.leave(&auth, Leave::Yield, now)
				.map_err(aidash_domain::Error::from)?;
			state.cleanup(auth.run_id, now);
			state.pod_leaves.insert(
				auth.run_id,
				(
					auth.generation,
					PodLeave::Release(aidash_domain::PodReason::Paused),
				),
			);
			return Ok(());
		}
		if cause == Interrupt::Stopped && !malware_quarantined {
			let had_live_lease =
				run.phase == aidash_domain::RunPhase::Running && !run.lease_has_expired(now);
			run.stop_preserving_checkpoint();
			state.cleanup(auth.run_id, now);
			state.set_stop_checkpoint_retained(auth.run_id, true)?;
			if had_live_lease {
				state.set_settling(
					auth.run_id,
					aidash_domain::ScratchSettling {
						generation: auth.generation,
						until: super::scratch::default_settling_until(now),
						reason: aidash_domain::SettlingReason::Stop,
					},
				)?;
			}
			return state.resolve_peer_waits(now);
		}
		run.stop();
		state.clear_settling(auth.run_id);
		let _ = state.set_stop_checkpoint_retained(auth.run_id, false);
		state.cleanup(auth.run_id, now);
		state.resolve_peer_waits(now)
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
			|| self.registry.agents.contains_key(&new.agent)
			|| is_host_agent(&new.agent.agent_id)
			|| self
				.tasks
				.values()
				.any(|s| s.specialists.contains_key(&new.agent))
		{
			return Err(Error::Conflict("Agent version already exists".into()));
		}
		let creator = self.definition(run)?.agent;
		let mut available = aidash_domain::task::specialist::TaskResources::default();
		available.add(creator.engine, creator.uses);
		let specialist = Specialist::create(&state.task, run, &auth, &available, new, now)?;
		let agent = specialist.agent.clone();
		self.task_mut(auth.task_id)?
			.specialists
			.insert(agent.clone(), specialist);
		Ok(agent)
	}
	/// A specialist as [`register_specialist`] takes it into the Tenant's Registry, with the Run
	/// that made it.
	///
	/// [`register_specialist`]: crate::tenants::TenantState::register_specialist
	pub fn export_specialist(
		&self,
		task: TaskId,
		agent: &AgentRef,
		person: IdentityId,
	) -> Result<(NewSpecialist, RunId)> {
		let by = self.access(person)?;
		let specialist = self
			.task(task)?
			.specialists
			.get(agent)
			.ok_or_else(|| missing("Specialist"))?;
		Ok((specialist.save(by)?, specialist.created_by_run_id))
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
	/// verdict or approved Goal change.
	pub fn advance(&mut self, task: TaskId, now: DateTime<Utc>) -> Result<()> {
		let state = self.task_mut(task)?;
		if state.task.status != TaskStatus::Active {
			return Ok(());
		}
		state.resolve_peer_waits(now)?;
		state.schedule_judge(now)?;
		let runs = state.runs.values().cloned().collect::<Vec<_>>();
		match help::next_after_leaving(
			&state.task,
			&runs,
			&state.candidates,
			state.judgments.iter().any(JudgmentAttempt::is_open),
		) {
			Next::Review { runs } => {
				let agents = if state.discovery.starting.is_empty() {
					state.task.first_participants(&state.agents)?
				} else {
					state.discovery.starting.clone()
				};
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
			Next::Nothing | Next::AwaitJudgment => {}
		}
		Ok(())
	}
}
impl TaskState {
	pub(super) fn notify(&mut self, id: RunId, kind: NoticeKind, now: DateTime<Utc>) -> Result<()> {
		self.inboxes
			.get_mut(&id)
			.ok_or_else(|| missing("Run inbox"))?
			.receive(Notice::new(Uuid::new_v4().into(), kind, now));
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
			self.forget_wait(id);
			self.wait_inputs.remove(&id);
			self.released_waits.remove(&id);
		}
	}
	pub(crate) fn end_all(&mut self, now: DateTime<Utc>) {
		for id in self.runs.keys().copied().collect::<Vec<_>>() {
			let run = self.runs.get_mut(&id).expect("existing Run");
			if self.task.status == TaskStatus::Completed {
				run.wind_down();
			} else {
				run.stop();
				self.clear_settling(id);
				let _ = self.set_stop_checkpoint_retained(id, false);
			}
			self.cleanup(id, now);
		}
		for request in &mut self.help {
			request.status = HelpStatus::Dropped
		}
	}

	/// Explicit stop of the whole Task (not access loss or malware revocation): grant bounded
	/// `SettlingReason::Stop` authority to any Run holding an active lease so its Worker can
	/// quiesce its Pod and save a final `Release` checkpoint, and retain checkpoints until the
	/// Task's outcome is delivered (ADR 0295 CK15).
	pub(crate) fn end_all_explicit_stop(&mut self, now: DateTime<Utc>) -> Result<()> {
		for id in self.runs.keys().copied().collect::<Vec<_>>() {
			let (already_ended, settling_gen) = {
				let run = self.runs.get(&id).expect("existing Run");
				let ended = run.phase.has_ended();
				let live_gen = (!ended
					&& run.phase == aidash_domain::RunPhase::Running
					&& !run.lease_has_expired(now))
				.then_some(run.execution_generation);
				(ended, live_gen)
			};
			if !already_ended {
				if self.is_malware_quarantined(id) {
					let run = self.runs.get_mut(&id).expect("existing Run");
					run.stop();
					self.clear_settling(id);
					let _ = self.set_stop_checkpoint_retained(id, false);
					self.cleanup(id, now);
					continue;
				}
				let run = self.runs.get_mut(&id).expect("existing Run");
				run.stop_preserving_checkpoint();
				self.cleanup(id, now);
				self.set_stop_checkpoint_retained(id, true)?;
				if let Some(generation) = settling_gen {
					self.set_settling(
						id,
						aidash_domain::ScratchSettling {
							generation,
							until: super::scratch::default_settling_until(now),
							reason: aidash_domain::SettlingReason::Stop,
						},
					)?;
				}
			}
		}
		for request in &mut self.help {
			request.status = HelpStatus::Dropped
		}
		Ok(())
	}
}
