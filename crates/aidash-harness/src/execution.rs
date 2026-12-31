//! A Slot takes a Ready Run or recovers an expired lease. A graceful drain
//! closes admission, then yields at a durable boundary. An interrupt cancels
//! the active operation immediately, without waiting for another model turn.
pub mod terminal;
pub mod timings;

use crate::{
	Runtime,
	agent::{Action, Progress},
	coordination,
	recovery::{self, ScratchStorage},
};
use aidash_application::{
	Error, OutsideTx, Result, ports::WorkspaceRepository, recovery::ProviderAdmissionWait,
	task_group::spawn_isolated_root,
};
use aidash_domain::{
	RunAuthority, RunPhase, ScratchSpace,
	notice::Interrupt,
	task::{Leave, Stall},
};
use chrono::{DateTime, Utc};
use std::{num::NonZeroU16, sync::Arc, time::Duration};
use tokio::{sync::watch, time::Instant};

mod external;
mod inference;

/// A wakeup carries no content or authority. A closed receiver falls back to polling.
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
			repository,
			runtime,
			scratch,
			settings,
			lease,
			drain,
		})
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
	/// Help admission and lease acquisition occur in the same transaction.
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
				// In-memory repositories may supply a complete Workspace.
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
			recovery::reclaim(
				outside,
				&*self.repository,
				&*self.scratch,
				auth.workspace_id,
				auth.task_id,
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
		let mut step = spawn_isolated_root(outside, move |child| {
			Box::pin(
				async move { timings::with_lease(elapsed, worker.drive(child, auth, news)).await },
			)
		});
		let mut listening = true;
		// A missed enforcement signal must also stop a long-running tool or
		// an ACP job that cannot be interrupted for ordinary Run news.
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
					let heartbeat = self.repository.heartbeat_run(outside,auth,self.lease).await;
					match heartbeat {
						Ok(Stall::None|Stall::Warn) => {}
						Ok(Stall::Reclaim) => {
							step.abort_and_join().await;
							break Ok(())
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
		recovery::restore(outside, &*self.repository, &*self.scratch, auth).await?;
		for offset in 0..self.settings.steps_per_slot.get() {
			if *self.drain.borrow() {
				break;
			}
			let step = starting_step.saturating_add(u64::from(offset));
			let result =
				timings::record(RunPhase::Running, step, self.advance(outside, auth, news)).await;
			match result {
				Ok(Action::Progress) => {}
				Ok(Action::Released) => return Ok(()),
				Ok(Action::Infer(_) | Action::Invoke { .. }) => {
					return Err(Error::Internal("unfinished step".into()));
				}
				Err(error) => return Err(error),
			}
		}
		self.checkpoint(outside, auth).await
	}

	async fn advance(
		&self,
		outside: &mut OutsideTx,
		auth: RunAuthority,
		news: &mut watch::Receiver<u64>,
	) -> Result<Action> {
		let action = {
			let _context = timings::context();
			let free_slots = self.runtime.free_slots();
			self.repository
				.transact_task(
					outside,
					auth.workspace_id,
					auth.task_id,
					move |state, now| {
						if Progress::needs_workspace(state, auth)? {
							return Ok(None);
						}
						Progress::next(state, auth, free_slots, now).map(Some)
					},
				)
				.await
		};
		let action = match action {
			Ok(None) => {
				self.repository
					.transact(outside, auth.workspace_id, |state, now| {
						Progress::next(state, auth, self.runtime.free_slots(), now)
					})
					.await
			}
			Ok(Some(action)) => Ok(action),
			Err(error) => Err(error),
		};
		match action {
			Ok(Action::Infer(run)) => timings::model(self.infer(outside, auth, *run, news)).await,
			Ok(Action::Invoke {
				invocation,
				recovering,
			}) => {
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
				self.repository
					.transact_task(
						outside,
						auth.workspace_id,
						auth.task_id,
						move |state, now| Progress::tool(state, auth, id, outcome, now),
					)
					.await
			}
			Err(error) => {
				let refusal = coordination::refused(error)?;
				self.repository
					.transact_task(
						outside,
						auth.workspace_id,
						auth.task_id,
						move |state, now| Progress::reject(state, auth, refusal, now),
					)
					.await
			}
			Ok(Action::Released) => {
				timings::outcome("released");
				Ok(Action::Released)
			}
			other => other,
		}
	}

	async fn checkpoint(&self, outside: &mut OutsideTx, auth: RunAuthority) -> Result<()> {
		let steps = self
			.repository
			.transact_task(
				outside,
				auth.workspace_id,
				auth.task_id,
				move |state, now| {
					state.admit(auth, now)?;
					Ok(Progress::load(state, auth)?.steps)
				},
			)
			.await?;
		let copy = self.scratch.checkpoint(outside, auth, steps).await?;
		self.repository
			.transact_task(
				outside,
				auth.workspace_id,
				auth.task_id,
				move |state, now| {
					state.admit(auth, now)?;
					let run = state
						.task_mut(auth.task_id)?
						.runs
						.get_mut(&auth.run_id)
						.ok_or_else(|| Error::NotFound("Run".into()))?;
					run.checkpoint_scratch(&auth, copy.id, steps, &copy.sha256, now)?;
					state.leave(auth, Leave::Yield, now)
				},
			)
			.await
	}
}
