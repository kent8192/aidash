//! A Slot takes a Ready Run or recovers an expired lease. A graceful drain
//! closes admission, then yields at a durable boundary. An interrupt cancels
//! the active operation immediately, without waiting for another model turn.
pub mod terminal;
pub mod timings;

use crate::{
	Runtime,
	agent::{Action, Progress},
	recovery::{self, ScratchStorage},
};
use aidash_application::{
	Error, OutsideTx, Result, ports::WorkspaceRepository, task_group::spawn_isolated_root,
};
use aidash_domain::{
	RunAuthority, RunPhase, ScratchSpace,
	notice::Interrupt,
	task::{Leave, Stall},
};
use std::{num::NonZeroU16, sync::Arc, time::Duration};
use tokio::{sync::watch, time::Instant};

mod inference;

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
		mut interrupt: watch::Receiver<Option<Interrupt>>,
	) -> Result<Option<RunPhase>> {
		if *self.drain.borrow() {
			return Ok(None);
		}
		let start = Instant::now();
		let auth = self
			.repository
			.transact(outside, space.workspace_id, |state, now| {
				if *self.drain.borrow() {
					return Ok(None);
				}
				state
					.acquire(
						space.task_id,
						space.run_id,
						&self.settings.worker_id,
						self.lease,
						now,
					)
					.map(Some)
			})
			.await?;
		let Some(auth) = auth else { return Ok(None) };
		self.execute_held(outside, auth, start, &mut interrupt)
			.await
			.map(Some)
	}

	/// Serve one Slot without requiring an already materialized Run id.
	/// Help admission and lease acquisition occur in the same transaction.
	pub async fn execute_next(
		self: &Arc<Self>,
		outside: &mut OutsideTx,
		workspace: aidash_domain::WorkspaceId,
		mut interrupt: watch::Receiver<Option<Interrupt>>,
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
			.execute_held(outside, auth, start, &mut interrupt)
			.await?;
		Ok(Some((auth, phase)))
	}

	async fn execute_held(
		self: &Arc<Self>,
		outside: &mut OutsideTx,
		auth: RunAuthority,
		start: Instant,
		interrupt: &mut watch::Receiver<Option<Interrupt>>,
	) -> Result<RunPhase> {
		let cause = *interrupt.borrow_and_update();
		let result = if let Some(reason) = cause {
			self.repository
				.transact(outside, auth.workspace_id, move |state, now| {
					state.interrupt(auth, reason, now)
				})
				.await
		} else {
			self.supervise(outside, auth, start.elapsed(), interrupt)
				.await
		};
		let phase = self
			.repository
			.transact(outside, auth.workspace_id, move |state, _| {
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

	async fn supervise(
		self: &Arc<Self>,
		outside: &mut OutsideTx,
		auth: RunAuthority,
		elapsed: Duration,
		interrupt: &mut watch::Receiver<Option<Interrupt>>,
	) -> Result<()> {
		let worker = self.clone();
		let mut step = spawn_isolated_root(outside, move |child| {
			Box::pin(async move { timings::with_lease(elapsed, worker.drive(child, auth)).await })
		});
		let mut listening = true;
		let mut tick = tokio::time::interval_at(
			Instant::now() + self.settings.lease / 3,
			self.settings.lease / 3,
		);
		tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
		loop {
			tokio::select! {
				biased;
				changed = interrupt.changed(), if listening => {
					listening = changed.is_ok();
					let cause = *interrupt.borrow_and_update();
					if let Some(reason)=cause {
						step.abort_and_join().await;
						break self.repository.transact(outside,auth.workspace_id,move |state,now|{
							state.interrupt(auth,reason,now)
						}).await;
					}
				}
				done = step.wait() => break done.value,
				_ = tick.tick() => {
					let heartbeat = self.repository.transact(outside,auth.workspace_id,|state,now| {
						state.heartbeat(auth,self.lease,now)
					}).await;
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

	async fn drive(&self, outside: &mut OutsideTx, auth: RunAuthority) -> Result<()> {
		let starting_step = self
			.repository
			.transact(outside, auth.workspace_id, move |state, now| {
				state.admit(auth, now)?;
				Progress::recover(state, auth, now)
			})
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
				timings::record(RunPhase::Running, step, self.advance(outside, auth)).await;
			match result {
				Ok(Action::Progress) => {}
				Ok(Action::Released) => return Ok(()),
				Ok(Action::Infer(_) | Action::Invoke { .. }) => {
					return Err(Error::Internal("unfinished step".into()));
				}
				Err(Error::BudgetExhausted { .. }) => {
					return self
						.repository
						.transact(outside, auth.workspace_id, move |state, now| {
							state.interrupt(auth, Interrupt::BudgetExhausted, now)
						})
						.await;
				}
				Err(error) => return Err(error),
			}
		}
		self.checkpoint(outside, auth).await
	}

	async fn advance(&self, outside: &mut OutsideTx, auth: RunAuthority) -> Result<Action> {
		let action = {
			let _context = timings::context();
			let free_slots = self.runtime.free_slots();
			self.repository
				.transact(outside, auth.workspace_id, move |state, now| {
					Progress::next(state, auth, free_slots, now)
				})
				.await
		};
		match action {
			Ok(Action::Infer(run)) => timings::model(self.infer(outside, auth, *run)).await,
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
					.transact(outside, auth.workspace_id, move |state, now| {
						Progress::tool(state, auth, id, outcome, now)
					})
					.await
			}
			Err(error) => {
				self.repository
					.transact(outside, auth.workspace_id, move |state, now| {
						Progress::reject(state, auth, error, now)
					})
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
			.transact(outside, auth.workspace_id, move |state, now| {
				state.admit(auth, now)?;
				Ok(Progress::load(state, auth)?.steps)
			})
			.await?;
		let copy = self.scratch.checkpoint(outside, auth, steps).await?;
		self.repository
			.transact(outside, auth.workspace_id, move |state, now| {
				state.admit(auth, now)?;
				let run = state
					.task_mut(auth.task_id)?
					.runs
					.get_mut(&auth.run_id)
					.ok_or_else(|| Error::NotFound("Run".into()))?;
				run.checkpoint_scratch(&auth, copy.id, steps, &copy.sha256, now)?;
				state.leave(auth, Leave::Yield, now)
			})
			.await
	}
}
