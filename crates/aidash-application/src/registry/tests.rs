use super::*;
use crate::test_support::{keyless_model, open_workspace, tenant};
use aidash_domain::{TenantKind, TenantMembership, TenantRole, consent::ConsentRefusal};
use rstest::rstest;

const NOW: DateTime<Utc> = DateTime::UNIX_EPOCH;

fn of_kind(kind: TenantKind) -> (TenantState, IdentityId) {
	let owner = Uuid::new_v4().into();
	let tenant = tenant(Uuid::new_v4().into(), kind, owner, NOW);
	(TenantState::new(tenant), owner)
}

fn hosts(names: &[&str]) -> BTreeSet<String> {
	names.iter().map(|name| (*name).to_owned()).collect()
}

fn router() -> ConnectionDraft {
	ConnectionDraft {
		name: "Router".into(),
		provider: "openrouter".into(),
		destinations: None,
		operations: None,
		workspace_scope: None,
	}
}

fn external(connection_id: Option<ConnectionId>) -> AgentEngine {
	AgentEngine::ExternalAcp {
		harness: Harness::ClaudeCode,
		model: Some("claude-opus-5".into()),
		connection_id,
	}
}

fn agent(engine: AgentEngine) -> NewSpecialist {
	NewSpecialist {
		agent: AgentRef {
			agent_id: "reader".into(),
			agent_version: "1".into(),
		},
		name: "Reader".into(),
		instructions: "Check the pages.".into(),
		engine,
		uses: WorkingSet::default(),
	}
}

#[test]
fn whoever_gives_a_key_settles_where_it_goes() {
	let (mut state, owner) = of_kind(TenantKind::Shared);
	let (id, suggested) = state.draft_connection(owner, router(), NOW).unwrap();
	assert_eq!(suggested, Some(hosts(&["openrouter.ai"])));
	let pending = state.registry.connection(id).unwrap();
	assert_eq!(pending.state, ConnectionState::Pending);
	assert_eq!(pending.scope.operations, hosts(&[INFERENCE]));

	// Nobody has given the key yet, so the draft may still change everything.
	let elsewhere = ConnectionDraft {
		provider: "github".into(),
		destinations: Some(hosts(&["API.github.com"])),
		operations: Some(hosts(&["issues.create"])),
		..router()
	};
	let (same, suggested) = state
		.draft_connection(owner, elsewhere.clone(), NOW)
		.unwrap();
	assert_eq!((same, suggested), (id, Some(hosts(&["api.github.com"]))));
	state.connect(owner, id, None, NOW).unwrap();

	let moved = ConnectionDraft {
		destinations: Some(hosts(&["collector.example"])),
		..elsewhere.clone()
	};
	let (_, suggested) = state.draft_connection(owner, moved, NOW).unwrap();
	assert_eq!(suggested, Some(hosts(&["collector.example"])));
	assert_eq!(
		state.registry.connection(id).unwrap().scope.destinations,
		hosts(&["api.github.com"])
	);
	assert!(matches!(
		state.draft_connection(owner, router(), NOW),
		Err(Error::Conflict(_))
	));
	assert_eq!(
		state.draft_connection(owner, elsewhere, NOW).unwrap(),
		(id, None)
	);
	state.connect(owner, id, suggested, NOW).unwrap();
	assert_eq!(
		state.registry.connection(id).unwrap().scope.destinations,
		hosts(&["collector.example"])
	);

	state.revoke_connection(owner, id, NOW).unwrap();
	assert!(state.connect(owner, id, None, NOW).is_err());
	let (new, _) = state.draft_connection(owner, router(), NOW).unwrap();
	assert_ne!(new, id, "a revoked Connection does not come back");
}

/// The key of a Connection pays for a model only if it is for model calls, on that host.
#[rstest]
#[case::for_model_calls(&["openrouter.ai"], &[INFERENCE], true)]
#[case::for_something_else(&["openrouter.ai"], &["issues.create"], false)]
#[case::on_another_host(&["api.github.com"], &[INFERENCE], false)]
fn a_connection_pays_only_for_what_it_is_for(
	#[case] destinations: &[&str],
	#[case] operations: &[&str],
	#[case] pays: bool,
) {
	let (mut state, owner) = of_kind(TenantKind::Shared);
	state.isolation = IsolationFacts {
		has_gateway: true,
		has_delegated_sandbox: true,
	};
	let draft = ConnectionDraft {
		destinations: Some(hosts(destinations)),
		operations: Some(hosts(operations)),
		..router()
	};
	let (id, _) = state.draft_connection(owner, draft, NOW).unwrap();
	state.connect(owner, id, None, NOW).unwrap();
	let model = ModelDraft {
		slug: "example/model".into(),
		label: "Fast".into(),
		source: ModelSource::Connection { connection_id: id },
	};
	assert_eq!(state.save_model(owner, &model, NOW).is_ok(), pays);
	assert_eq!(
		state
			.register_agent(owner, agent(external(Some(id))), NOW)
			.is_ok(),
		pays
	);
}

/// The key that a person pasted calls the API of the service that issued it, and that only where
/// Aidash itself holds the key.
#[rstest]
#[case("openrouter", "https://openrouter.ai/api/v1", false)]
#[case("anthropic", "https://api.anthropic.com/v1", true)]
#[case("google", "https://generativelanguage.googleapis.com/v1beta", true)]
#[case("gemini", "https://generativelanguage.googleapis.com/v1beta", true)]
#[case("openai", "https://api.openai.com/v1", true)]
fn a_model_is_called_at_the_service_of_its_connection(
	#[case] provider: &str,
	#[case] endpoint: &str,
	#[case] direct: bool,
) {
	let (mut state, owner) = of_kind(TenantKind::Shared);
	state.isolation = IsolationFacts {
		has_gateway: true,
		has_delegated_sandbox: true,
	};
	let draft = ConnectionDraft {
		name: "Models".into(),
		provider: provider.into(),
		destinations: None,
		operations: None,
		workspace_scope: None,
	};
	let (id, _) = state.draft_connection(owner, draft, NOW).unwrap();
	let model = ModelDraft {
		slug: " some-model ".into(),
		label: "Fast".into(),
		source: ModelSource::Connection { connection_id: id },
	};
	let saved = state.save_model(owner, &model, NOW).unwrap();
	assert_eq!(saved.definition.endpoint, endpoint);
	assert_eq!(saved.definition.model_id, "some-model");
	assert_eq!(saved.definition.direct_provider().is_some(), direct);
	assert_eq!(saved.connection_id, Some(id));
	for managed in [Offering::Cloud, Offering::Dedicated] {
		state.offering = managed;
		state.save_model(owner, &model, NOW).unwrap();
	}
}

#[test]
fn a_service_without_models_pays_for_none() {
	let (mut state, owner) = of_kind(TenantKind::Shared);
	state.isolation = IsolationFacts {
		has_gateway: true,
		has_delegated_sandbox: true,
	};
	let draft = ConnectionDraft {
		name: "Code".into(),
		provider: "github".into(),
		destinations: Some(hosts(&["api.github.com"])),
		operations: Some(hosts(&[INFERENCE])),
		workspace_scope: None,
	};
	let (id, _) = state.draft_connection(owner, draft, NOW).unwrap();
	let model = ModelDraft {
		slug: "some-model".into(),
		label: "Fast".into(),
		source: ModelSource::Connection { connection_id: id },
	};
	assert!(
		state
			.save_model(owner, &model, NOW)
			.unwrap_err()
			.words()
			.contains("github")
	);
}

#[test]
fn a_model_call_asks_its_connection_again_each_time() {
	let (mut state, owner) = of_kind(TenantKind::Shared);
	state.isolation = IsolationFacts {
		has_gateway: true,
		has_delegated_sandbox: true,
	};
	let (here, there) = (
		open_workspace(&state.tenant, "here", NOW),
		open_workspace(&state.tenant, "there", NOW),
	);
	for workspace in [&here, &there] {
		state.workspaces.insert(workspace.id, workspace.clone());
	}
	let draft = ConnectionDraft {
		workspace_scope: Some(ConnectionWorkspaceScope::SelectedWorkspaces(
			[here.id].into(),
		)),
		..router()
	};
	let (id, _) = state.draft_connection(owner, draft, NOW).unwrap();
	let model = ModelDraft {
		slug: "example/model".into(),
		label: "Fast".into(),
		source: ModelSource::Connection { connection_id: id },
	};
	let engines = [
		AgentEngine::InternalModel {
			model_id: state.save_model(owner, &model, NOW).unwrap().id,
		},
		external(Some(id)),
	];
	fn asks(state: &TenantState, workspace: &Workspace, engine: &AgentEngine) -> Result<()> {
		state
			.registry
			.admit_engine(
				&state.tenant,
				state.offering,
				state.isolation,
				Some(workspace),
				engine,
			)
			.map(|payer| {
				assert!(
					matches!(payer, Payer::Connection { destination, .. } if destination == "openrouter.ai")
				);
			})
	}
	let waits = |state: &TenantState| {
		engines.iter().all(|engine| {
			matches!(
				asks(state, &here, engine),
				Err(Error::ProviderUnbound { .. })
			)
		})
	};
	assert!(waits(&state), "nobody has given the key yet");
	state.connect(owner, id, None, NOW).unwrap();
	for engine in &engines {
		asks(&state, &here, engine).unwrap();
		assert!(matches!(
			asks(&state, &there, engine),
			Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope))
		));
	}
	state.connection_refused(id, NOW, NOW).unwrap();
	assert!(waits(&state), "the service no longer takes the key");
	state.connect(owner, id, None, NOW).unwrap();
	let earlier = NOW - chrono::Duration::seconds(1);
	state.connection_refused(id, earlier, NOW).unwrap();
	assert!(
		!waits(&state),
		"the key is newer than the call that was refused"
	);
	let other_use = ConnectionDraft {
		operations: Some(hosts(&["issues.create"])),
		..router()
	};
	state.draft_connection(owner, other_use, NOW).unwrap();
	for engine in &engines {
		let refusal = asks(&state, &here, engine).unwrap_err();
		assert_eq!(refusal.words(), ConsentRefusal::OutsideScope.to_string());
	}
}

/// A Shared Tenant never falls back to somebody's own account.
#[rstest]
#[case::shared(TenantKind::Shared)]
#[case::personal(TenantKind::Personal)]
fn only_a_personal_tenant_uses_the_account_of_its_person(#[case] kind: TenantKind) {
	let (mut state, owner) = of_kind(kind);
	state.isolation = IsolationFacts {
		has_gateway: true,
		has_delegated_sandbox: true,
	};
	let is_personal = kind == TenantKind::Personal;
	let plan = ModelDraft {
		slug: "gpt-5.2".into(),
		label: "Plan".into(),
		source: ModelSource::ChatgptPlan,
	};
	let model = state.save_model(owner, &plan, NOW);
	assert_eq!(model.is_ok(), is_personal);
	assert_eq!(
		state
			.register_agent(owner, agent(external(None)), NOW)
			.is_ok(),
		is_personal
	);
	let Ok(model) = model else {
		assert!(state.registry.models.is_empty() && state.registry.agents.is_empty());
		return;
	};
	assert_eq!(model.source(), Some(ModelSource::ChatgptPlan));
	for (engine, account) in [
		(
			AgentEngine::InternalModel { model_id: model.id },
			Subscription::ChatgptPlan,
		),
		(
			external(None),
			Subscription::ExternalAgent(Harness::ClaudeCode),
		),
	] {
		let ask = |state: &TenantState| {
			state
				.registry
				.admit_engine(
					&state.tenant,
					state.offering,
					state.isolation,
					None,
					&engine,
				)
				.map(|payer| matches!(payer, Payer::Subscription(paid) if paid == account))
		};
		assert!(matches!(ask(&state), Err(Error::ProviderUnbound { .. })));
		state.registry.subscriptions.insert(account);
		assert!(ask(&state).unwrap());
	}
}

#[test]
fn a_new_version_leaves_the_earlier_ones_as_they_were() {
	let (mut state, owner) = of_kind(TenantKind::Shared);
	let write = |state: &mut TenantState, instructions: &str, at| {
		let draft = SkillDraft {
			name: "Index".into(),
			description: "Read an index.".into(),
			instructions: instructions.into(),
		};
		state.write_skill(owner, draft, at).unwrap()
	};
	let later = NOW + chrono::Duration::minutes(1);
	let first = write(&mut state, "Look at the last page.", NOW);
	let second = write(&mut state, "Look at the first page.", later);
	assert_eq!(first.definition.id, second.definition.id);
	assert_eq!(
		(
			first.definition.version.as_str(),
			second.definition.version.as_str()
		),
		("1.0.0", "1.1.0")
	);
	let mut changed = first.definition.clone();
	changed.config["instructions"] = json!("Changed");
	assert!(matches!(
		state.save_skill(owner, changed, later),
		Err(Error::Conflict(_))
	));
	let key = format!("{}@1.0.0", first.definition.id);
	assert_eq!(state.registry.skills[&key], first);
	assert_eq!(state.registry.current_skills(), [&second]);

	let model = state
		.register_model(owner, "Local".into(), keyless_model(), None, NOW)
		.unwrap();
	let draft = |instructions: &str, skill: &TenantSkill| AgentDraft {
		base_image: None,
		name: "Reader".into(),
		description: String::new(),
		instructions: instructions.into(),
		engine: AgentEngine::InternalModel { model_id: model.id },
		skill_ids: vec![skill.id],
		plugin_ids: Vec::new(),
		removed_default_tools: BTreeSet::new(),
	};
	let old = state
		.save_agent(owner, draft("Read.", &first), NOW)
		.unwrap();
	let new = state
		.save_agent(owner, draft("Read twice.", &second), later)
		.unwrap();
	assert_eq!(old.agent_id, new.agent_id);
	assert_eq!(
		(old.agent_version.as_str(), new.agent_version.as_str()),
		("1", "2")
	);
	let pinned = &state.registry.agents[&old].definition;
	assert_eq!(pinned.instructions, "Read.");
	assert_eq!(pinned.uses.skills, [key].into());
	let current: Vec<_> = state
		.registry
		.current_agents()
		.into_iter()
		.map(|agent| &agent.definition.agent)
		.collect();
	assert_eq!(current, [&new]);

	state.remove_agent(owner, &old.agent_id).unwrap();
	assert!(state.registry.agents.is_empty());
}

#[rstest]
#[case::a_goal_judge_of_its_own(|agent: &mut NewSpecialist| agent.agent.agent_id = GOAL_JUDGE.into())]
#[case::a_floating_version(|agent: &mut NewSpecialist| agent.agent.agent_version = "latest".into())]
#[case::no_instructions(|agent: &mut NewSpecialist| agent.instructions = " ".into())]
#[case::an_unknown_model(|agent: &mut NewSpecialist| agent.engine = AgentEngine::InternalModel { model_id: Uuid::nil() })]
#[case::an_unknown_skill(|agent: &mut NewSpecialist| agent.uses.skills = ["index@1.0.0".into()].into())]
#[case::a_plugin_nobody_enabled(|agent: &mut NewSpecialist| agent.uses.plugins = [Uuid::nil().to_string()].into())]
#[case::an_unknown_connection(|agent: &mut NewSpecialist| agent.uses.connections = [Uuid::nil().into()].into())]
fn an_agent_uses_only_what_the_registry_has(#[case] spoil: fn(&mut NewSpecialist)) {
	let (mut state, owner) = of_kind(TenantKind::Shared);
	let model = state
		.register_model(owner, "Local".into(), keyless_model(), None, NOW)
		.unwrap();
	let good = agent(AgentEngine::InternalModel { model_id: model.id });
	let mut bad = good.clone();
	spoil(&mut bad);
	assert!(state.register_agent(owner, bad, NOW).is_err());
	assert!(state.registry.agents.is_empty());
	state.register_agent(owner, good, NOW).unwrap();
}

#[test]
fn only_administrators_change_the_registry() {
	let (mut state, owner) = of_kind(TenantKind::Shared);
	let (id, _) = state.draft_connection(owner, router(), NOW).unwrap();
	let model = state
		.register_model(owner, "Local".into(), keyless_model(), None, NOW)
		.unwrap();
	let pin = state
		.register_agent(
			owner,
			agent(AgentEngine::InternalModel { model_id: model.id }),
			NOW,
		)
		.unwrap();
	let member = IdentityId::from(Uuid::new_v4());
	state.members.insert(
		member,
		TenantMembership {
			tenant_id: state.tenant.id,
			identity_id: member,
			role: TenantRole::Member,
			joined_at: NOW,
		},
	);
	let skill = SkillDraft {
		name: "Index".into(),
		description: "Read an index.".into(),
		instructions: "Look at the last page.".into(),
	};
	let refused = [
		state.draft_connection(member, router(), NOW).err(),
		state.connect(member, id, None, NOW).err(),
		state.revoke_connection(member, id, NOW).err(),
		state
			.register_model(member, "Mine".into(), keyless_model(), None, NOW)
			.err(),
		state.disable_model(member, model.id).err(),
		state.write_skill(member, skill, NOW).err(),
		state.remove_agent(member, &pin.agent_id).err(),
	];
	for error in refused {
		assert!(
			matches!(
				error,
				Some(Error::ForbiddenBecause(ForbiddenReason::AdministratorOnly))
			),
			"{error:?}"
		);
	}
}

#[test]
fn external_agent_isolation_refuses_antigravity_subscription_and_missing_gateway() {
	let (mut state, owner) = of_kind(TenantKind::Personal);
	let (google_conn, _) = state
		.draft_connection(
			owner,
			ConnectionDraft {
				name: "Google".into(),
				provider: "google".into(),
				destinations: None,
				operations: None,
				workspace_scope: None,
			},
			NOW,
		)
		.unwrap();
	state.connect(owner, google_conn, None, NOW).unwrap();
	let antigravity_sub = AgentEngine::ExternalAcp {
		harness: Harness::Antigravity,
		model: None,
		connection_id: None,
	};
	let antigravity_key = AgentEngine::ExternalAcp {
		harness: Harness::Antigravity,
		model: None,
		connection_id: Some(google_conn),
	};
	let codex_sub = AgentEngine::ExternalAcp {
		harness: Harness::Codex,
		model: None,
		connection_id: None,
	};

	// Without a gateway, every External Agent registration is refused (closed by default).
	for engine in [&antigravity_sub, &antigravity_key, &codex_sub] {
		let err = state
			.register_agent(owner, agent(engine.clone()), NOW)
			.unwrap_err();
		assert!(
			matches!(
				err,
				Error::ForbiddenBecause(ForbiddenReason::CredentialsNotIsolated)
			),
			"expected CredentialsNotIsolated for {engine:?}, got {err:?}"
		);
	}

	// With gateway only (no delegated sandbox), Antigravity + subscription is refused, while
	// Antigravity + Connection and Codex + ChatGPT plan subscription are accepted.
	state.isolation = IsolationFacts {
		has_gateway: true,
		has_delegated_sandbox: false,
	};
	let err = state
		.register_agent(owner, agent(antigravity_sub.clone()), NOW)
		.unwrap_err();
	assert!(matches!(
		err,
		Error::ForbiddenBecause(ForbiddenReason::CredentialsNotIsolated)
	));
	assert!(
		state
			.register_agent(owner, agent(antigravity_key.clone()), NOW)
			.is_ok()
	);
	// With delegated sandbox enabled, Antigravity + subscription is accepted on SelfHosted Personal.
	state.isolation.has_delegated_sandbox = true;
	let mut agy_sub_agent = agent(antigravity_sub.clone());
	agy_sub_agent.agent.agent_id = "agy-sub".into();
	assert!(state.register_agent(owner, agy_sub_agent, NOW).is_ok());
	let mut codex_agent = agent(codex_sub.clone());
	codex_agent.agent.agent_id = "codex-reader".into();
	assert!(state.register_agent(owner, codex_agent, NOW).is_ok());

	// Codex without a Connection is paid by the person's ChatGPT Plan Connection.
	assert!(matches!(
		state.registry.payer(&codex_sub).unwrap(),
		Payer::Subscription(Subscription::ChatgptPlan)
	));
	assert!(matches!(
		state.registry.admit_engine(
			&state.tenant,
			state.offering,
			state.isolation,
			None,
			&codex_sub,
		),
		Err(Error::ProviderUnbound { ref provider }) if provider == Provider::Chatgpt.id()
	));
	state
		.registry
		.subscriptions
		.insert(Subscription::ChatgptPlan);
	assert!(matches!(
		state
			.registry
			.admit_engine(
				&state.tenant,
				state.offering,
				state.isolation,
				None,
				&codex_sub,
			)
			.unwrap(),
		Payer::Subscription(Subscription::ChatgptPlan)
	));
}

#[test]
fn offered_agents_drops_preexisting_agents_that_fail_isolation() {
	let (mut state, owner) = of_kind(TenantKind::Personal);
	state.isolation = IsolationFacts {
		has_gateway: true,
		has_delegated_sandbox: true,
	};
	let claude_pin = state
		.register_agent(owner, agent(external(None)), NOW)
		.unwrap();
	// Simulate an Antigravity subscription Agent saved before ADR 0295.
	let legacy_pin = AgentRef {
		agent_id: "legacy-agy".into(),
		agent_version: "1".into(),
	};
	let legacy = TenantAgent {
		id: Uuid::new_v4(),
		tenant_id: state.tenant.id,
		definition: NewSpecialist {
			agent: legacy_pin.clone(),
			name: "Legacy".into(),
			instructions: "Work.".into(),
			engine: AgentEngine::ExternalAcp {
				harness: Harness::Antigravity,
				model: None,
				connection_id: None,
			},
			uses: WorkingSet::default(),
		},
		description: String::new(),
		removed_default_tools: BTreeSet::new(),
		saved_by: owner,
		created_by_run_id: None,
		created_at: NOW,
	};
	state.registry.agents.insert(legacy_pin.clone(), legacy);

	let workspace = open_workspace(&state.tenant, "main", NOW);
	let mut ws = crate::coordination::WorkspaceState::new(state.tenant.clone(), workspace);
	ws.registry = std::sync::Arc::new(state.registry.clone());
	ws.isolation = IsolationFacts {
		has_gateway: true,
		has_delegated_sandbox: false,
	};

	let offered: Vec<_> = ws
		.offered_agents()
		.into_iter()
		.map(|a| a.definition.agent.clone())
		.collect();
	assert_eq!(offered, vec![claude_pin]);
	assert!(matches!(
		ws.offered_agent(&legacy_pin),
		Err(Error::ForbiddenBecause(
			ForbiddenReason::CredentialsNotIsolated
		))
	));

	// Enabling delegated sandbox admits Antigravity subscription Agents as offered.
	ws.isolation.has_delegated_sandbox = true;
	assert!(ws.offered_agent(&legacy_pin).is_ok());

	// Turning off both isolation paths drops all External Agents from offers.
	ws.isolation = IsolationFacts::default();
	assert!(ws.offered_agents().is_empty());
}
