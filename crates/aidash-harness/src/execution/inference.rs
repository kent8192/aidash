//! Reserve before dispatch. Settle under the original attempt even when a
//! different generation owns the Run by the time the response arrives.
use super::*;
use aidash_application::model_calls::{self, PlanRetry};
use aidash_domain::{
	RunKind, TaskRun, ids::AttemptId, judgment::JudgmentRefusal, provider::usage::UsageOutcome,
	refusal::WorkRefusal, tool::ReceiptRefusal,
};
use uuid::Uuid;

impl<R: WorkspaceRepository + 'static> Worker<R> {
	async fn unavailable(&self, outside: &mut OutsideTx, auth: RunAuthority) -> Result<Action> {
		self.repository
			.transact(outside, auth.workspace_id, move |state, now| {
				state.wait_operation(auth, format!("model:{}", auth.run_id), now)?;
				Ok(Action::Released)
			})
			.await
	}

	pub(super) async fn infer(
		&self,
		outside: &mut OutsideTx,
		auth: RunAuthority,
		run: TaskRun,
	) -> Result<Action> {
		let mut retry = PlanRetry::default();
		loop {
			let id: AttemptId = Uuid::new_v4().into();
			let binding = match self.runtime.bind(outside, &run, id).await {
				Err(Error::ProviderUnbound { .. } | Error::Unavailable(_)) => {
					return self.unavailable(outside, auth).await;
				}
				other => other?,
			};
			if let Err(error) = binding.provider.admit(outside, &mut retry).await {
				if error.provider_dispatch_blocked() || run.role_kind == RunKind::Dreaming {
					return self.unavailable(outside, auth).await;
				}
				return Err(error);
			}
			let request = self
				.repository
				.transact(outside, auth.workspace_id, |state, now| {
					Progress::prepare(state, auth, &binding, id, now)
				})
				.await;
			let request = match request {
				Err(Error::BudgetExhausted { .. }) => {
					let amount = binding.estimate_nanocredits;
					self.repository
						.transact(outside, auth.workspace_id, move |state, now| {
							state.wait_budget(auth, amount, now)
						})
						.await?;
					return Ok(Action::Released);
				}
				Err(Error::ToolRefused(reason))
					if matches!(
						reason.as_ref(),
						ReceiptRefusal::Work(WorkRefusal::Judgment(
							JudgmentRefusal::AllowanceUsed { .. }
						))
					) =>
				{
					self.repository
						.transact(outside, auth.workspace_id, move |state, now| {
							state.leave(auth, Leave::Failed, now)
						})
						.await?;
					return Ok(Action::Released);
				}
				other => other?,
			};

			let response = binding
				.provider
				.infer_attempt(outside, request, binding.progress.as_ref(), &mut retry)
				.await;
			let usage = model_calls::usage(&response);

			let refreshed = retry.take().is_some();
			let repeat = self
				.repository
				.transact(outside, auth.workspace_id, move |state, now| {
					let rejected = matches!(usage, UsageOutcome::Rejected { .. });
					match usage {
						UsageOutcome::Rejected { .. } => {
							state.release_unsent(id, now)?;
						}
						UsageOutcome::Completed(reported) => {
							state.record_usage(id, reported, now)?;
						}
						UsageOutcome::Unknown => state.mark_unknown(id)?,
					}
					// A stale response has paid its own bill. Returning the fencing
					// error inside Ok commits that receipt without accepting work.
					if let Err(error) = state.admit(auth, now) {
						return Ok(Err(error));
					}
					match response {
						Ok(reply) => {
							Progress::answer(state, auth, id, reply, now)?;
							Ok(Ok(Some(Action::Progress)))
						}
						Err(_) if refreshed && rejected => {
							Progress::retry(state, auth, id)?;
							Ok(Ok(None))
						}
						Err(_) if !rejected => {
							if Progress::recover(state, auth, now)?.is_none() {
								return Ok(Ok(Some(Action::Released)));
							}
							state.leave(auth, Leave::Failed, now)?;
							Ok(Ok(Some(Action::Released)))
						}
						Err(_) => {
							state.wait_operation(auth, format!("model:{}", auth.run_id), now)?;
							Ok(Ok(Some(Action::Released)))
						}
					}
				})
				.await??;
			if let Some(action) = repeat {
				return Ok(action);
			}
		}
	}
}
