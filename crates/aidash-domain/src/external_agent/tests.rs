use super::*;
use crate::{
	consent::{CallEffect, ConnectionScope, Consent, ExactCall},
	external_operations::{
		Answer, Answered, Cover, InitiatingEvent, NewOperation, OperationKey, Payload, Receipt,
		ReceiptCheck, ReceiptOutcome, ReceiptSource, VerifiedReceipt,
	},
	task::{AgentRef, GoalText, NewTask, RunKind, TaskLimits, TaskRun},
	workspace::{Access, Workspace, WorkspaceKind},
};
use chrono::Duration;
use rstest::rstest;
use serde_json::json;

const NOW: DateTime<Utc> = DateTime::UNIX_EPOCH;

fn sample_profile() -> AcpProfileKey {
	AcpProfileKey {
		workspace_id: Uuid::from_u128(1).into(),
		connection_id: Uuid::from_u128(2).into(),
		harness: Harness::ClaudeCode,
	}
}

#[rstest]
#[case(Offering::SelfHosted, ClaudeAuthMode::SubscriptionOAuth)]
#[case(Offering::Cloud, ClaudeAuthMode::ApiKeyGateway)]
#[case(Offering::Dedicated, ClaudeAuthMode::ApiKeyGateway)]
fn claude_auth_mode_follows_offering_policy(
	#[case] offering: Offering,
	#[case] expected: ClaudeAuthMode,
) {
	assert_eq!(ClaudeAuthMode::for_offering(offering), expected);
}

#[rstest]
#[case(
	Harness::ClaudeCode,
	Offering::SelfHosted,
	ExternalAgentAuthMode::SubscriptionOAuth
)]
#[case(
	Harness::ClaudeCode,
	Offering::Cloud,
	ExternalAgentAuthMode::ApiKeyGateway
)]
#[case(
	Harness::ClaudeCode,
	Offering::Dedicated,
	ExternalAgentAuthMode::ApiKeyGateway
)]
#[case(
	Harness::Codex,
	Offering::SelfHosted,
	ExternalAgentAuthMode::SubscriptionOAuth
)]
#[case(
	Harness::Codex,
	Offering::Cloud,
	ExternalAgentAuthMode::SubscriptionOAuth
)]
#[case(
	Harness::Antigravity,
	Offering::Dedicated,
	ExternalAgentAuthMode::SubscriptionOAuth
)]
fn external_agent_auth_mode_follows_harness_and_offering(
	#[case] harness: Harness,
	#[case] offering: Offering,
	#[case] expected: ExternalAgentAuthMode,
) {
	assert_eq!(
		ExternalAgentAuthMode::for_harness_and_offering(harness, offering),
		expected
	);
}

#[test]
fn claude_gateway_constants_match_contract() {
	assert_eq!(CLAUDE_API_KEY_SECRET, "anthropic_api_key");
	assert_eq!(CLAUDE_API_ORIGIN, "https://api.anthropic.com");
	assert_eq!(GATEWAY_HEADER, "x-aidash-external-agent-gateway");
	assert_eq!(GATEWAY_PATH_PREFIX, "/v3/external-agent-gateway/");
}

#[rstest]
#[case(None, DispatchProof::Unknown)]
#[case(Some(true), DispatchProof::Queued)]
#[case(Some(false), DispatchProof::ProvenUnqueued)]
fn a_missing_observation_is_not_proof(
	#[case] observed: Option<bool>,
	#[case] expected: DispatchProof,
) {
	assert_eq!(DispatchProof::from_observation(observed), expected);
}

#[test]
fn external_agent_signal_all_variants_round_trip() {
	let profile = sample_profile();
	let now = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
	let exchange_id = Uuid::from_u128(42);
	let signals = [
		(
			"sign_in_required",
			ExternalAgentFailure::SignInRequired {
				credential_generation: 3,
			},
		),
		(
			"api_key_required",
			ExternalAgentFailure::ApiKeyRequired {
				secret_name: CLAUDE_API_KEY_SECRET.into(),
				reason: "missing key".into(),
			},
		),
		(
			"api_key_rejected",
			ExternalAgentFailure::ApiKeyRejected {
				secret_name: CLAUDE_API_KEY_SECRET.into(),
				reason: "401 unauthorized".into(),
			},
		),
		(
			"allowance_exhausted",
			ExternalAgentFailure::AllowanceExhausted {
				resets_at: Some(now),
				reason: "quota exhausted".into(),
			},
		),
		(
			"rate_limited",
			ExternalAgentFailure::RateLimited {
				retry_after: Some(now),
				reason: "429".into(),
			},
		),
		(
			"sign_in_declined",
			ExternalAgentFailure::SignInDeclined {
				reason: "declined".into(),
			},
		),
		(
			"unknown_disconnect",
			ExternalAgentFailure::UnknownDisconnect {
				exchange_id,
				session_id: Some("sess-1".into()),
				detail: "eof".into(),
			},
		),
	];
	for (expected_kind, failure) in signals {
		let signal = ExternalAgentSignal {
			profile,
			operation_id: Uuid::from_u128(6).into(),
			dispatch: DispatchProof::Queued,
			failure,
		};
		let mut json = serde_json::to_value(&signal).unwrap();
		assert_eq!(json["failure"]["kind"], expected_kind);
		assert_eq!(
			serde_json::from_value::<ExternalAgentSignal>(json.clone()).unwrap(),
			signal
		);
		json.as_object_mut().unwrap().remove("dispatch");
		let unproven: ExternalAgentSignal = serde_json::from_value(json.clone()).unwrap();
		assert_eq!(unproven.dispatch, DispatchProof::Unknown);
		json["idempotency_guaranteed"] = json!(true);
		assert!(serde_json::from_value::<ExternalAgentSignal>(json).is_err());
	}
}

struct Prompt {
	agent: ExternalAgentSnapshot,
	task: Task,
	run: TaskRun,
	scope: ConnectionScope,
	owner: Access,
	operation: ExternalOperation,
	consent: Consent,
}

impl Prompt {
	fn new() -> Self {
		let profile = sample_profile();
		let workspace = Workspace::new(
			profile.workspace_id,
			WorkspaceKind::Shared,
			Uuid::from_u128(3).into(),
			"team".to_owned().try_into().unwrap(),
			"Team",
			NOW,
		)
		.unwrap();
		let owner = Access::read(&workspace, Some(&workspace.owner_membership())).unwrap();
		let (task, _) = Task::start(
			NewTask {
				id: Uuid::from_u128(4).into(),
				workspace_id: workspace.id,
				requester: owner.identity_id(),
				title: "Review".into(),
				goal: GoalText::parse("Review the draft.").unwrap(),
				limits: TaskLimits::default(),
				duty_event_id: None,
			},
			NOW,
		)
		.unwrap();
		let agent = ExternalAgentSnapshot {
			entry: EntityRef::parse_short("editor@1.0.0").unwrap(),
			profile,
			model: None,
			guidance: None,
		};
		let mut run = TaskRun::ready(
			Uuid::from_u128(5).into(),
			&task,
			RunKind::Participant,
			AgentRef {
				agent_id: agent.entry.id.clone(),
				agent_version: agent.entry.version.clone(),
			},
			NOW,
		);
		let authority = run.acquire("worker", Duration::minutes(1), NOW).unwrap();
		let arguments = json!({"prompt": "Review the draft."});
		let call = ExactCall::new(
			profile.connection_id,
			"api.anthropic.com",
			"prompt",
			"editor",
			&arguments,
		)
		.unwrap();
		let scope = ConnectionScope {
			connection_id: profile.connection_id,
			workspace_id: workspace.id,
			destinations: [call.destination.clone()].into(),
			operations: [call.operation.clone()].into(),
			revoked_at: None,
		};
		let mut operation = ExternalOperation::reserve(
			NewOperation {
				id: Uuid::from_u128(6).into(),
				key: OperationKey::new(InitiatingEvent::of_task(&task), &call),
				payload: Payload {
					destination: call.destination.clone(),
					arguments,
				},
				effect: CallEffect::Uncertain,
				claim: None,
				attempt_id: None,
			},
			&scope,
			&run,
			&authority,
			NOW,
		)
		.unwrap();
		let mut consent = Consent::ask(Uuid::from_u128(7).into(), &operation, NOW);
		consent.decide(owner, &task, &call, true, NOW).unwrap();
		operation
			.consented(
				Cover::Exact {
					consent: &consent,
					task: &task,
					decider: Some(owner),
				},
				NOW,
			)
			.unwrap();
		Self {
			agent,
			task,
			run,
			scope,
			owner,
			operation,
			consent,
		}
	}

	fn send(&mut self) -> Result<DispatchPermit> {
		self.agent.dispatch(
			&self.task,
			&mut self.operation,
			DispatchChecks {
				dispatcher: &self.run,
				authority: &self.run.authority(),
				claim: None,
				scope: &self.scope,
				cover: Some(Cover::Exact {
					consent: &self.consent,
					task: &self.task,
					decider: Some(self.owner),
				}),
			},
			NOW,
		)
	}
}

#[test]
fn the_pinned_participant_needs_its_current_workspace_connection_and_exact_consent() {
	let mut prompt = Prompt::new();
	let agent = prompt.agent.clone();
	prompt.agent.profile.workspace_id = Uuid::from_u128(21).into();
	assert!(prompt.send().is_err());
	prompt.agent.profile = agent.profile;
	prompt.agent.profile.connection_id = Uuid::from_u128(22).into();
	assert!(prompt.send().is_err());
	prompt.agent.profile = agent.profile;
	prompt.agent.entry.version = "2.0.0".into();
	assert!(prompt.send().is_err());
	prompt.agent = agent;
	for role in [RunKind::GoalJudge, RunKind::Dreaming] {
		prompt.run.role_kind = role;
		assert!(prompt.send().is_err());
	}
	prompt.run.role_kind = RunKind::Participant;
	prompt.scope.revoked_at = Some(NOW);
	assert!(prompt.send().is_err());
	prompt.scope.revoked_at = None;
	prompt.consent.call.target = "another editor".into();
	assert!(prompt.send().is_err());
	prompt.consent.call.target = "editor".into();
	assert_eq!(prompt.send().unwrap().authority(), &prompt.run.authority());
}

#[test]
fn only_a_verified_unsent_receipt_can_reopen_an_uncertain_acp_prompt() {
	let mut prompt = Prompt::new();
	let mut signal = ExternalAgentSignal {
		profile: prompt.agent.profile,
		operation_id: prompt.operation.id,
		dispatch: DispatchProof::ProvenUnqueued,
		failure: ExternalAgentFailure::SignInRequired {
			credential_generation: 1,
		},
	};
	assert_eq!(
		signal.recovery(&prompt.operation).unwrap(),
		SignalRecovery::HoldForSignIn
	);
	signal.operation_id = Uuid::from_u128(9).into();
	assert!(signal.recovery(&prompt.operation).is_err());
	signal.operation_id = prompt.operation.id;
	let dispatch = prompt.send().unwrap().dispatch();
	let answer = prompt
		.operation
		.answer(
			prompt.owner,
			&prompt.task,
			Answer::SaysNotDelivered("The prompt was never sent.".into()),
			NOW,
		)
		.unwrap();
	assert_eq!(answer, Answered::StillUnknown);
	for proof in [
		DispatchProof::ProvenUnqueued,
		DispatchProof::Unknown,
		DispatchProof::Queued,
	] {
		signal.dispatch = proof;
		assert_eq!(
			signal.recovery(&prompt.operation).unwrap(),
			SignalRecovery::Reconcile
		);
	}
	let authority = prompt.run.authority();
	assert!(
		prompt
			.operation
			.rearm(&prompt.run, &authority, NOW)
			.is_err()
	);
	assert!(prompt.send().is_err());
	assert_eq!(
		prompt.operation.state,
		OperationState::DispatchedOutcomeUnknown
	);
	let receipt = VerifiedReceipt::new(
		dispatch,
		Receipt {
			source: ReceiptSource::ServiceRecord,
			reference: "acp-request-1".into(),
			outcome: ReceiptOutcome::NotSent,
			supplied_by: None,
			recorded_at: NOW,
		},
		ReceiptCheck::ReadAtService,
	)
	.unwrap();
	prompt.operation.settle(receipt, NOW).unwrap();
	assert!(prompt.send().is_err());
	prompt
		.operation
		.rearm(&prompt.run, &authority, NOW)
		.unwrap();
	assert_ne!(prompt.send().unwrap().dispatch(), dispatch);
}
