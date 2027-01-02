//! Classify a provider result independently of later use of the response.
use crate::{Error, Result};
use aidash_domain::{
	context::recovery::Failure,
	model_call::Outcome,
	provider::{ModelRequest, ModelResponse, usage::UsageOutcome},
};

/// A single transport retry within the original call deadline. The request
/// stays in memory and cannot be taken twice. Never log it or serialize it.
#[derive(Default)]
pub struct PlanRetry {
	until: Option<std::time::Instant>,
	request: Option<Box<ModelRequest>>,
	permit: Option<Box<dyn std::any::Any + Send>>,
}

impl PlanRetry {
	pub fn deadline(&self) -> Option<std::time::Instant> {
		self.until
	}

	pub fn refreshed(&mut self, request: ModelRequest, until: std::time::Instant) -> Error {
		if self.until.is_none() {
			self.until = Some(until);
			self.request = Some(Box::new(request));
		}
		Error::ProviderRejected {
			status: 401,
			reason: "plan access token rejected".to_owned(),
		}
	}

	/// Keep what [`crate::ports::ModelProvider::admit`] was granted until the
	/// call takes it. Dropping it unused must give the grant back.
	pub fn hold_permit<T: Send + 'static>(&mut self, permit: T) {
		self.permit = Some(Box::new(permit));
	}

	/// The grant of [`Self::hold_permit`], for the one call it admits.
	pub fn take_permit<T: 'static>(&mut self) -> Option<T> {
		self.permit
			.take()
			.and_then(|permit| permit.downcast().ok())
			.map(|permit| *permit)
	}

	pub fn take(&mut self) -> Option<ModelRequest> {
		self.request.take().map(|request| *request)
	}

	/// Direct adapter probes have no Usage Record to settle between sends.
	pub async fn unmetered(
		outside: &mut crate::OutsideTx,
		provider: &dyn crate::ports::ModelProvider,
		request: ModelRequest,
		progress: &dyn crate::ports::InferenceProgressSink,
	) -> Result<ModelResponse> {
		let mut plan = Self::default();
		let result = provider
			.infer_attempt(outside, request, progress, &mut plan)
			.await;
		match plan.take() {
			Some(request) => {
				provider
					.infer_attempt(outside, request, progress, &mut plan)
					.await
			}
			None => result,
		}
	}
}

/// Keep failing a model call whose tool-call arguments did not parse, for a caller that has
/// no next turn in which the model could correct them. Only a Run step answers such a call
/// as a Rejected Call (#1193).
pub fn require_parsed_arguments(response: ModelResponse) -> Result<ModelResponse> {
	match response
		.tool_calls
		.iter()
		.find_map(|call| call.unparsed_arguments())
	{
		Some(message) => Err(Error::upstream(
			crate::upstream::Service::ModelProvider,
			"parse tool arguments",
			format!("invalid provider tool arguments: {message}"),
		)),
		None => Ok(response),
	}
}

/// Whether the call ended before the provider could do any work for it. Beside
/// the marked errors, these are the kinds that no adapter returns for a
/// provider's reply: they come from this process, its stores or the broker.
/// Every kind is named, so that a new one has to be put on a side.
fn is_undispatched(error: &Error) -> bool {
	use aidash_domain::plan_connections::Failure as Plan;
	match error {
		Error::Port(_) => error.provider_dispatch_blocked(),
		Error::Plan(failure) => matches!(
			failure,
			Plan::Unavailable(_) | Plan::NotConnected | Plan::PersonalTenantOnly
		),
		Error::Domain(_)
		| Error::Invalid(_)
		| Error::Unprocessable(_)
		| Error::Conflict(_)
		| Error::StaleCandidate { .. }
		| Error::NotFound(_)
		| Error::Unavailable(_)
		| Error::Internal(_)
		| Error::TemporaryDatabase(_)
		| Error::ConnectionStoreUnavailable
		| Error::OAuthClientSecretsUnavailable
		| Error::OrchestrationUnavailable
		| Error::ProviderUnbound { .. }
		| Error::ProviderRouteUnavailable { .. }
		| Error::DataProtectionRoute { .. }
		| Error::MediaRouteUnavailable { .. }
		| Error::BrokerUnavailable { .. }
		| Error::BrokerRejected { .. }
		// A refusal of the provider itself is `ProviderRejected`.
		| Error::ForbiddenBecause(_)
		| Error::Unauthorized
		| Error::Refused(_)
		| Error::ToolRefused(_)
		| Error::ScratchAccessDenied(_)
		| Error::IdentityStatusUnavailable
		| Error::IdentityDisabled
		| Error::AccountSuspended { .. }
		| Error::SummaryExhausted(_)
		| Error::ProjectionRetired(_)
		| Error::ExposureRetired(_) => true,
		// The provider answered, or may be at work.
		Error::Upstream(_)
		| Error::InferenceStalled
		| Error::ProviderRejected { .. }
		| Error::ProviderInputTooLarge { .. }
		| Error::BrokerRequestBodyTooLarge
		| Error::ContextOverflow
		| Error::Context(_)
		| Error::TerminalResponse(..)
		// Reading an answer can fail with it too.
		| Error::Json(_)
		// These tell of a request to another service.
		| Error::SemanticUnavailable
		| Error::Connection(_)
		| Error::ToolNotDelivered { .. }
		| Error::ToolServiceStatus { .. }
		| Error::ToolRetry { .. } => false,
	}
}

pub fn outcome(result: &Result<ModelResponse>) -> Outcome {
	match result {
		Ok(_) => Outcome::Accepted,
		Err(error) if is_undispatched(error) || error.provider_throttle().is_some() => {
			Outcome::Refused
		}
		Err(
			Error::ProviderRejected { .. }
			| Error::ProviderInputTooLarge { .. }
			| Error::BrokerRequestBodyTooLarge
			// Raised before the call, or OpenAI's own refusal of it.
			| Error::Plan(_)
			| Error::Context(Failure::Refused)
			| Error::TerminalResponse(Failure::Refused, _),
		) => Outcome::Refused,
		Err(_) => Outcome::Failed,
	}
}

pub fn usage(result: &Result<ModelResponse>) -> UsageOutcome {
	match result {
		Ok(response) => UsageOutcome::Completed(response.reported.clone()),
		Err(error) => match error.terminal_usage() {
			Some(response) => UsageOutcome::Completed(response.reported.clone()),
			None if let Some(class) = error.input_rejection() => UsageOutcome::Rejected {
				class: class.label().into(),
			},
			None if is_undispatched(error) => UsageOutcome::not_dispatched(),
			None if outcome(result) == Outcome::Refused => UsageOutcome::Rejected {
				class: "provider_refused".into(),
			},
			None => UsageOutcome::Unknown,
		},
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn losing_a_workspace_input_before_sending_does_not_dispatch_the_request() {
		let blocked = Err(Error::Port(Box::new(crate::ports::InputWithdrawn)));
		assert_eq!(usage(&blocked), UsageOutcome::not_dispatched());
		assert_eq!(outcome(&blocked), Outcome::Refused);
	}

	#[test]
	fn only_a_wait_before_provider_io_is_a_known_non_dispatch() {
		use crate::recovery::{DependencyWait, ProviderAdmissionWait};

		let now = chrono::Utc::now();
		let wait = DependencyWait {
			outage_id: None,
			probes: true,
			service: "Provider".into(),
			reason: "plan_allowance".into(),
			asked: None,
			started_at: now,
			next_try: now + chrono::Duration::hours(1),
		};
		let sent = Err(Error::Port(Box::new(wait.clone())));
		let held = Err(Error::Port(Box::new(ProviderAdmissionWait(wait))));
		assert_eq!(usage(&sent), UsageOutcome::Unknown);
		assert_eq!(usage(&held), UsageOutcome::not_dispatched());
		assert_eq!(outcome(&held), Outcome::Refused);
	}

	/// Regression: a key that could not be opened left an unknown bill.
	#[test]
	fn a_call_that_this_deployment_stopped_was_not_dispatched() {
		use aidash_domain::ForbiddenReason;

		for stopped in [
			Error::ConnectionStoreUnavailable,
			Error::OAuthClientSecretsUnavailable,
			Error::ForbiddenBecause(ForbiddenReason::NotGranted),
			Error::Unauthorized,
			Error::Refused("egress_budget_exhausted".into()),
			Error::IdentityStatusUnavailable,
			Error::IdentityDisabled,
			Error::AccountSuspended { epoch: 1 },
			Error::ProjectionRetired("v1".into()),
			Error::ExposureRetired("v1".into()),
		] {
			let result = Err(stopped);
			assert_eq!(usage(&result), UsageOutcome::not_dispatched(), "{result:?}");
			assert_eq!(outcome(&result), Outcome::Refused, "{result:?}");
		}
	}

	/// A call refused before it was sent has no bill, and neither has one that
	/// OpenAI's plan usage refused.
	#[test]
	fn a_call_that_was_never_answered_with_work_is_not_an_unknown_bill() {
		use aidash_domain::plan_connections::{Failure as Plan, Unsupported};

		for unsent in [
			Error::Plan(Plan::NotConnected),
			Error::Plan(Plan::PersonalTenantOnly),
			Error::Unavailable("signing".into()),
			Error::Invalid("no resolved ID".into()),
			Error::ProviderUnbound {
				provider: "openai".into(),
			},
			Error::BrokerUnavailable { correlation: None },
			Error::TemporaryDatabase("connection lost".into()),
		] {
			let result = Err(unsent);
			assert_eq!(usage(&result), UsageOutcome::not_dispatched(), "{result:?}");
			assert_eq!(outcome(&result), Outcome::Refused, "{result:?}");
		}
		for refused in [
			Plan::NeedsReconnection,
			Plan::Ineligible,
			Plan::UsageLimit,
			Plan::Restricted,
			Plan::Misconfigured,
			Plan::Unsupported(Unsupported::Model),
		] {
			let result = Err(Error::Plan(refused));
			assert_eq!(
				usage(&result),
				UsageOutcome::Rejected {
					class: "provider_refused".into()
				}
			);
			assert_eq!(outcome(&result), Outcome::Refused);
		}
		// These may follow a request that the provider worked on.
		for sent in [
			Error::upstream(
				crate::upstream::Service::ModelProvider,
				"call model provider",
				"connection lost",
			),
			Error::InferenceStalled,
		] {
			let result = Err(sent);
			assert_eq!(usage(&result), UsageOutcome::Unknown);
			assert_eq!(outcome(&result), Outcome::Failed);
		}
	}

	/// A caller without a next turn keeps failing on arguments that did not parse,
	/// as every caller did before #1193; parsed arguments pass through.
	#[test]
	fn only_a_run_step_accepts_unparsed_arguments() {
		let response = |text: &str| ModelResponse {
			tool_calls: vec![aidash_domain::provider::ToolCall::from_provider_text(
				"call-1".into(),
				"search".into(),
				text,
			)],
			..Default::default()
		};
		assert!(require_parsed_arguments(response(r#"{"q":"Rust"}"#)).is_ok());
		assert!(matches!(
			require_parsed_arguments(response("{")),
			Err(Error::Upstream(failure))
				if failure.to_string().starts_with("invalid provider tool arguments: invalid arguments: not valid JSON")
		));
	}

	#[test]
	fn a_billed_refusal_keeps_provider_usage() {
		let response = ModelResponse {
			reported: aidash_domain::provider::usage::ReportedUsage {
				input_tokens: Some(15),
				..Default::default()
			},
			..Default::default()
		};
		let reported = response.reported.clone();
		let result = Err(Error::TerminalResponse(
			Failure::Refused,
			Box::new(response),
		));
		assert_eq!(outcome(&result), Outcome::Refused);
		assert_eq!(usage(&result), UsageOutcome::Completed(reported));
	}
}
