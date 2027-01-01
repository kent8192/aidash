//! A Slot takes a Ready Run or recovers an expired lease. A graceful drain
//! closes admission, then yields at a durable boundary. An interrupt cancels
//! the active operation immediately, without waiting for another model turn.
pub mod terminal;
pub mod timings;
pub mod upkeep;

use crate::{
	Runtime,
	agent::{Action, Progress, Saving},
	coordination,
	recovery::{self, SaveError, ScratchStorage},
};
use aidash_application::{
	Error, OutsideTx, Result, coordination::WorkspaceState, ports::WorkspaceRepository,
	recovery::ProviderAdmissionWait, task_group::spawn_isolated_root,
};
use aidash_domain::{
	CheckpointPurpose, CheckpointRecord, RunAuthority, RunPhase, SaveFailureKind, ScratchSpace,
	notice::Interrupt,
	task::{Leave, Stall},
};
use chrono::{DateTime, Utc};
use std::{num::NonZeroU16, sync::Arc, time::Duration};
use tokio::{sync::watch, time::Instant};

mod external;
mod inference;

async fn wait_for_news(news: &mut watch::Receiver<u64>) -> bool {
	match tokio::time::timeout(Duration::from_secs(1), news.changed()).await {
		Ok(Ok(())) => true,
		Ok(Err(_)) => {
			tokio::time::sleep(Duration::from_secs(1)).await;
			false
		}
		Err(_) => false,
	}
}

/// When a provider that did not say when is asked again.
pub(crate) const RETRY: chrono::Duration = chrono::Duration::seconds(30);
/// When a payer is looked at again that the Tenant has set up and the provider does not know.
pub(crate) const UNBOUND_RETRY: chrono::Duration = chrono::Duration::seconds(60);

/// When a renewal of the lease that failed is tried again.
const HEARTBEAT_RETRY: Duration = Duration::from_secs(1);
/// How long before its lease runs out a step is cut that nobody could renew the lease for.
const LEASE_MARGIN: Duration = Duration::from_secs(2);

/// Whether a failed renewal says nothing about the authority of the Run, so that the next one may
/// succeed. What the Workspace itself refused stays refused.
fn may_pass(error: &Error) -> bool {
	matches!(error, Error::TemporaryDatabase(_) | Error::Port(_)) || error.is_external()
}

/// A completed step, after which the Run still has its lease.
struct Completed {
	step: u64,
	/// Whether the committed copy of the Scratch Space goes through it.
	is_saved: bool,
}

/// When a refusal is worth another try. `None` is an error that no time cures.
fn passes_in(error: &Error, now: DateTime<Utc>) -> Option<chrono::Duration> {
	if let Some(throttle) = error.provider_throttle() {
		let asked = throttle
			.retry_after
			.map(|delay| chrono::Duration::from_std(delay).unwrap_or(chrono::Duration::MAX));
		return Some(asked.unwrap_or(RETRY));
	}
	if let Error::Port(source) = error
		&& let Some(ProviderAdmissionWait(wait)) = source.downcast_ref()
	{
		return Some(wait.next_try - now);
	}
	match error {
		Error::ProviderUnbound { .. } => Some(UNBOUND_RETRY),
		Error::Plan(_) => Some(RETRY),
		error if error.provider_dispatch_blocked() || error.is_external() => Some(RETRY),
		_ => None,
	}
}

#[derive(Clone)]
pub struct Settings {
	pub worker_id: String,
	pub lease: Duration,
	/// Give other waiting Runs a turn even when an Agent keeps making calls.
	pub steps_per_slot: NonZeroU16,
}

pub struct Worker<R> {
	checkpoint_retry: Duration,
	repository: Arc<R>,
	runtime: Arc<dyn Runtime>,
	scratch: Arc<dyn ScratchStorage>,
	settings: Settings,
	lease: chrono::Duration,
	drain: watch::Receiver<bool>,
}

impl<R: WorkspaceRepository + 'static> Worker<R> {
	pub fn new(
		repository: Arc<R>,
		runtime: Arc<dyn Runtime>,
		scratch: Arc<dyn ScratchStorage>,
		settings: Settings,
		drain: watch::Receiver<bool>,
	) -> Result<Self> {
		let lease = chrono::Duration::from_std(settings.lease)
			.map_err(|_| Error::Invalid("execution lease too long".into()))?;
		if settings.worker_id.trim().is_empty() || settings.lease / 3 == Duration::ZERO {
			return Err(Error::Invalid(
				"a Slot needs a Worker id and a renewable lease".into(),
			));
		}
		Ok(Self {
			checkpoint_retry: Duration::from_secs(300),
			repository,
			runtime,
			scratch,
			settings,
			lease,
			drain,
		})
	}

	/// The supervisor keeps renewing the lease while Scratch storage recovers.
	pub fn with_checkpoint_retry(mut self, window: Duration) -> Self {
		self.checkpoint_retry = window;
		self
	}

	/// Returns None after drain begins. A successful result names the durable
	/// state on release. The receiver belongs exclusively to this Run.
	pub async fn execute(
		self: &Arc<Self>,
		outside: &mut OutsideTx,
		space: ScratchSpace,
		interrupt: watch::Receiver<Option<Interrupt>>,
	) -> Result<Option<RunPhase>> {
		self.execute_with_news(outside, space, interrupt, watch::channel(0).1)
			.await
	}

	/// As above, with a separate watch for committed Run news (ADR 0294).
	pub async fn execute_with_news(
		self: &Arc<Self>,
		outside: &mut OutsideTx,
		space: ScratchSpace,
		mut interrupt: watch::Receiver<Option<Interrupt>>,
		news: watch::Receiver<u64>,
	) -> Result<Option<RunPhase>> {
		if *self.drain.borrow() {
			return Ok(None);
		}
		let start = Instant::now();
		let auth = self
			.repository
			.acquire_task_run(
				outside,
				space.workspace_id,
				space.task_id,
				space.run_id,
				&self.settings.worker_id,
				self.lease,
			)
			.await?;
		self.execute_held(outside, auth, start, &mut interrupt, news)
			.await
			.map(Some)
	}

	/// Serve one Slot without requiring an already materialized Run id.
	pub async fn execute_next(
		self: &Arc<Self>,
		outside: &mut OutsideTx,
		workspace: aidash_domain::WorkspaceId,
		interrupt: watch::Receiver<Option<Interrupt>>,
	) -> Result<Option<(RunAuthority, RunPhase)>> {
		self.execute_next_with_news(outside, workspace, interrupt, watch::channel(0).1)
			.await
	}

	/// As above, with a separate watch for committed Run news (ADR 0294).
	pub async fn execute_next_with_news(
		self: &Arc<Self>,
		outside: &mut OutsideTx,
		workspace: aidash_domain::WorkspaceId,
		mut interrupt: watch::Receiver<Option<Interrupt>>,
		news: watch::Receiver<u64>,
	) -> Result<Option<(RunAuthority, RunPhase)>> {
		if *self.drain.borrow() {
			return Ok(None);
		}
		let start = Instant::now();
		// Help admission and lease acquisition occur in the same transaction.
		let acquired = self
			.repository
			.transact(outside, workspace, |state, now| {
				if *self.drain.borrow() {
					return Ok(None);
				}
				state.acquire_next(&self.settings.worker_id, self.lease, now)
			})
			.await?;
		let Some(auth) = acquired else {
			return Ok(None);
		};
		let phase = self
			.execute_held(outside, auth, start, &mut interrupt, news)
			.await?;
		Ok(Some((auth, phase)))
	}

	/// Accept only work from the selected Task. The repository rechecks admission on retries.
	pub async fn execute_task_next_with_news(
		self: &Arc<Self>,
		outside: &mut OutsideTx,
		workspace: aidash_domain::WorkspaceId,
		task_id: aidash_domain::TaskId,
		interrupt: watch::Receiver<Option<Interrupt>>,
		news: watch::Receiver<u64>,
	) -> Result<Option<(RunAuthority, RunPhase)>> {
		let Some((auth, start)) = self.acquire_task_next(outside, workspace, task_id).await? else {
			return Ok(None);
		};
		let phase = self
			.execute_acquired(outside, auth, start, interrupt, news)
			.await?;
		Ok(Some((auth, phase)))
	}

	/// Split acquisition from execution so the Pod can route signals to the actual generation
	/// before inference begins, even when admission just materialized a new Participant.
	pub async fn acquire_task_next(
		&self,
		outside: &mut OutsideTx,
		workspace: aidash_domain::WorkspaceId,
		task_id: aidash_domain::TaskId,
	) -> Result<Option<(RunAuthority, Instant)>> {
		let start = Instant::now();
		let acquired = self
			.repository
			.transact_task(outside, workspace, task_id, |state, now| {
				if *self.drain.borrow() {
					return Ok(None);
				}
				state.task(task_id)?;
				if state.tasks.len() == 1 {
					return state.acquire_next(&self.settings.worker_id, self.lease, now);
				}
				let mut selected = state.clone();
				selected.tasks.retain(|id, _| *id == task_id);
				selected
					.reservations
					.retain(|_, row| row.task_id == task_id);
				let acquired = selected.acquire_next(&self.settings.worker_id, self.lease, now)?;
				state.tasks.append(&mut selected.tasks);
				Ok(acquired)
			})
			.await?;
		Ok(acquired.map(|auth| (auth, start)))
	}

	pub async fn execute_acquired(
		self: &Arc<Self>,
		outside: &mut OutsideTx,
		auth: RunAuthority,
		start: Instant,
		mut interrupt: watch::Receiver<Option<Interrupt>>,
		news: watch::Receiver<u64>,
	) -> Result<RunPhase> {
		self.execute_held(outside, auth, start, &mut interrupt, news)
			.await
	}

	async fn execute_held(
		self: &Arc<Self>,
		outside: &mut OutsideTx,
		auth: RunAuthority,
		start: Instant,
		interrupt: &mut watch::Receiver<Option<Interrupt>>,
		news: watch::Receiver<u64>,
	) -> Result<RunPhase> {
		let cause = *interrupt.borrow_and_update();
		let result = if let Some(reason) = cause {
			self.repository
				.transact_task(
					outside,
					auth.workspace_id,
					auth.task_id,
					move |state, now| state.interrupt(auth, reason, now),
				)
				.await
		} else {
			self.supervise(outside, auth, start.elapsed(), interrupt, news)
				.await
		};
		let phase = self
			.repository
			.read_task(outside, auth.workspace_id, auth.task_id, move |state, _| {
				Ok(state.task(auth.task_id)?.run(auth.run_id)?.phase)
			})
			.await?;
		if phase.has_ended() {
			recovery::reclaim_run(
				outside,
				&*self.repository,
				&*self.scratch,
				auth.workspace_id,
				auth.task_id,
				auth.run_id,
			)
			.await?;
		}
		result?;
		Ok(phase)
	}

	/// An error of a Run that has been let go of meanwhile is what cut it off. An External Agent's
	/// report ends the Run while its Worker still waits for the job.
	async fn supervise(
		self: &Arc<Self>,
		outside: &mut OutsideTx,
		auth: RunAuthority,
		elapsed: Duration,
		interrupt: &mut watch::Receiver<Option<Interrupt>>,
		news: watch::Receiver<u64>,
	) -> Result<()> {
		let Err(error) = self
			.hold_lease(outside, auth, elapsed, interrupt, news)
			.await
		else {
			return Ok(());
		};
		let is_let_go = self
			.repository
			.read_task(outside, auth.workspace_id, auth.task_id, move |state, _| {
				coordination::let_go(state, auth)
			})
			.await?;
		if !is_let_go {
			return Err(error);
		}
		tracing::debug!(run_id = %auth.run_id, %error, "the Run was let go of during its step");
		Ok(())
	}

	async fn hold_lease(
		self: &Arc<Self>,
		outside: &mut OutsideTx,
		auth: RunAuthority,
		elapsed: Duration,
		interrupt: &mut watch::Receiver<Option<Interrupt>>,
		news: watch::Receiver<u64>,
	) -> Result<()> {
		let worker = self.clone();
		let mut held_until = Instant::now() + self.settings.lease.saturating_sub(elapsed);
		let mut step = spawn_isolated_root(outside, move |child| {
			Box::pin(
				async move { timings::with_lease(elapsed, worker.drive(child, auth, news)).await },
			)
		});
		let mut listening = true;
		let period = (self.settings.lease / 3).min(Duration::from_secs(3));
		let mut tick = tokio::time::interval_at(Instant::now() + period, period);
		tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
		loop {
			tokio::select! {
				biased;
				changed = interrupt.changed(), if listening => {
					listening = changed.is_ok();
					let cause = *interrupt.borrow_and_update();
					if let Some(reason)=cause {
						step.abort_and_join().await;
						break self.repository.transact_task(outside,auth.workspace_id,auth.task_id,move |state,now|{
							state.interrupt(auth,reason,now)
						}).await;
					}
				}
				done = step.wait() => break done.value,
				_ = tick.tick() => {
					let asked = Instant::now();
					let heartbeat = self.repository.heartbeat_run(outside,auth,self.lease).await;
					match heartbeat {
						Ok(Stall::None|Stall::Warn) => held_until = asked + self.settings.lease,
						Ok(Stall::Reclaim) => {
							step.abort_and_join().await;
							break Ok(())
						}
						Err(error) if may_pass(&error) && Instant::now() + LEASE_MARGIN < held_until => {
							tracing::warn!(run_id = %auth.run_id, %error, "the lease was not renewed, trying again");
							tick.reset_after(HEARTBEAT_RETRY);
						}
						Err(error) => {
							step.abort_and_join().await;
							break Err(error)
						}
					}
				}
			}
		}
	}

	/// Take the Run's next steps on the engine it has now.
	async fn drive(
		&self,
		outside: &mut OutsideTx,
		auth: RunAuthority,
		mut news: watch::Receiver<u64>,
	) -> Result<()> {
		let is_external = self
			.repository
			.transact_task(
				outside,
				auth.workspace_id,
				auth.task_id,
				move |state, now| {
					let run = state.admit(auth, now)?;
					match state.engine(run) {
						Ok(engine) => Ok(Some(engine.harness_kind().is_external())),
						Err(_) if state.wait_model_unbound(auth, now)? => Ok(None),
						Err(error) => Err(error),
					}
				},
			)
			.await?;
		match is_external {
			Some(true) => self.converse(outside, auth, &mut news).await,
			Some(false) => self.work(outside, auth, &mut news).await,
			None => Ok(()),
		}
	}

	/// The model was not called, or it refused. Let go of the Run until that can have changed, or
	/// give the error back if it cannot change.
	async fn hold(
		&self,
		outside: &mut OutsideTx,
		auth: RunAuthority,
		error: Error,
		retry: Option<chrono::Duration>,
	) -> Result<()> {
		tracing::warn!(run_id = %auth.run_id, %error, "no model call was made");
		let is_held = self
			.repository
			.transact_task(outside, auth.workspace_id, auth.task_id, |state, now| {
				if state.wait_model_unbound(auth, now)? {
					return Ok(true);
				}
				let Some(delay) = passes_in(&error, now).or(retry) else {
					return Ok(false);
				};
				state.wait_model_retry(auth, delay, now)?;
				Ok(true)
			})
			.await?;
		if is_held { Ok(()) } else { Err(error) }
	}

	async fn work(
		&self,
		outside: &mut OutsideTx,
		auth: RunAuthority,
		news: &mut watch::Receiver<u64>,
	) -> Result<()> {
		let starting_step = self
			.repository
			.transact_task(
				outside,
				auth.workspace_id,
				auth.task_id,
				move |state, now| {
					state.admit(auth, now)?;
					Progress::recover(state, auth, now)
				},
			)
			.await?;
		let Some(starting_step) = starting_step else {
			return Ok(());
		};
		let is_complete =
			recovery::restore(outside, &*self.repository, &*self.scratch, auth).await?;
		let mut last = Completed {
			step: starting_step,
			is_saved: is_complete || starting_step == 0,
		};
		for _ in 0..self.settings.steps_per_slot.get() {
			if *self.drain.borrow() {
				break;
			}
			// The next step can end the lease, or this process with it.
			if !last.is_saved {
				last.is_saved = self.save(outside, auth, last.step).await?;
			}
			let next = self.advance(outside, auth, news);
			match timings::record(RunPhase::Running, last.step, next).await? {
				Some(completed) => last = completed,
				None => return Ok(()),
			}
		}
		self.yield_slot(outside, auth, last).await
	}

	/// Take one step. `None` once the Run is let go of.
	async fn advance(
		&self,
		outside: &mut OutsideTx,
		auth: RunAuthority,
		news: &mut watch::Receiver<u64>,
	) -> Result<Option<Completed>> {
		let mut saving = Saving::Unasked;
		let mut decided = self.next(outside, auth, &saving).await;
		if let Ok((Action::Save(step), _)) = decided {
			saving = match self.release_copy(outside, auth, step).await {
				Some(copy) => Saving::Saved(copy, step),
				None => Saving::Failed,
			};
			decided = self.next(outside, auth, &saving).await;
		}
		let (done, is_saved) = match decided {
			Ok((Action::Infer(run), _)) => {
				let answered = timings::model(self.infer(outside, auth, *run, news)).await?;
				(answered, false)
			}
			Ok((
				Action::Invoke {
					invocation,
					recovering,
					step,
				},
				_,
			)) => {
				let id = invocation.id;
				let outcome = timings::tool(async {
					if recovering {
						self.runtime.reconcile(outside, *invocation).await
					} else {
						self.runtime.invoke(outside, *invocation).await
					}
				})
				.await;
				let outcome = match outcome {
					Err(Error::ToolRefused(reason)) if !recovering => crate::ToolOutcome::Returned(
						aidash_domain::agent_result::AgentResult::rejected(reason.as_ref()),
					),
					other => other?,
				};
				// The answer can let go of the Run, so what the tool left commits with it.
				let copy = match &outcome {
					crate::ToolOutcome::WaitingForOperation(_)
					| crate::ToolOutcome::WaitingForEvent(_) => self.release_copy(outside, auth, step).await,
					_ => self.copy(outside, auth, step).await,
				};
				let is_saved = copy.is_some();
				let done = self
					.repository
					.transact_task(
						outside,
						auth.workspace_id,
						auth.task_id,
						move |state, now| {
							if let Some(copy) = &copy {
								state.commit_checkpoint(auth, copy.clone(), now)?;
							}
							Progress::tool(state, auth, id, outcome, now)
						},
					)
					.await?;
				(done, is_saved)
			}
			Err(error) => {
				let refusal = coordination::refused(error)?;
				self.repository
					.transact_task(
						outside,
						auth.workspace_id,
						auth.task_id,
						move |state, now| {
							let done = Progress::reject(state, auth, refusal, now)?;
							let is_saved = match (&done, &saving) {
								(Action::Progress(reached), Saving::Saved(copy, step))
									if reached == step =>
								{
									state.commit_checkpoint(auth, copy.clone(), now)?;
									true
								}
								_ => false,
							};
							Ok((done, is_saved))
						},
					)
					.await?
			}
			Ok((Action::Released, is_saved)) => {
				timings::outcome("released");
				(Action::Released, is_saved)
			}
			Ok(other) => other,
		};
		match done {
			Action::Progress(step) => Ok(Some(Completed { step, is_saved })),
			Action::Released => Ok(None),
			Action::Infer(_) | Action::Invoke { .. } | Action::Save(_) => {
				Err(Error::Internal("unfinished step".into()))
			}
		}
	}

	/// Decide on the next action, and carry out a call that only the shared Task needs. Also returns
	/// whether that committed the copy in `saving`.
	async fn next(
		&self,
		outside: &mut OutsideTx,
		auth: RunAuthority,
		saving: &Saving,
	) -> Result<(Action, bool)> {
		let _context = timings::context();
		let free_slots = self.runtime.free_slots();
		let saving = saving.clone();
		let step = move |state: &mut WorkspaceState, now| {
			let action = Progress::next(state, auth, free_slots, &saving, now)?;
			let committed = state
				.task(auth.task_id)?
				.run(auth.run_id)?
				.scratch_checkpoint_id;
			let is_saved = matches!(&saving, Saving::Saved(copy, _) if committed == Some(copy.id));
			Ok((action, is_saved))
		};
		let in_task = step.clone();
		let action = self
			.repository
			.transact_task(
				outside,
				auth.workspace_id,
				auth.task_id,
				move |state, now| {
					if Progress::needs_workspace(state, auth)? {
						return Ok(None);
					}
					in_task(state, now).map(Some)
				},
			)
			.await?;
		if let Some(action) = action {
			return Ok(action);
		}
		self.repository
			.transact(outside, auth.workspace_id, step)
			.await
	}

	/// Copy the Scratch Space for a transaction to commit. Work that is done counts even without its
	/// files, so a copy that fails holds nothing up: it is tried again before the next step, and a
	/// Worker Pod that lacks the files tells the Agent of the gap.
	async fn copy(
		&self,
		outside: &mut OutsideTx,
		auth: RunAuthority,
		step: u64,
	) -> Option<CheckpointRecord> {
		let purpose = CheckpointPurpose::Step;
		match self.scratch.checkpoint(outside, auth, step, purpose).await {
			Ok(copy) => Some(copy),
			Err(error) => {
				tracing::warn!(run_id = %auth.run_id, step, %error, "the Scratch Space was not saved");
				self.unsaved(outside, auth, error.kind(), purpose, false)
					.await;
				None
			}
		}
	}

	/// Only retry at a boundary where no further command can start. Keep the
	/// previous committed copy on failure. Do not replay the tool itself.
	async fn release_copy(
		&self,
		outside: &mut OutsideTx,
		auth: RunAuthority,
		step: u64,
	) -> Option<CheckpointRecord> {
		let purpose = CheckpointPurpose::Release;
		let began = Instant::now();
		let mut delay = Duration::from_secs(1);
		let mut known = None;
		loop {
			let budget = if self.checkpoint_retry.is_zero() {
				Duration::from_secs(300)
			} else {
				self.checkpoint_retry
					.saturating_sub(began.elapsed())
					.min(Duration::from_secs(300))
			};
			let error = match outside
				.deadline(budget)
				.run(self.scratch.checkpoint(outside, auth, step, purpose))
				.await
			{
				Ok(Ok(copy)) => return Some(copy),
				Ok(Err(error)) => error,
				Err(_) => SaveError::Refused(SaveFailureKind::Storage),
			};
			let remaining = self.checkpoint_retry.saturating_sub(began.elapsed());
			let expired = !error.is_transient() || remaining <= delay;
			let kind = error.kind();
			// Monitoring shows what is unsaved while the save is still tried.
			if expired || known.as_ref() != Some(&kind) {
				tracing::warn!(run_id = %auth.run_id, step, %error, expired, "the Scratch Space was not saved");
				self.unsaved(outside, auth, kind.clone(), purpose, expired)
					.await;
			}
			if expired {
				return None;
			}
			known = Some(kind);
			tokio::time::sleep(delay).await;
			delay = (delay * 2).min(Duration::from_secs(30));
		}
	}

	/// Record that changes are in no checkpoint. The work goes on without that record if need be.
	async fn unsaved(
		&self,
		outside: &mut OutsideTx,
		auth: RunAuthority,
		kind: SaveFailureKind,
		purpose: CheckpointPurpose,
		expired: bool,
	) {
		let recorded = self
			.repository
			.transact_task(
				outside,
				auth.workspace_id,
				auth.task_id,
				move |state, now| {
					state.checkpoint_failed(auth, kind.clone(), purpose, expired, now)
				},
			)
			.await;
		if let Err(error) = recorded {
			tracing::warn!(run_id = %auth.run_id, %error, "could not record unsaved Scratch files");
		}
	}

	/// Save the Scratch Space through the last step while the Run goes on. `false` if that failed.
	async fn save(&self, outside: &mut OutsideTx, auth: RunAuthority, step: u64) -> Result<bool> {
		let Some(copy) = self.copy(outside, auth, step).await else {
			return Ok(false);
		};
		self.repository
			.transact_task(
				outside,
				auth.workspace_id,
				auth.task_id,
				move |state, now| state.commit_checkpoint(auth, copy.clone(), now),
			)
			.await?;
		Ok(true)
	}

	/// Give the Slot back between two steps, even if the bounded retry window elapsed.
	async fn yield_slot(
		&self,
		outside: &mut OutsideTx,
		auth: RunAuthority,
		last: Completed,
	) -> Result<()> {
		let copy = if last.is_saved {
			None
		} else {
			self.release_copy(outside, auth, last.step).await
		};
		self.repository
			.transact_task(
				outside,
				auth.workspace_id,
				auth.task_id,
				move |state, now| {
					if let Some(copy) = &copy {
						state.commit_checkpoint(auth, copy.clone(), now)?;
					}
					state.leave(auth, Leave::Yield, now)
				},
			)
			.await
	}
}
