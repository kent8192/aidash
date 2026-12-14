//! Provider admission and Stint accounting for auxiliary requests in a Run.
use super::*;
use aidash_domain::{
	harness_contract::HarnessContract,
	model_call::{Dispatch, Outcome, Purpose},
	provider::ModelRequest,
	registry::EntityRef,
};

pub(super) struct Call<'a> {
	pub reference: &'a EntityRef,
	pub config: ModelConfig,
	pub request: ModelRequest,
	pub purpose: Purpose,
	pub harness_contract: HarnessContract,
	pub retry_key: Option<String>,
}

impl Executor<'_> {
	pub(super) async fn infer_auxiliary<T: Send>(
		&self,
		run: &Run,
		token: Uuid,
		visibility: &mut dyn ExecutionVisibility,
		call: Call<'_>,
		parse: impl FnOnce(&str) -> Option<T> + Send,
		invalid: &str,
	) -> Result<(T, Option<i64>)> {
		let guard = self.environment.authority();
		let store = self.environment.store();
		let Call {
			reference,
			config,
			request,
			purpose,
			harness_contract,
			retry_key,
		} = call;
		let provider = self.environment.provider(config.clone())?;
		if let Some(guard) = guard {
			guard.inference().await?;
		}
		let attempt = Uuid::new_v4();
		let mut dispatch = Dispatch::new(purpose, &request)?;
		if let Some(key) = retry_key {
			dispatch = dispatch.with_retry_key(&key);
		}
		let reservation = match guard {
			Some(guard) => guard.admit_inference(attempt, &request).await?,
			None => None,
		};
		let (admitted, reservation) =
			admit_with_reservation(provider.as_ref(), reservation).await?;
		let dispatched = store
			.record_usage_dispatch(
				run,
				token,
				&UsageDispatch {
					attempt,
					lease: token,
					response_epoch: match &run.state {
						RunState::Thinking(_) => response_epoch(run.revision, run.step),
						state => state.tool()?.response_epoch,
					},
					model_id: reference.id.clone(),
					model_version: reference.version.clone(),
					projection_version: request.context.projection_version().number(),
					harness_contract: harness_contract.number(),
					upstream_model: config.model_id,
					purpose: UsagePurpose::Auxiliary,
					model_call: Some(dispatch),
					requested_route: config
						.provider_route
						.as_ref()
						.map(|route| route.tag.clone()),
					estimate: request.request_estimate(),
					shadow_estimates: Vec::new(),
					calibration_sample: false,
					cache_identity: None,
				},
			)
			.await;
		if let Err(error) = dispatched {
			release_pre_dispatch(admitted, reservation).await?;
			return Err(error);
		}
		if let Some(guard) = guard
			&& let Err(error) = guard.suspend().await
		{
			release_pre_dispatch(admitted, reservation).await?;
			return Err(error);
		}
		if let Err(error) = visibility.suspend().await {
			release_pre_dispatch(admitted, reservation).await?;
			return Err(error);
		}
		let recheck = async {
			match guard {
				Some(guard) => wait_for_inference_refusal(guard).await,
				None => std::future::pending().await,
			}
		};
		let result = tokio::select! {
			biased;
			interrupted = self.environment.wait_for_inference_interruption(run.id, run.included_input_seq()) => {
				interrupted.and(Err(Error::TransactionPending))
			}
			error = recheck => Err(error),
			result = admitted.infer(request, &aidash_application::ports::NoProgress) => result,
		};
		if let Some(guard) = guard {
			let suspended = guard.suspend().await;
			if let Err(error) = suspended {
				visibility.resume().await?;
				return Err(error);
			}
		}
		let parsed = result
			.as_ref()
			.ok()
			.filter(|response| response.tool_calls.is_empty())
			.and_then(|response| parse(&response.text));
		let outcome = if result.is_ok() && parsed.is_none() {
			Outcome::Failed
		} else {
			aidash_application::model_calls::outcome(&result)
		};
		let recorded = store
			.complete_model_call(run, attempt, &usage_outcome(&result), outcome)
			.await;
		let resumed = visibility.resume().await;
		if let Some(reservation) = reservation
			&& let Some(response) = settled_usage(&result)
		{
			reservation.settle(response).await?;
		}
		resumed?;
		recorded?;
		if let Some(guard) = guard {
			guard.resume().await?;
		}
		let response = result.map_err(Error::settled)?;
		let output = parsed.ok_or_else(|| Error::Invalid(invalid.into()))?;
		Ok((output, response.reported.cost.map(|cost| cost.nanocredits)))
	}
}
