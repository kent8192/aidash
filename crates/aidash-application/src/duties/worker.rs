//! Script execution and event transitions never share a transaction.
use super::*;
use crate::{
	OutsideTx,
	ports::WorkspaceRepository,
	script_tools::{self, ScriptOutcome, ScriptRepository, ScriptRunner},
};
use aidash_domain::WorkspaceId;

pub struct DutyWorker<'a, R> {
	pub repository: &'a R,
	pub scripts: &'a dyn ScriptRepository,
	pub runner: &'a dyn ScriptRunner,
}

impl<R: WorkspaceRepository> DutyWorker<'_, R> {
	pub async fn poll(
		&self,
		outside: &mut OutsideTx,
		workspace: WorkspaceId,
		id: DutyId,
		read: ExactCall,
		effect: CallEffect,
	) -> Result<PollSettlement> {
		let poll = self
			.repository
			.transact(outside, workspace, move |state, now| {
				state.prepare_poll(id, read, effect, now)
			})
			.await?;
		let receipt = script_tools::invoke(outside, self.scripts, self.runner, &poll.call).await?;
		let output = match receipt {
			ScriptOutcome::Ended(receipt) if receipt.ok => receipt.output.unwrap_or_default(),
			_ => Value::Null,
		};
		self.repository
			.transact(outside, workspace, move |state, now| {
				state.settle_poll(&poll, output, now)
			})
			.await
	}

	pub async fn deliver(
		&self,
		outside: &mut OutsideTx,
		workspace: WorkspaceId,
		id: DutyId,
		agents: &[AgentRef],
	) -> Result<Delivery> {
		let delivery = self
			.repository
			.transact(outside, workspace, |state, now| {
				state.deliver_duty(id, agents, None, now)
			})
			.await?;
		let Delivery::Filter(filter) = delivery else {
			return Ok(delivery);
		};
		let call = self
			.repository
			.read_workspace(outside, workspace, |state, _| {
				state.filter_call(id, &filter)
			})
			.await?;
		let receipt = script_tools::invoke(outside, self.scripts, self.runner, &call).await?;
		if let ScriptOutcome::Ended(receipt) = receipt
			&& receipt.ok
			&& let Some(value @ Value::Bool(_)) = receipt.output
		{
			let decision = filter.result(value)?;
			return self
				.repository
				.transact(outside, workspace, move |state, now| {
					state.deliver_duty(id, agents, Some(decision), now)
				})
				.await;
		}
		// A malformed or failed filter must never approve work or block the queue.
		self.repository
			.transact(outside, workspace, move |state, now| {
				if state.filter_call(id, &filter)? != call {
					return Err(Error::Conflict("stale filter result".into()));
				}
				let event = state
					.duties
					.events
					.iter_mut()
					.find(|e| {
						e.duty_id == id && e.external_event_key == filter.input.external_event_key
					})
					.ok_or_else(|| Error::NotFound("Duty event".into()))?;
				event.end(
					EventOutcome::Failed,
					"Duty filter did not return a boolean".into(),
					now,
				)?;
				Ok(Delivery::Idle)
			})
			.await
	}
}
