//! Write each call down before dispatch. Settle under the original attempt even when a
//! different generation owns the Run by the time the response arrives.
//!
//! A model call changes no file, and [`Worker::work`] has saved the Scratch Space through the last step
//! before it. So the Run can be let go of here to wait without another copy.
use super::*;
use crate::{agent::RETRIES, dispatch};
use aidash_application::model_calls::{self, PlanRetry};
use aidash_domain::{
	RunKind, TaskRun, budgets::ReservationState, ids::AttemptId, provider::usage::UsageOutcome,
};
use uuid::Uuid;

impl<R: WorkspaceRepository + 'static> Worker<R> {
	pub(super) async fn infer(
		&self,
		outside: &mut OutsideTx,
		auth: RunAuthority,
		run: TaskRun,
	) -> Result<Action> {
		let mut retry = PlanRetry::default();
		let mut refusals = 0;
		loop {
			let id: AttemptId = Uuid::new_v4().into();
			let binding = match self.runtime.bind(outside, &run, id).await {
				Ok(binding) => binding,
				Err(error) => {
					self.hold(outside, auth, error, None).await?;
					return Ok(Action::Released);
				}
			};
			if let Err(error) = binding.provider.admit(outside, &mut retry).await {
				// Learning can always wait, whatever keeps the provider from answering.
				let retry = (run.role_kind == RunKind::Dreaming).then_some(RETRY);
				self.hold(outside, auth, error, retry).await?;
				return Ok(Action::Released);
			}
			let request = self
				.repository
				.transact(outside, auth.workspace_id, |state, now| {
					Progress::prepare(state, auth, &binding, id, now)
				})
				.await;
			let request = match request {
				Err(error) if dispatch::is_out_of_calls(&error) => {
					self.repository
						.transact(outside, auth.workspace_id, move |state, now| {
							state.leave(auth, Leave::Failed, now)
						})
						.await?;
					return Ok(Action::Released);
				}
				Err(error) => {
					// The Model may have been turned off since the binding was read.
					self.hold(outside, auth, error, None).await?;
					return Ok(Action::Released);
				}
				Ok(request) => request,
			};

			let response = binding
				.provider
				.infer_attempt(outside, request, binding.progress.as_ref(), &mut retry)
				.await;
			let usage = model_calls::usage(&response);

			let refreshed = retry.take().is_some();
			let is_too_large = response
				.as_ref()
				.is_err_and(|error| error.input_rejection().is_some());
			let repeat = self
				.repository
				.transact(outside, auth.workspace_id, move |state, now| {
					let rejected = matches!(usage, UsageOutcome::Rejected { .. });
					dispatch::settle(state, id, usage, now)?;
					// A stale response has paid its own bill. Returning the fencing
					// error inside Ok commits that receipt without accepting work.
					if let Err(error) = state.admit(auth, now) {
						return Ok(Err(error));
					}
					match response {
						Ok(reply) => {
							let step = Progress::answer(state, auth, id, reply, now)?;
							Ok(Ok(Some(Action::Progress(step))))
						}
						Err(_) if refreshed && rejected => {
							Progress::retry(state, auth, id)?;
							Ok(Ok(None))
						}
						Err(error) => {
							let is_paid = state.reservations.get(&id).is_some_and(|reservation| {
								reservation.state == ReservationState::Completed
							});
							if !is_paid
								&& is_too_large && refusals < RETRIES
								&& Progress::retry_smaller(state, auth, id, refusals)?
							{
								return Ok(Ok(None));
							}
							// Nothing answers a lost call later, so the Run asks again
							// while this attempt stays open for a late receipt.
							Progress::retry(state, auth, id)?;
							if is_paid || is_too_large {
								// The same conversation would be refused again, or
								// paid for again without an answer.
								state.leave(auth, Leave::Failed, now)?;
							} else if !state.wait_model_unbound(auth, now)? {
								let delay = passes_in(&error, now).unwrap_or(RETRY);
								state.wait_model_retry(auth, delay, now)?;
							}
							Ok(Ok(Some(Action::Released)))
						}
					}
				})
				.await??;
			if let Some(action) = repeat {
				return Ok(action);
			}
			refusals += usize::from(is_too_large);
		}
	}
}
