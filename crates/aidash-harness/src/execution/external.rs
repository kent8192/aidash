//! The turns of an External Agent. Its Worker starts one job after the other and holds the lease
//! meanwhile. What the Agent does arrives at the API process ([`acp`]).
use super::*;
use crate::acp;

impl<R: WorkspaceRepository + 'static> Worker<R> {
	pub(super) async fn converse(
		&self,
		outside: &mut OutsideTx,
		auth: RunAuthority,
		news: &mut watch::Receiver<u64>,
	) -> Result<()> {
		for step in 0..self.settings.steps_per_slot.get() {
			if *self.drain.borrow() {
				break;
			}
			let turn = self.take_turn(outside, auth, news);
			if !timings::record(RunPhase::Running, step.into(), turn).await? {
				return Ok(());
			}
		}
		self.repository
			.transact_task(
				outside,
				auth.workspace_id,
				auth.task_id,
				move |state, now| state.leave(auth, Leave::Yield, now),
			)
			.await
	}

	/// Returns whether the Run goes on with another turn.
	async fn take_turn(
		&self,
		outside: &mut OutsideTx,
		auth: RunAuthority,
		news: &mut watch::Receiver<u64>,
	) -> Result<bool> {
		loop {
			// A previous Worker may have left a turn whose end nobody acted on.
			if !acp::settle(outside, &*self.repository, auth).await? {
				return Ok(false);
			}
			let Some(turn) = acp::open(outside, &*self.repository, auth).await? else {
				return Ok(false);
			};
			let operation = turn.operation;
			let sent = timings::model(self.run_job(outside, turn, news)).await;
			acp::returned(outside, &*self.repository, auth, operation, sent.is_ok()).await?;
			match sent {
				// A cancelled inference has not spent a step. Recheck the lease
				// and Task before reopening even when the quantum was one step.
				Ok(true) if !*self.drain.borrow() => continue,
				Ok(_) => return acp::settle(outside, &*self.repository, auth).await,
				Err(error) => {
					self.hold(outside, auth, error, None).await?;
					return Ok(false);
				}
			}
		}
	}

	/// True if we asked this job to relinquish safe inference for a Notice.
	async fn run_job(
		&self,
		outside: &mut OutsideTx,
		turn: acp::Turn,
		news: &mut watch::Receiver<u64>,
	) -> Result<bool> {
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
				done = job.wait() => return done.value.map(|()| false),
				signalled = wait_for_news(news), if participant => {
					let confirmed = self.runtime.safe_to_cancel_turn(auth, operation);
					let intent = acp::urgent_cancellation(outside, &*self.repository, auth, operation, confirmed, signalled).await;
					let intent = match intent {
						Ok(Some(intent)) => intent,
						Ok(None) => continue,
						Err(error) => {
							// A failed recheck cannot justify dropping a potentially writing job.
							tracing::warn!(%error, %operation, "could not check ACP Run news");
							continue;
						}
					};
					match self.runtime.cancel_turn(outside, auth, intent).await {
						Ok(true) => return job.join().await.value.map(|()| true),
						Ok(false) => {}
						Err(error) => tracing::warn!(%error, %operation, "could not request graceful cancellation"),
					}
					job.abort_and_join().await;
					return Ok(true);
				}
			}
		}
	}
}
