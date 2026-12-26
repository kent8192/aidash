//! Requester-only OAuth loopback relay for External Agent sign-in (ADR 0187).

use aidash_application::ports::{
	authorization::ExecutionGrantRepository as _,
	capabilities::{execution_pod::ExecutionPodErrorCode as Code, runner::RunnerTransport as _},
};
use aidash_domain::external_agent::{
	AcpProfileKey, ClaudeAuthMode, Harness, JOBS_PATH, SIGN_IN_REQUEST_KIND, SIGN_IN_SECONDS, TOOL,
	sign_in::{Challenge, validate_callback_url, validate_challenge},
};
use chrono::{Duration, Utc};
use reinhardt::db::orm::Model;
use serde_json::json;
use uuid::Uuid;

use super::{
	super::{
		capabilities::models::CoreOperations,
		models::HumanRequest,
		serializers::external_agent_sign_in::{CallbackAccepted, CallbackInput, SignInChallenge},
	},
	human_interaction::{self, ExternalAgentSignInFacts},
};
use crate::{
	Error, Result,
	apps::identity::{
		repositories::execution::Grants,
		services::{access::Access, identity::Actor},
	},
	federation::Federation,
};

async fn authorize_request(
	outside: &mut aidash_application::OutsideTx,
	runtime: &Federation,
	actor: Actor,
	request_id: Uuid,
) -> Result<(AcpProfileKey, ExternalAgentSignInFacts)> {
	let Actor::Subject(identity) = actor else {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::ActorNotAllowed,
		));
	};
	let tenant = identity.tenant.clone();
	let subject = identity.subject.clone();
	let facts = Access::scoped(outside, &runtime.store, &identity, async |access| {
		let row = HumanRequest::read_in(access.tx.as_mut(), request_id, false)
			.await?
			.filter(|row| row.kind == SIGN_IN_REQUEST_KIND)
			.ok_or_else(|| Error::NotFound("External Agent sign-in unavailable".into()))?;
		let grant = Grants {
			store: &runtime.store,
		}
		.grant(row.run_id)
		.await?;
		if grant
			.filter(|grant| grant.tenant == identity.tenant)
			.map(|grant| grant.root_subject)
			.as_deref()
			!= Some(identity.subject.as_str())
		{
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
		if row.response.is_some() {
			return Err(Error::Conflict("EXTERNAL_AGENT_SIGN_IN_ANSWERED".into()));
		}
		if Utc::now() >= row.created_at + Duration::seconds(SIGN_IN_SECONDS) {
			return Err(Error::Conflict("EXTERNAL_AGENT_SIGN_IN_EXPIRED".into()));
		}
		let facts = human_interaction::external_agent_sign_in(&row.prompt)?;
		require_sign_in_allowed(facts.harness, runtime.store.offering)?;
		if facts.run_id != row.run_id.to_string() {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
		let operation = CoreOperations::objects()
			.filter(CoreOperations::field_id().eq(facts.external_agent_operation))
			.filter(CoreOperations::field_tenant().eq(&identity.tenant))
			.filter(CoreOperations::field_run_id().eq(row.run_id))
			.filter(CoreOperations::field_kind().eq(TOOL))
			.filter(CoreOperations::field_state().eq("running"))
			.all_with_executor(&mut **access.tx)
			.await
			.map_err(reinhardt::core::exception::Error::from)?
			.pop()
			.ok_or_else(|| Error::Conflict("EXTERNAL_AGENT_SIGN_IN_UNAVAILABLE".into()))?;
		let state = &operation.result.0;
		if aidash_application::external_agent::login_job(state) != Some(facts.external_agent_job)
			|| state["login"]["request"] != json!(request_id)
			|| !state["login"]["completed"].is_null()
		{
			return Err(Error::Conflict("EXTERNAL_AGENT_SIGN_IN_UNAVAILABLE".into()));
		}
		Ok(facts)
	})
	.await?;
	let profile = AcpProfileKey::new(tenant, subject, facts.harness)?;
	Ok((profile, facts))
}

async fn fetch_challenge(
	outside: &mut aidash_application::OutsideTx,
	runtime: &Federation,
	profile: &AcpProfileKey,
	facts: &ExternalAgentSignInFacts,
) -> Result<Challenge> {
	if let Some(direct) =
		super::acp_control::sign_in_challenge(&runtime.store, profile, facts.external_agent_job)
			.await?
	{
		let challenge = direct?;
		validate_challenge(facts.harness, &challenge)
			.map_err(|_| Error::Conflict("EXTERNAL_AGENT_SIGN_IN_UNAVAILABLE".into()))?;
		return Ok(challenge);
	}
	let runner = crate::bootstrap::operation_runner(&runtime.store)?;
	let path = format!("{JOBS_PATH}/{}/auth", facts.external_agent_job);
	let raw = runner
		.request(outside, "GET", &path, None)
		.await
		.map_err(|error| match error.runner_code() {
			Some(Code::OperationConflict) => {
				Error::Conflict("EXTERNAL_AGENT_SIGN_IN_ALREADY_DELIVERED".into())
			}
			_ => Error::Conflict("EXTERNAL_AGENT_SIGN_IN_UNAVAILABLE".into()),
		})?;
	let challenge: Challenge = serde_json::from_value(raw)
		.map_err(|_| Error::Conflict("EXTERNAL_AGENT_SIGN_IN_UNAVAILABLE".into()))?;
	validate_challenge(facts.harness, &challenge)
		.map_err(|_| Error::Conflict("EXTERNAL_AGENT_SIGN_IN_UNAVAILABLE".into()))?;
	Ok(challenge)
}

pub(crate) async fn challenge(
	outside: &mut aidash_application::OutsideTx,
	runtime: &Federation,
	actor: Actor,
	request_id: Uuid,
) -> Result<SignInChallenge> {
	let (profile, facts) = authorize_request(outside, runtime, actor, request_id).await?;
	fetch_challenge(outside, runtime, &profile, &facts).await
}

pub(crate) async fn deliver_callback(
	outside: &mut aidash_application::OutsideTx,
	runtime: &Federation,
	actor: Actor,
	request_id: Uuid,
	input: CallbackInput,
) -> Result<CallbackAccepted> {
	let (profile, facts) = authorize_request(outside, runtime, actor, request_id).await?;
	let challenge = fetch_challenge(outside, runtime, &profile, &facts).await?;
	validate_callback_url(&challenge, &input.callback_url)?;
	if let Some(direct) = super::acp_control::deliver_sign_in_callback(
		&runtime.store,
		&profile,
		facts.external_agent_job,
		&input.callback_url,
	)
	.await?
	{
		direct?;
		return Ok(CallbackAccepted { accepted: true });
	}
	let runner = crate::bootstrap::operation_runner(&runtime.store)?;
	let path = format!("{JOBS_PATH}/{}/auth/callback", facts.external_agent_job);
	let body = json!({ "callback_url": input.callback_url });
	runner
		.request(outside, "POST", &path, Some(&body))
		.await
		.map_err(|error| match error.runner_code() {
			Some(Code::OperationConflict) => {
				Error::Conflict("EXTERNAL_AGENT_SIGN_IN_ALREADY_DELIVERED".into())
			}
			_ => Error::Conflict("EXTERNAL_AGENT_SIGN_IN_UNAVAILABLE".into()),
		})?;
	Ok(CallbackAccepted { accepted: true })
}

pub(crate) fn require_sign_in_allowed(
	harness: Harness,
	offering: aidash_domain::offering::Offering,
) -> Result<()> {
	if harness == Harness::ClaudeCode
		&& ClaudeAuthMode::for_offering(offering) == ClaudeAuthMode::ApiKeyGateway
	{
		return Err(Error::Conflict("EXTERNAL_AGENT_SIGN_IN_UNAVAILABLE".into()));
	}
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::require_sign_in_allowed;
	use aidash_domain::{external_agent::Harness, offering::Offering};
	use rstest::rstest;

	#[rstest]
	#[case(Harness::ClaudeCode, Offering::SelfHosted, true)]
	#[case(Harness::ClaudeCode, Offering::Cloud, false)]
	#[case(Harness::ClaudeCode, Offering::Dedicated, false)]
	#[case(Harness::Codex, Offering::SelfHosted, true)]
	#[case(Harness::Codex, Offering::Cloud, true)]
	#[case(Harness::Codex, Offering::Dedicated, true)]
	#[case(Harness::Antigravity, Offering::SelfHosted, true)]
	#[case(Harness::Antigravity, Offering::Cloud, true)]
	#[case(Harness::Antigravity, Offering::Dedicated, true)]
	fn claude_oauth_sign_in_is_refused_on_cloud_and_dedicated(
		#[case] harness: Harness,
		#[case] offering: Offering,
		#[case] allowed: bool,
	) {
		assert_eq!(require_sign_in_allowed(harness, offering).is_ok(), allowed);
	}
}
