//! The turns of an External Agent. Its Worker starts one job after the other inside the Run's
//! shared Execution Pod and holds the lease meanwhile. What the Agent does arrives at the API
//! process ([`acp`]).
use super::*;
use crate::acp;
use aidash_domain::ForbiddenReason;

enum JobOutcome {
	Completed,
	CancelledForNotice,
	/// Urgent cancellation could not be confirmed on the Execution Pod; close as Lost
	/// (never Unsent), suspend the Pod, checkpoint, and yield to the next generation
	/// before any new turn can start (ADR 0295 H3/H4).
	UnconfirmedStop(Error),
}

impl<R: WorkspaceRepository + 'static> Worker<R> {
	pub(super) async fn converse(
		&self,
		outside: &mut OutsideTx,
		auth: RunAuthority,
		news: &mut watch::Receiver<u64>,
	) -> Result<()> {
		recovery::restore(
			outside,
			&*self.repository,
			&*self.scratch,
			&*self.pods,
			auth,
			self.checkpoint_quota,
		)
		.await?;
		for step in 0..self.settings.steps_per_slot.get() {
			if *self.drain.borrow() {
				break;
			}
			let turn = self.take_turn(outside, auth, news);
			if !timings::record(RunPhase::Running, step.into(), turn).await? {
				return Ok(());
			}
		}
		let step = self.current_acp_step(outside, auth).await?;
		self.let_go(outside, auth, step, false, PodLeave::Idle)
			.await
	}

	async fn current_acp_step(&self, outside: &mut OutsideTx, auth: RunAuthority) -> Result<u64> {
		self.repository
			.read_task(outside, auth.workspace_id, auth.task_id, move |state, _| {
				acp::checkpoint_turns(state, auth)
			})
			.await
	}

	/// Suspend the Execution Pod and capture a release checkpoint with bounded retries.
	async fn suspend_and_release_copy(
		&self,
		outside: &mut OutsideTx,
		auth: RunAuthority,
	) -> Result<(Option<aidash_domain::CheckpointRecord>, PodLeave)> {
		self.pods.suspend(outside, auth).await?;
		let mounted = self.scratch.is_mounted(outside, auth).await?;
		let copy = if mounted {
			let step = self.current_acp_step(outside, auth).await?;
			self.release_copy(outside, auth, step).await
		} else {
			None
		};
		let leave_how = if !mounted || copy.is_some() {
			PodLeave::Idle
		} else {
			PodLeave::Release(PodReason::SaveFailed)
		};
		Ok((copy, leave_how))
	}

	/// Settle the last turn. When the Run enters a non-terminal wait, suspend the Execution Pod,
	/// take a release checkpoint with bounded retries, and commit both atomically with `PodLeave`.
	async fn settle_turn(&self, outside: &mut OutsideTx, auth: RunAuthority) -> Result<bool> {
		match acp::settle_if_no_wait(outside, &*self.repository, auth).await? {
			acp::SettleOutcome::Continue => Ok(true),
			acp::SettleOutcome::Ended => Ok(false),
			acp::SettleOutcome::NeedsSave => {
				let (copy, leave_how) = self.suspend_and_release_copy(outside, auth).await?;
				let ended = acp::commit_wait_with_checkpoint(
					outside,
					&*self.repository,
					auth,
					copy,
					leave_how,
					self.checkpoint_quota,
				)
				.await?;
				if !ended {
					self.pods.leave(outside, auth, leave_how).await?;
				}
				Ok(false)
			}
		}
	}

	/// Returns whether the Run goes on with another turn.
	async fn take_turn(
		&self,
		outside: &mut OutsideTx,
		auth: RunAuthority,
		news: &mut watch::Receiver<u64>,
	) -> Result<bool> {
		loop {
			if !self.settle_turn(outside, auth).await? {
				return Ok(false);
			}
			let turn = match acp::open_if_ready(outside, &*self.repository, auth).await {
				Ok(acp::OpenOutcome::Turn(turn)) => *turn,
				Ok(acp::OpenOutcome::Ended) => return Ok(false),
				Ok(acp::OpenOutcome::NeedsLeave) => {
					let (copy, leave_how) = self.suspend_and_release_copy(outside, auth).await?;
					let ended = acp::commit_open_leave(
						outside,
						&*self.repository,
						auth,
						copy,
						leave_how,
						self.checkpoint_quota,
					)
					.await?;
					if !ended {
						self.pods.leave(outside, auth, leave_how).await?;
					}
					return Ok(false);
				}
				Err(Error::ForbiddenBecause(ForbiddenReason::CredentialsNotIsolated)) => {
					acp::fail_not_isolated(outside, &*self.repository, auth).await?;
					return Ok(false);
				}
				Err(error) => return Err(error),
			};
			let operation = turn.operation;
			let sent = timings::model(self.run_job(outside, turn, news)).await;
			acp::returned(outside, &*self.repository, auth, operation, sent.is_ok()).await?;
			match sent {
				Ok(JobOutcome::CancelledForNotice) if !*self.drain.borrow() => {
					let step = self.current_acp_step(outside, auth).await?;
					self.save(outside, auth, step).await?;
					continue;
				}
				Ok(JobOutcome::Completed | JobOutcome::CancelledForNotice) => {
					let continues = self.settle_turn(outside, auth).await?;
					if continues {
						let step = self.current_acp_step(outside, auth).await?;
						self.save(outside, auth, step).await?;
					}
					return Ok(continues);
				}
				Ok(JobOutcome::UnconfirmedStop(error)) => {
					self.hold(
						outside,
						auth,
						error,
						Some(chrono::Duration::seconds(1)),
						PreSave::None,
					)
					.await?;
					return Ok(false);
				}
				Err(error) => {
					self.hold(outside, auth, error, None, PreSave::None).await?;
					return Ok(false);
				}
			}
		}
	}

	async fn run_job(
		&self,
		outside: &mut OutsideTx,
		turn: acp::Turn,
		news: &mut watch::Receiver<u64>,
	) -> Result<JobOutcome> {
		let auth = turn.authority;
		let operation = turn.operation;
		let participant = turn.role == aidash_domain::RunKind::Participant;
		let runtime = self.runtime.clone();
		let mut job = spawn_isolated_root(outside, move |child| {
			Box::pin(async move { runtime.take_turn(child, turn).await })
		});
		loop {
			tokio::select! {
				biased;
				done = job.wait() => return done.value.map(|()| JobOutcome::Completed),
				signalled = wait_for_news(news), if participant => {
					let confirmed = self.runtime.safe_to_cancel_turn(auth, operation);
					let intent = acp::urgent_cancellation(outside, &*self.repository, auth, operation, confirmed, signalled).await;
					let intent = match intent {
						Ok(Some(intent)) => intent,
						Ok(None) => continue,
						Err(error) => {
							tracing::warn!(%error, %operation, "could not check ACP Run news");
							continue;
						}
					};
					match self.runtime.cancel_turn(outside, auth, intent).await {
						Ok(true) => match job.join().await.value {
							Ok(()) => return Ok(JobOutcome::CancelledForNotice),
							Err(error) => return Ok(JobOutcome::UnconfirmedStop(error)),
						},
						Ok(false) => {
							job.abort_and_join().await;
							return Ok(JobOutcome::UnconfirmedStop(Error::Unavailable(
								"ACP turn cancellation could not be confirmed on the Execution Pod"
									.into(),
							)));
						}
						Err(error) => {
							tracing::warn!(%error, %operation, "could not confirm graceful ACP cancellation");
							job.abort_and_join().await;
							return Ok(JobOutcome::UnconfirmedStop(error));
						}
					}
				}
			}
		}
	}
}
