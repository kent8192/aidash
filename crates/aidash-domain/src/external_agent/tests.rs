use super::*;
use crate::{
	budgets::{NewReservation, Payment, Purpose, Reserved},
	consent::{ConnectionScope, ConnectionWorkspaceScope, ConsentRefusal},
	refusal::WorkRefusal,
	task::{AgentRef, GoalText, NewTask, RunKind, TaskLimits},
	tenant::{
		TenantKind,
		fixtures::{person, tenant, workspace},
	},
};
use chrono::Duration;
use rstest::rstest;
use serde_json::json;

const NOW: DateTime<Utc> = DateTime::UNIX_EPOCH;
const CONNECTION: ConnectionId = ConnectionId::new(Uuid::from_u128(7));

fn because<T>(outcome: Result<T>) -> Option<ForbiddenReason> {
	outcome.err().and_then(|error| error.forbidden_reason())
}

#[test]
fn claude_gateway_constants_match_contract() {
	assert_eq!(CLAUDE_API_ORIGIN, "https://api.anthropic.com");
	assert_eq!(GATEWAY_HEADER, "x-aidash-external-agent-gateway");
	assert_eq!(GATEWAY_PATH_PREFIX, "/v3/external-agent-gateway/");
}

#[rstest]
fn only_a_personal_tenant_has_an_account_with_a_harness(
	#[values(Harness::ClaudeCode, Harness::Codex, Harness::Antigravity)] harness: Harness,
) {
	let personal = tenant(1, TenantKind::Personal, person(1));
	let key = AcpProfileKey::of(&personal, harness).unwrap();
	assert_eq!((key.tenant_id(), key.harness()), (personal.id, harness));
	assert_eq!(key.scope_key(), format!("acp:{}:{harness}", personal.id));
	assert_eq!(
		because(AcpProfileKey::of(
			&tenant(2, TenantKind::Shared, person(1)),
			harness
		)),
		Some(ForbiddenReason::WrongScope)
	);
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

/// A Run of `editor@1.0.0` in an Open Workspace.
struct Turn {
	tenant: Tenant,
	workspace: Workspace,
	connection: ConnectionScope,
	task: Task,
	run: TaskRun,
	authority: RunAuthority,
	agent: ExternalAgentSnapshot,
}

impl Turn {
	fn new(kind: TenantKind, connection_id: Option<ConnectionId>) -> Self {
		let tenant = tenant(1, kind, person(1));
		let workspace = workspace(10, &tenant);
		let (task, _) = Task::start(
			NewTask {
				id: Uuid::from_u128(4).into(),
				workspace_id: workspace.id,
				requester: person(1),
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
			harness: Harness::Codex,
			model: None,
			connection_id,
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
		let connection = ConnectionScope {
			connection_id: CONNECTION,
			tenant_id: tenant.id,
			workspace_scope: ConnectionWorkspaceScope::AllWorkspaces,
			destinations: ["api.openai.com".to_owned()].into(),
			operations: ["inference".to_owned()].into(),
			revoked_at: None,
		};
		Self {
			tenant,
			workspace,
			connection,
			task,
			run,
			authority,
			agent,
		}
	}

	/// Ask with `connection`, as the caller looked it up.
	fn admit_with(
		&self,
		connection: Option<WorkspaceConnection<'_>>,
	) -> Result<ExternalAgentAuthMode> {
		self.admit_with_facts(
			connection,
			Offering::SelfHosted,
			IsolationFacts {
				has_gateway: true,
				has_delegated_sandbox: true,
			},
		)
	}

	fn admit_with_facts(
		&self,
		connection: Option<WorkspaceConnection<'_>>,
		offering: Offering,
		isolation: IsolationFacts,
	) -> Result<ExternalAgentAuthMode> {
		self.agent.admit_turn(
			TurnChecks {
				tenant: &self.tenant,
				workspace: &self.workspace,
				offering,
				isolation,
				gateway: connection.map(|connection| GatewayCall {
					connection,
					destination: "api.openai.com",
					operation: "inference",
				}),
				task: &self.task,
				run: &self.run,
				authority: &self.authority,
			},
			NOW,
		)
	}

	fn admit(&self) -> Result<ExternalAgentAuthMode> {
		self.admit_with(self.connection.for_workspace(&self.workspace).ok())
	}
}

#[rstest]
fn isolation_matrix_covers_harness_connection_tenant_offering_and_gateway(
	#[values(Harness::ClaudeCode, Harness::Codex, Harness::Antigravity)] harness: Harness,
	#[values(None, Some(CONNECTION))] connection: Option<ConnectionId>,
	#[values(TenantKind::Personal, TenantKind::Shared)] kind: TenantKind,
	#[values(Offering::SelfHosted, Offering::Cloud, Offering::Dedicated)] offering: Offering,
	#[values(false, true)] has_gateway: bool,
	#[values(false, true)] has_delegated_sandbox: bool,
) {
	let t = tenant(1, kind, person(1));
	let actual = ExternalAgentAuthMode::select(
		harness,
		connection,
		&t,
		offering,
		IsolationFacts {
			has_gateway,
			has_delegated_sandbox,
		},
	);
	let expected = if connection.is_some() {
		if has_gateway {
			Ok(ExternalAgentAuthMode::ApiKeyGateway)
		} else {
			Err(Error::ForbiddenBecause(
				ForbiddenReason::CredentialsNotIsolated,
			))
		}
	} else {
		let isolated = match harness {
			Harness::ClaudeCode | Harness::Codex => has_gateway,
			Harness::Antigravity => has_delegated_sandbox,
		};
		if !isolated {
			Err(Error::ForbiddenBecause(
				ForbiddenReason::CredentialsNotIsolated,
			))
		} else if kind == TenantKind::Shared {
			Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope))
		} else if offering == Offering::SelfHosted {
			Ok(ExternalAgentAuthMode::SubscriptionOAuth)
		} else {
			Err(Error::ForbiddenBecause(ForbiddenReason::NotGranted))
		}
	};
	assert_eq!(
		actual, expected,
		"harness={harness} conn={connection:?} kind={kind:?} offering={offering:?} gw={has_gateway} delegated={has_delegated_sandbox}"
	);
}

#[test]
fn isolation_facts_default_is_closed_and_adapter_table_is_complete() {
	assert!(!IsolationFacts::default().has_gateway);
	assert!(!IsolationFacts::default().has_delegated_sandbox);
	assert_eq!(
		Harness::ClaudeCode.oauth_isolation(),
		OauthIsolation::Broker
	);
	assert_eq!(Harness::Codex.oauth_isolation(), OauthIsolation::Broker);
	assert_eq!(
		Harness::Antigravity.oauth_isolation(),
		OauthIsolation::DelegatedSandbox
	);
	assert_eq!(Harness::ClaudeCode.verified_adapter(), "0.120.1");
	assert_eq!(Harness::Codex.verified_adapter(), "2.18.0");
	assert_eq!(
		Harness::Antigravity.verified_adapter(),
		"1.6.7-6098544143237120"
	);
	let turn = Turn::new(TenantKind::Personal, Some(CONNECTION));
	assert_eq!(
		because(turn.admit_with_facts(
			turn.connection.for_workspace(&turn.workspace).ok(),
			Offering::SelfHosted,
			IsolationFacts::default(),
		)),
		Some(ForbiddenReason::CredentialsNotIsolated)
	);
}

#[rstest]
#[case(
	TenantKind::Personal,
	None,
	Ok(ExternalAgentAuthMode::SubscriptionOAuth)
)]
#[case(
	TenantKind::Personal,
	Some(CONNECTION),
	Ok(ExternalAgentAuthMode::ApiKeyGateway)
)]
#[case(
	TenantKind::Shared,
	Some(CONNECTION),
	Ok(ExternalAgentAuthMode::ApiKeyGateway)
)]
#[case(
	TenantKind::Shared,
	None,
	Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope))
)]
fn a_turn_is_paid_by_the_tenants_connection_or_its_persons_account(
	#[case] kind: TenantKind,
	#[case] connection_id: Option<ConnectionId>,
	#[case] expected: Result<ExternalAgentAuthMode>,
	#[values(RunKind::Participant, RunKind::GoalJudge)] role: RunKind,
) {
	let mut turn = Turn::new(kind, connection_id);
	turn.run.role_kind = role;
	assert_eq!(turn.admit(), expected);
	turn.run.role_kind = RunKind::Dreaming;
	assert_eq!(
		because(turn.admit()),
		Some(ForbiddenReason::ActorNotAllowed)
	);
}

#[rstest]
#[case::another_tenant(|turn: &mut Turn| turn.tenant.id = Uuid::from_u128(2).into(), ForbiddenReason::WrongScope)]
#[case::another_workspace(|turn: &mut Turn| turn.workspace.id = Uuid::from_u128(11).into(), ForbiddenReason::WrongScope)]
#[case::another_task(|turn: &mut Turn| turn.task.id = Uuid::from_u128(40).into(), ForbiddenReason::WrongScope)]
#[case::another_agent(|turn: &mut Turn| turn.agent.entry.id = "writer".into(), ForbiddenReason::NotGranted)]
#[case::another_version(|turn: &mut Turn| turn.agent.entry.version = "2.0.0".into(), ForbiddenReason::NotGranted)]
#[case::no_fixed_version(
	|turn: &mut Turn| {
		turn.agent.entry.version = "latest".into();
		turn.run.agent_version = "latest".into();
	},
	ForbiddenReason::NotGranted
)]
fn a_turn_belongs_to_the_run_that_was_admitted(
	#[case] change: fn(&mut Turn),
	#[case] refusal: ForbiddenReason,
) {
	let mut turn = Turn::new(TenantKind::Shared, Some(CONNECTION));
	assert!(turn.admit().is_ok());
	change(&mut turn);
	assert_eq!(because(turn.admit()), Some(refusal));
}

#[test]
fn a_turn_needs_an_active_task_and_the_run_as_it_executes_now() {
	let mut turn = Turn::new(TenantKind::Personal, None);
	let later = NOW + Duration::minutes(2);
	turn.run
		.acquire("replacement", Duration::minutes(1), later)
		.unwrap();
	assert!(matches!(
		turn.admit().unwrap_err().work_refusal(),
		Some(WorkRefusal::Run(_))
	));
	turn.authority = turn.run.authority();
	assert!(turn.admit().is_ok());
	turn.task.ask_requester(NOW).unwrap();
	assert!(matches!(
		turn.admit().unwrap_err().work_refusal(),
		Some(WorkRefusal::Task(_))
	));
}

#[test]
fn a_turn_uses_the_connection_that_the_agent_names_while_the_workspace_may() {
	let mut turn = Turn::new(TenantKind::Shared, Some(CONNECTION));
	let sibling = workspace(11, &turn.tenant);
	let other = ConnectionScope {
		connection_id: Uuid::from_u128(8).into(),
		..turn.connection.clone()
	};
	for connection in [
		None,
		Some(other.for_workspace(&turn.workspace).unwrap()),
		Some(turn.connection.for_workspace(&sibling).unwrap()),
	] {
		assert_eq!(
			because(turn.admit_with(connection)),
			Some(ForbiddenReason::NotGranted)
		);
	}
	turn.connection.revoked_at = Some(NOW);
	assert_eq!(turn.admit(), Err(ConsentRefusal::ConnectionRevoked.into()));
}

/// Otherwise its key would go where no Administrator allowed it to go.
#[rstest]
#[case::another_host(|scope: &mut ConnectionScope| scope.destinations = ["api.github.com".into()].into())]
#[case::another_operation(|scope: &mut ConnectionScope| scope.operations = ["issues.create".into()].into())]
fn a_turn_stays_inside_the_scope_of_the_connection(#[case] narrow: fn(&mut ConnectionScope)) {
	let mut turn = Turn::new(TenantKind::Shared, Some(CONNECTION));
	assert!(turn.admit().is_ok());
	narrow(&mut turn.connection);
	assert_eq!(turn.admit(), Err(ConsentRefusal::OutsideScope.into()));
}

#[test]
fn external_agent_signal_all_variants_round_trip() {
	let later = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
	let reason = || "said so".to_owned();
	let failures = [
		(
			"sign_in_required",
			ExternalAgentFailure::SignInRequired {
				credential_generation: 3,
			},
		),
		(
			"api_key_required",
			ExternalAgentFailure::ApiKeyRequired { reason: reason() },
		),
		(
			"api_key_rejected",
			ExternalAgentFailure::ApiKeyRejected { reason: reason() },
		),
		(
			"allowance_exhausted",
			ExternalAgentFailure::AllowanceExhausted {
				resets_at: Some(later),
				reason: reason(),
			},
		),
		(
			"rate_limited",
			ExternalAgentFailure::RateLimited {
				retry_after: Some(later),
				reason: reason(),
			},
		),
		(
			"sign_in_declined",
			ExternalAgentFailure::SignInDeclined { reason: reason() },
		),
		(
			"unknown_disconnect",
			ExternalAgentFailure::UnknownDisconnect {
				exchange_id: Uuid::from_u128(42),
				session_id: Some("sess-1".into()),
				detail: "eof".into(),
			},
		),
	];
	for (expected_kind, failure) in failures {
		let signal = ExternalAgentSignal {
			attempt_id: Uuid::from_u128(6).into(),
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

/// The attempt of one prompt that `turn` is about to send.
fn reservation(turn: &Turn) -> Reservation {
	let new = NewReservation {
		attempt_id: Uuid::from_u128(6).into(),
		tenant_id: turn.tenant.id,
		authority: turn.authority,
		purpose: Purpose::Participant,
		request_digest: "prompt".into(),
		payment: Payment::Included,
	};
	match Reservation::take(None, new, NOW).unwrap() {
		Reserved::Fresh(reservation) => reservation,
		Reserved::Recovered(state) => panic!("{state}"),
	}
}

#[rstest]
#[case(ExternalAgentFailure::SignInRequired { credential_generation: 1 }, SignalRecovery::HoldForSignIn)]
#[case(ExternalAgentFailure::ApiKeyRequired { reason: "none".into() }, SignalRecovery::HoldForApiKey)]
#[case(ExternalAgentFailure::AllowanceExhausted { resets_at: None, reason: "used up".into() }, SignalRecovery::HoldForAllowance)]
#[case(ExternalAgentFailure::RateLimited { retry_after: None, reason: "429".into() }, SignalRecovery::Recheck)]
#[case(ExternalAgentFailure::ApiKeyRejected { reason: "401".into() }, SignalRecovery::Ended)]
fn only_a_prompt_that_is_known_not_to_have_left_is_held_or_tried_again(
	#[case] failure: ExternalAgentFailure,
	#[case] unsent: SignalRecovery,
) {
	let sent_under = reservation(&Turn::new(TenantKind::Personal, None));
	let signal = |dispatch| ExternalAgentSignal {
		attempt_id: sent_under.attempt_id,
		dispatch,
		failure: failure.clone(),
	};
	let every_proof = [
		DispatchProof::ProvenUnqueued,
		DispatchProof::Queued,
		DispatchProof::Unknown,
	];
	assert_eq!(
		every_proof.map(|proof| signal(proof).recovery(&sent_under).unwrap()),
		[unsent, SignalRecovery::Reconcile, SignalRecovery::Reconcile]
	);

	// Once Aidash lost sight of the attempt, the Runner's word is no longer enough.
	let mut lost = sent_under.clone();
	lost.mark_unknown();
	let mut released = sent_under.clone();
	released.release_unsent(NOW);
	let mut settled = lost.clone();
	settled.settle(Some(3), NOW).unwrap();
	for proof in every_proof {
		let signal = signal(proof);
		assert_eq!(signal.recovery(&lost), Ok(SignalRecovery::Reconcile));
		assert_eq!(signal.recovery(&released), Ok(unsent));
		assert_eq!(signal.recovery(&settled), Ok(SignalRecovery::Ended));
	}

	let mut another = sent_under.clone();
	another.attempt_id = Uuid::from_u128(60).into();
	assert_eq!(
		because(signal(DispatchProof::ProvenUnqueued).recovery(&another)),
		Some(ForbiddenReason::WrongScope)
	);
}
