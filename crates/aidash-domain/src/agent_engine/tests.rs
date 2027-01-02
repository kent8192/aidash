use super::*;
use crate::tenant::TenantKind;
use crate::tenant::fixtures::{person, tenant};
use rstest::rstest;
use serde_json::{Value, json};

const MODEL: Uuid = Uuid::from_u128(6);
const CONNECTION: ConnectionId = ConnectionId::new(Uuid::from_u128(7));

fn external(harness: Harness, connection_id: Option<ConnectionId>) -> AgentEngine {
	AgentEngine::ExternalAcp {
		harness,
		model: None,
		connection_id,
	}
}

fn because<T>(outcome: Result<T>) -> Option<ForbiddenReason> {
	outcome.err().and_then(|error| error.forbidden_reason())
}

#[rstest]
#[case(
	AgentEngine::InternalModel { model_id: MODEL },
	json!({"kind": "internal_model", "model_id": MODEL})
)]
#[case(
	external(Harness::ClaudeCode, None),
	json!({"kind": "external_acp", "harness": "claude_code", "model": null, "connection_id": null})
)]
#[case(
	AgentEngine::ExternalAcp {
		harness: Harness::Codex,
		model: Some("large".into()),
		connection_id: Some(CONNECTION),
	},
	json!({"kind": "external_acp", "harness": "codex", "model": "large", "connection_id": CONNECTION})
)]
fn an_engine_is_stored_as_it_is_written(#[case] engine: AgentEngine, #[case] wire: Value) {
	assert_eq!(serde_json::to_value(&engine).unwrap(), wire);
	assert_eq!(serde_json::from_value::<AgentEngine>(wire).unwrap(), engine);
}

#[test]
fn a_misspelled_connection_does_not_fall_back_to_someones_subscription() {
	let read = |engine: Value| serde_json::from_value::<AgentEngine>(engine);
	let shortest = json!({"kind": "external_acp", "harness": "codex"});
	assert_eq!(read(shortest).unwrap(), external(Harness::Codex, None));
	let misspelled = json!({"kind": "external_acp", "harness": "codex", "connection": CONNECTION});
	assert!(read(misspelled).is_err());
}

#[rstest]
fn an_external_agent_works_and_judges_but_does_not_dream(
	#[values(Harness::ClaudeCode, Harness::Codex, Harness::Antigravity)] harness: Harness,
) {
	let model = AgentEngine::InternalModel { model_id: MODEL };
	for (role, refusal) in [
		(RunKind::Participant, None),
		(RunKind::GoalJudge, None),
		(RunKind::Dreaming, Some(ForbiddenReason::ActorNotAllowed)),
	] {
		assert_eq!(model.require_role(role), Ok(()));
		assert_eq!(because(external(harness, None).require_role(role)), refusal);
	}
}

const WITH_GATEWAY: IsolationFacts = IsolationFacts {
	has_gateway: true,
	has_delegated_sandbox: true,
};
const NO_GATEWAY: IsolationFacts = IsolationFacts {
	has_gateway: false,
	has_delegated_sandbox: false,
};

#[rstest]
fn a_connection_pays_for_any_harness_in_any_tenant_when_gateway_is_configured(
	#[values(Harness::ClaudeCode, Harness::Codex, Harness::Antigravity)] harness: Harness,
	#[values(TenantKind::Personal, TenantKind::Shared)] kind: TenantKind,
	#[values(Offering::SelfHosted, Offering::Cloud, Offering::Dedicated)] offering: Offering,
) {
	assert_eq!(
		external(harness, Some(CONNECTION)).auth_mode(
			&tenant(1, kind, person(1)),
			offering,
			WITH_GATEWAY,
		),
		Ok(Some(ExternalAgentAuthMode::ApiKeyGateway))
	);
	assert_eq!(
		because(external(harness, Some(CONNECTION)).auth_mode(
			&tenant(1, kind, person(1)),
			offering,
			NO_GATEWAY,
		)),
		Some(ForbiddenReason::CredentialsNotIsolated)
	);
}

#[rstest]
fn a_shared_tenant_never_runs_on_someones_subscription(
	#[values(Harness::ClaudeCode, Harness::Codex, Harness::Antigravity)] harness: Harness,
	#[values(Offering::SelfHosted, Offering::Cloud, Offering::Dedicated)] offering: Offering,
) {
	let shared = tenant(1, TenantKind::Shared, person(1));
	assert_eq!(
		because(external(harness, None).auth_mode(&shared, offering, WITH_GATEWAY)),
		Some(ForbiddenReason::WrongScope)
	);
}

/// ADR 0187, ADR 0295 & ADR 0298: Claude Code, Codex, and Antigravity subscriptions run only on
/// SelfHosted when their isolation path is active (Egress broker or 2-container delegated sandbox).
#[rstest]
#[case(Harness::ClaudeCode, Offering::SelfHosted, None)]
#[case(
	Harness::ClaudeCode,
	Offering::Cloud,
	Some(ForbiddenReason::NotGranted)
)]
#[case(
	Harness::ClaudeCode,
	Offering::Dedicated,
	Some(ForbiddenReason::NotGranted)
)]
#[case(Harness::Codex, Offering::SelfHosted, None)]
#[case(Harness::Codex, Offering::Cloud, Some(ForbiddenReason::NotGranted))]
#[case(Harness::Codex, Offering::Dedicated, Some(ForbiddenReason::NotGranted))]
#[case(Harness::Antigravity, Offering::SelfHosted, None)]
#[case(
	Harness::Antigravity,
	Offering::Cloud,
	Some(ForbiddenReason::NotGranted)
)]
#[case(
	Harness::Antigravity,
	Offering::Dedicated,
	Some(ForbiddenReason::NotGranted)
)]
fn a_personal_tenant_runs_on_its_persons_subscription_only_when_isolated(
	#[case] harness: Harness,
	#[case] offering: Offering,
	#[case] refusal: Option<ForbiddenReason>,
) {
	let personal = tenant(1, TenantKind::Personal, person(1));
	let mode = external(harness, None).auth_mode(&personal, offering, WITH_GATEWAY);
	match refusal {
		None => assert_eq!(mode, Ok(Some(ExternalAgentAuthMode::SubscriptionOAuth))),
		Some(_) => assert_eq!(because(mode), refusal),
	}
	assert_eq!(
		because(external(harness, None).auth_mode(&personal, offering, NO_GATEWAY)),
		Some(ForbiddenReason::CredentialsNotIsolated)
	);
}

#[test]
fn a_model_needs_no_sign_in() {
	let engine = AgentEngine::InternalModel { model_id: MODEL };
	let shared = tenant(1, TenantKind::Shared, person(1));
	assert_eq!(
		engine.auth_mode(&shared, Offering::Cloud, NO_GATEWAY),
		Ok(None)
	);
	assert_eq!(engine.harness_kind(), HarnessKind::InternalModel);
}
