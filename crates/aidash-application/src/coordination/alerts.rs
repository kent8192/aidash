//! Which Runs need a person's look, and what the person can do about one of them (ADR 0293).
//!
//! Alerts follow from the saved state alone, so they show even if no Worker runs.
use super::*;
use aidash_domain::{
	HarnessKind, RunAlert, RunAlertKind, RunAlertTracker, RunCondition, RunPhase, RunWaitDetail,
	WaitReason,
	budgets::ReservationState,
	external_operations::OperationState,
	run_alert::{RunTrouble, require_redoable},
	task::run::STALL_WARNING_AFTER,
};

/// Since when each Run has a model call out, leaving aside the reservations that only stand for a
/// whole turn of an External Agent.
type ModelCalls = BTreeMap<RunId, DateTime<Utc>>;

/// How many Runs go on, and how many alerts they have.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunCensus {
	pub runs: BTreeMap<(RunCondition, HarnessKind), u64>,
	pub alerts: BTreeMap<RunAlertKind, u64>,
}

impl RunCensus {
	pub fn add(&mut self, other: &Self) {
		for (key, count) in &other.runs {
			*self.runs.entry(*key).or_default() += count;
		}
		for (kind, count) in &other.alerts {
			*self.alerts.entry(*kind).or_default() += count;
		}
	}
}

impl WorkspaceState {
	pub fn run_census(&self, now: DateTime<Utc>) -> Result<RunCensus> {
		let mut census = RunCensus::default();
		let calls = self.model_calls()?;
		for state in self.tasks.values() {
			for run in state.runs.values().filter(|run| !run.phase.has_ended()) {
				let tracker = state.alert_tracker(run.id)?;
				for trouble in self.troubles(state, run, &tracker, &calls, now) {
					*census.alerts.entry(trouble.kind).or_default() += 1;
				}
				let is_stalled = stall(state, run, now).is_some();
				if let Some(condition) = RunCondition::of(run.phase, is_stalled) {
					let harness = self.harness_kind(run).unwrap_or(HarnessKind::InternalModel);
					*census.runs.entry((condition, harness)).or_default() += 1;
				}
			}
		}
		Ok(census)
	}

	/// Whether `call` only stands for a whole turn of an External Agent.
	pub fn is_whole_turn(&self, call: &Reservation) -> Result<bool> {
		let Some(state) = self.tasks.get(&call.task_id) else {
			return Ok(false);
		};
		let tracker = state.alert_tracker(call.run_id)?;
		Ok(tracker.open_turn() == Some(call.attempt_id.get()))
	}

	/// What goes wrong in the Runs of this Workspace now, the latest first. Everybody in the
	/// Workspace may see it.
	pub fn run_alerts(&self, viewer: IdentityId, now: DateTime<Utc>) -> Result<Vec<RunAlert>> {
		let by = self.access(viewer)?;
		let calls = self.model_calls()?;
		let mut alerts = Vec::new();
		for state in self.tasks.values() {
			let task = &state.task;
			let may_act = task.status.is_open()
				&& by
					.require_requester_or_administrator(task.requester_identity_id)
					.is_ok();
			for run in state.runs.values().filter(|run| !run.phase.has_ended()) {
				let tracker = state.alert_tracker(run.id)?;
				for trouble in self.troubles(state, run, &tracker, &calls, now) {
					let summary = if trouble.kind == RunAlertKind::ScratchUnsaved {
						let last_saved = state
							.scratch_ledger(run.id)
							.ok()
							.and_then(|ledger| ledger.newest().map(|record| record.saved_at));
						trouble.unsaved_summary(last_saved)
					} else {
						trouble.summary()
					};
					alerts.push(RunAlert {
						id: trouble.kind.id(run.id),
						kind: trouble.kind,
						task_id: task.id,
						task_title: task.title.clone(),
						run_id: run.id,
						role_kind: run.role_kind,
						agent_id: run.agent_id.clone(),
						agent_version: run.agent_version.clone(),
						engine_kind: self.harness_kind(run).unwrap_or(HarnessKind::InternalModel),
						started_at: trouble.started_at,
						detected_at: trouble.detected_at,
						summary,
						acknowledged: tracker.is_acknowledged(&trouble),
						subject: trouble.subject,
						streak_count: trouble.streak_count,
						may_act,
					});
				}
			}
		}
		alerts.sort_by_key(|alert| (std::cmp::Reverse(alert.detected_at), alert.id));
		Ok(alerts)
	}

	fn troubles(
		&self,
		state: &TaskState,
		run: &TaskRun,
		tracker: &RunAlertTracker,
		calls: &ModelCalls,
		now: DateTime<Utc>,
	) -> Vec<RunTrouble> {
		let reply = state.awaits_model(run, tracker, calls);
		let overdue_reply = reply.and_then(|since| {
			RunTrouble::overdue(RunAlertKind::ModelReplyOverdue, None, since, now)
		});
		let blocked = (run.phase.is_executing()
			&& run.role_kind == RunKind::Participant
			&& state.task.status == TaskStatus::Active)
			.then(|| {
				let inbox = state.inboxes.get(&run.id)?;
				let since = inbox
					.pending(&state.messages)
					.into_iter()
					.filter(|n| n.priority >= aidash_domain::NoticePriority::High)
					.map(|n| n.created_at.max(run.last_progress_at))
					.min()?;
				RunTrouble::overdue(RunAlertKind::NoticeDeliveryBlocked, None, since, now)
			})
			.flatten();
		let overdue_wait = reply
			.is_none()
			.then(|| self.other_wait(state, run, now))
			.flatten()
			.and_then(|subject| {
				RunTrouble::overdue(
					RunAlertKind::WaitingOverdue,
					Some(subject),
					state.phase_since(run),
					now,
				)
			});
		overdue_reply
			.into_iter()
			.chain(overdue_wait)
			.chain(blocked)
			.chain(stall(state, run, now))
			.chain(tracker.streaks())
			.chain(unsaved(state, run))
			.chain(image_revoked_trouble(state, run))
			.collect()
	}

	/// What `run` waits for, if that is neither a person, nor a time that is set, nor room in its
	/// own Task.
	fn other_wait(
		&self,
		state: &TaskState,
		run: &TaskRun,
		now: DateTime<Utc>,
	) -> Option<&'static str> {
		match run.phase {
			RunPhase::Ready => (state.has_room(run.id, now)
				&& self.check_access(state.task.id, run.id).is_ok())
			.then_some(RunWaitDetail::WorkerSlot.as_str()),
			RunPhase::WaitingForOperation => {
				if let Some(wait) = &run.peer_wait {
					return (now >= wait.deadline_at).then_some(RunWaitDetail::PeerWait.as_str());
				}
				let is_excluded = matches!(
					run.wait_reason,
					Some(WaitReason::HumanQuestion | WaitReason::Consent)
				) || state.retry_waits.contains_key(&run.id)
					|| state.is_image_revoked_wait(run.id)
					|| state.is_image_malware_wait(run.id)
					|| state.operation_needs_a_person(run.id);
				(!is_excluded).then(|| {
					if state.is_unbound(run.id) {
						self.unbound_wait_detail(run).as_str()
					} else if state.is_image_check_wait(run.id) {
						RunWaitDetail::ImageCheck.as_str()
					} else {
						"external_operation"
					}
				})
			}
			_ => None,
		}
	}

	fn model_calls(&self) -> Result<ModelCalls> {
		let mut turns = BTreeSet::new();
		for state in self.tasks.values() {
			for run in state.runs.values().filter(|run| !run.phase.has_ended()) {
				turns.extend(state.alert_tracker(run.id)?.open_turn());
			}
		}
		let mut calls = ModelCalls::new();
		for row in self.reservations.values() {
			if row.state == ReservationState::Dispatched && !turns.contains(&row.attempt_id.get()) {
				let since = calls.entry(row.run_id).or_insert(row.created_at);
				*since = (*since).min(row.created_at);
			}
		}
		Ok(calls)
	}

	/// What each live Run of a Task waits for right now, where its phase does not tell.
	pub fn wait_details(
		&self,
		task: TaskId,
		now: DateTime<Utc>,
	) -> Result<BTreeMap<RunId, RunWaitDetail>> {
		let state = self.task(task)?;
		let calls = self.model_calls()?;
		let mut details = BTreeMap::new();
		for run in state.runs.values().filter(|run| !run.phase.has_ended()) {
			let tracker = state.alert_tracker(run.id)?;
			let waits = run.phase == RunPhase::WaitingForOperation;
			let detail = if run.wait_reason == Some(WaitReason::Peer) {
				RunWaitDetail::PeerWait
			} else if state.awaits_model(run, &tracker, &calls).is_some() {
				RunWaitDetail::ModelReply
			} else if waits && state.retry_waits.contains_key(&run.id) {
				RunWaitDetail::RetryBackoff
			} else if waits && state.is_image_malware_wait(run.id) {
				RunWaitDetail::ImageMalware
			} else if waits && state.is_image_revoked_wait(run.id) {
				RunWaitDetail::ImageRevoked
			} else if waits && state.is_image_check_wait(run.id) {
				RunWaitDetail::ImageCheck
			} else if waits && state.is_unbound(run.id) {
				self.unbound_wait_detail(run)
			} else if run.phase == RunPhase::Ready && state.has_room(run.id, now) {
				RunWaitDetail::WorkerSlot
			} else {
				continue;
			};
			details.insert(run.id, detail);
		}
		Ok(details)
	}

	/// Distinguishes a Run waiting for a personal subscription sign-in (`AccountSignIn`) from
	/// one waiting for a Connection or Model setup (`ModelUnbound`) (ADR 0295 OA).
	fn unbound_wait_detail(&self, run: &TaskRun) -> RunWaitDetail {
		if let Ok(engine) = self.engine(run)
			&& matches!(
				self.registry.payer(&engine),
				Ok(crate::registry::Payer::Subscription(_))
			) {
			return RunWaitDetail::AccountSignIn;
		}
		RunWaitDetail::ModelUnbound
	}

	/// The Requester or an administrator decides about a Run of an open Task.
	fn check_control(&self, task: TaskId, run: RunId, person: IdentityId) -> Result<()> {
		let by = self.access(person)?;
		let state = self.task(task)?;
		by.require_requester_or_administrator(state.task.requester_identity_id)?;
		state
			.task
			.require_open()
			.map_err(aidash_domain::Error::from)?;
		state.run(run)?;
		Ok(())
	}

	/// Stop one Run. What it published stays, and the Task goes on without it.
	/// Any active Worker gets bounded `SettlingReason::Stop` authority for a final checkpoint,
	/// which is retained until the Task's outcome is delivered (ADR 0295 CK15).
	pub fn stop_run(
		&mut self,
		task: TaskId,
		run: RunId,
		person: IdentityId,
		now: DateTime<Utc>,
	) -> Result<()> {
		self.check_control(task, run, person)?;
		match self.task(task)?.run(run)?.phase {
			RunPhase::Stopped => return Ok(()),
			phase if phase.has_ended() => {
				return Err(Error::Conflict("The Run has already ended".into()));
			}
			_ => {}
		}
		self.task_mut(task)?.end_run_explicit_stop(run, now)?;
		self.advance(task, now)
	}

	/// Stop a participant and let the same Agent start over, with an empty Scratch Space and
	/// without the former conversation. Returns the new Run.
	pub fn redo_run(
		&mut self,
		task: TaskId,
		run: RunId,
		person: IdentityId,
		now: DateTime<Utc>,
	) -> Result<RunId> {
		self.check_control(task, run, person)?;
		let state = self.task_mut(task)?;
		let former = state.run(run)?;
		require_redoable(former)?;
		let agent = former.agent();
		state.end_run(run, now)?;
		// The Task is not looked at in between: it would end its work, or ask how to go on, for
		// want of a participant.
		Ok(state.add_run(RunKind::Participant, agent, now))
	}

	/// Explicitly pause one Run: stop scheduling new Slots for it and interrupt any active holder
	/// so it saves a checkpoint, yields, and releases its Execution Pod.
	pub fn pause_run(
		&mut self,
		task: TaskId,
		run: RunId,
		person: IdentityId,
		now: DateTime<Utc>,
	) -> Result<bool> {
		self.check_control(task, run, person)?;
		let state = self.task_mut(task)?;
		let target = state.runs.get_mut(&run).ok_or_else(|| missing("Run"))?;
		let changed = target.pause(now).map_err(aidash_domain::Error::from)?;
		if changed {
			crate::egress::revoke_stale(&mut state.grants, target, now);
		}
		Ok(changed)
	}

	/// Resume a paused Run so it can take a Slot again when ready.
	pub fn resume_run(
		&mut self,
		task: TaskId,
		run: RunId,
		person: IdentityId,
		now: DateTime<Utc>,
	) -> Result<bool> {
		self.check_control(task, run, person)?;
		let state = self.task_mut(task)?;
		let target = state.runs.get_mut(&run).ok_or_else(|| missing("Run"))?;
		let changed = target.unpause(now).map_err(aidash_domain::Error::from)?;
		Ok(changed)
	}

	/// The person has seen the trouble that `run` is in. It stays out of the inbox until it begins
	/// anew.
	pub fn acknowledge_run_alert(
		&mut self,
		task: TaskId,
		run: RunId,
		kind: RunAlertKind,
		person: IdentityId,
		now: DateTime<Utc>,
	) -> Result<DateTime<Utc>> {
		self.check_control(task, run, person)?;
		let state = self.task_mut(task)?;
		let mut tracker = state.alert_tracker(run)?;
		tracker.acknowledge(kind, now);
		state.keep_alert_tracker(run, &tracker)?;
		Ok(now)
	}

	/// Note when each Run came into its phase. The repository calls it for every change, because a
	/// phase changes in many places.
	pub fn note_phase_changes(&mut self, before: &Self, now: DateTime<Utc>) {
		for (id, state) in &mut self.tasks {
			let before = before.tasks.get(id);
			for run in state.runs.values() {
				let phase = before.and_then(|b| Some(b.runs.get(&run.id)?.phase));
				if phase != Some(run.phase) {
					state.run_phase_changed_at.insert(run.id, now);
				}
			}
		}
	}
}

/// A save that failed for a reason that needs somebody, or for which the environment did not wait.
fn unsaved(state: &TaskState, run: &TaskRun) -> Option<RunTrouble> {
	// A ledger that cannot be read stops the Run itself, and must not hide the other alerts.
	let ledger = state.scratch_ledger(run.id).ok()?;
	let failure = ledger
		.failure()
		.filter(|failure| failure.needs_attention())?;
	let at = failure.attention_at.unwrap_or(failure.last_at);
	Some(RunTrouble {
		kind: RunAlertKind::ScratchUnsaved,
		started_at: at,
		detected_at: at,
		subject: Some(failure.kind.code().into()),
		streak_count: None,
	})
}

/// A Run halted due to base image revocation or malware detection (`IM33`-`IM35`, `UI.md`).
fn image_revoked_trouble(state: &TaskState, run: &TaskRun) -> Option<RunTrouble> {
	if state.is_image_malware_wait(run.id) {
		let at = state.phase_since(run);
		return Some(RunTrouble {
			kind: RunAlertKind::ImageRevoked,
			started_at: at,
			detected_at: at,
			subject: Some("malware".into()),
			streak_count: None,
		});
	}
	if state.is_image_revoked_wait(run.id) {
		let at = state.phase_since(run);
		return Some(RunTrouble {
			kind: RunAlertKind::ImageRevoked,
			started_at: at,
			detected_at: at,
			subject: Some("revoked".into()),
			streak_count: None,
		});
	}
	None
}

/// Seen here even if no Worker is left that would warn the Run.
fn stall(state: &TaskState, run: &TaskRun, now: DateTime<Utc>) -> Option<RunTrouble> {
	if state.is_retrying_release_save(run.id, now) {
		return None;
	}
	let due = run.last_progress_at + STALL_WARNING_AFTER;
	let is_stalled =
		run.phase == RunPhase::Running && (run.stall_warned_at.is_some() || now >= due);
	is_stalled.then(|| RunTrouble {
		kind: RunAlertKind::RunStalled,
		started_at: run.last_progress_at,
		detected_at: run.stall_warned_at.map_or(due, |warned| warned.min(due)),
		subject: None,
		streak_count: None,
	})
}

impl TaskState {
	fn end_run(&mut self, id: RunId, now: DateTime<Utc>) -> Result<()> {
		self.runs.get_mut(&id).ok_or_else(|| missing("Run"))?.stop();
		self.clear_settling(id);
		let _ = self.set_stop_checkpoint_retained(id, false);
		self.cleanup(id, now);
		self.resolve_peer_waits(now)
	}

	fn end_run_explicit_stop(&mut self, id: RunId, now: DateTime<Utc>) -> Result<()> {
		if self.is_malware_quarantined(id) {
			return self.end_run(id, now);
		}
		let settling_gen = {
			let run = self.runs.get(&id).ok_or_else(|| missing("Run"))?;
			(run.phase == RunPhase::Running && !run.lease_has_expired(now))
				.then_some(run.execution_generation)
		};
		self.runs
			.get_mut(&id)
			.ok_or_else(|| missing("Run"))?
			.stop_preserving_checkpoint();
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
		self.resolve_peer_waits(now)
	}

	fn phase_since(&self, run: &TaskRun) -> DateTime<Utc> {
		self.run_phase_changed_at
			.get(&run.id)
			.copied()
			.unwrap_or(run.last_progress_at)
	}

	/// Since when `run` waits for nothing but its model.
	fn awaits_model(
		&self,
		run: &TaskRun,
		tracker: &RunAlertTracker,
		calls: &ModelCalls,
	) -> Option<DateTime<Utc>> {
		let is_named = self
			.wait_keys
			.get(&run.id)
			.is_some_and(|key| key.starts_with("inference:"));
		let idle = tracker
			.idle_since()
			.filter(|_| run.phase == RunPhase::Running)
			// Whatever the harness told since then came from its model.
			.map(|since| since.max(run.last_progress_at));
		calls
			.get(&run.id)
			.copied()
			.into_iter()
			.chain(is_named.then(|| self.phase_since(run)))
			.chain(idle)
			.min()
	}

	/// Whether the Task lets one more Run execute beside those that do.
	fn has_room(&self, id: RunId, now: DateTime<Utc>) -> bool {
		self.busy(id, now) < usize::from(self.task.max_concurrency)
	}

	/// How many other Runs hold a Slot.
	pub(super) fn busy(&self, id: RunId, now: DateTime<Utc>) -> usize {
		self.runs
			.values()
			.filter(|r| r.id != id && r.phase == RunPhase::Running && !r.lease_has_expired(now))
			.count()
	}

	/// Whether the operation that `run` waits for is itself in somebody's inbox.
	fn operation_needs_a_person(&self, run: RunId) -> bool {
		let Some(id) = self.operation_waits.get(&run) else {
			return false;
		};
		self.operations
			.iter()
			.find(|op| op.id == *id)
			.is_some_and(|op| match op.state {
				OperationState::ConsentPending | OperationState::PayloadConflict => true,
				OperationState::DispatchedOutcomeUnknown => !op.is_stopped(),
				_ => false,
			})
	}
}
