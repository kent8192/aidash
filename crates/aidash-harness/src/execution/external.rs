//! The turns of an External Agent. Its Worker starts one job after the other and holds the lease
//! meanwhile. What the Agent does arrives at the API process ([`acp`]).
use super::*;
use crate::acp;

impl<R: WorkspaceRepository + 'static> Worker<R> {
	pub(super) async fn converse(&self, outside: &mut OutsideTx, auth: RunAuthority) -> Result<()> {
		for step in 0..self.settings.steps_per_slot.get() {
			if *self.drain.borrow() {
				break;
			}
			let turn = self.take_turn(outside, auth);
			if !timings::record(RunPhase::Running, step.into(), turn).await? {
				return Ok(());
			}
		}
		self.repository
			.transact(outside, auth.workspace_id, move |state, now| {
				state.leave(auth, Leave::Yield, now)
			})
			.await
	}

	/// Returns whether the Run goes on with another turn.
	async fn take_turn(&self, outside: &mut OutsideTx, auth: RunAuthority) -> Result<bool> {
		// An earlier Worker may have left a turn behind whose end nobody has acted on.
		if !acp::settle(outside, &*self.repository, auth).await? {
			return Ok(false);
		}
		let Some(turn) = acp::open(outside, &*self.repository, auth).await? else {
			return Ok(false);
		};
		let operation = turn.operation;
		let sent = timings::model(self.runtime.take_turn(outside, turn)).await;
		acp::returned(outside, &*self.repository, auth, operation, sent.is_ok()).await?;
		if let Err(error) = sent {
			self.hold(outside, auth, error, None).await?;
			return Ok(false);
		}
		acp::settle(outside, &*self.repository, auth).await
	}
}
