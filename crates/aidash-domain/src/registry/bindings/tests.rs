use super::*;
use serde_json::json;

mod agent_plugins;

fn agent() -> AgentBindings {
	serde_json::from_value(
		json!({"model":{"id":"model","version":"1.0.0"},"instructions":"Work on the Task.","exposure":{"version":"deferred@1"}}),
	)
	.unwrap()
}

#[test]
fn the_only_memory_binding_is_an_optional_lookup_tool() {
	let mut agent = agent();
	let mut memory = agent
		.normalize()
		.unwrap()
		.into_iter()
		.filter(|item| item.binding.target.id.starts_with("aidash.memory"));
	let lookup = memory.next().unwrap();
	assert_eq!(lookup.binding.kind, BindingKind::Tool);
	assert_eq!(lookup.binding.target.id, "aidash.memory_lookup");
	assert_eq!(lookup.origin, BindingOrigin::Default);
	assert!(memory.next().is_none());
	agent.remove_default.push("memory_lookup".into());
	assert!(!targets(&agent.normalize().unwrap()).contains("memory_lookup"));
	let mut raw = serde_json::to_value(&agent).unwrap();
	raw["bindings"] = json!([{"kind":"memory","target":{"id":"learned","version":"1.0.0"}}]);
	assert!(AgentBindings::from_stored(raw).is_err());
}

#[test]
fn a_definition_cannot_redirect_its_pinned_capabilities_to_another_workspace() {
	let target = json!({"id":"read", "version":"1.2.0"});
	let mut raw = serde_json::to_value(agent()).unwrap();
	raw["bindings"] = json!([{"kind":"tool","target":target}]);
	AgentBindings::from_stored(raw.clone())
		.unwrap()
		.validate()
		.unwrap();
	raw["bindings"][0]["target"]["workspace_id"] = json!(uuid::Uuid::new_v4());
	assert!(AgentBindings::from_stored(raw).is_err());
}

#[rstest::rstest]
fn agent_config_rejects_removed_cluster_field() {
	let input = json!({"model":{"id":"model","version":"1.0.0"},"instructions":"Work on the Task.","cluster":null});
	let error = serde_json::from_value::<AgentBindings>(input).unwrap_err();
	assert!(error.to_string().contains("unknown field `cluster`"));
}
#[test]
fn legacy_and_mixed_schemas_are_rejected() {
	for field in [
		"core_capabilities",
		"allow_task_creation",
		"allow_workspace_retrieval",
		"allow_cross_conversation_memory",
		"tools",
		"skills",
		"knowledge_digest",
	] {
		let mut input = serde_json::to_value(agent()).unwrap();
		input[field] = json!(false);
		assert!(
			serde_json::from_value::<AgentBindings>(input).is_err(),
			"{field}"
		);
	}
	assert!(
		serde_json::from_value::<AgentBindings>(
			json!({"model":{"id":"model","version":"1.0.0"},"instructions":"old","exposure":{"version":"legacy@1"}})
		)
		.unwrap()
		.validate()
		.is_err()
	);
	assert!(
		serde_json::from_value::<AgentBindings>(
			json!({"model":{"id":"model","version":"1.0.0"},"instructions":"old"})
		)
		.unwrap()
		.validate()
		.is_err()
	);
}
#[test]
fn obsolete_compaction_default_is_rejected() {
	let mut definition = agent();
	definition.remove_default.push("compaction".into());
	assert!(definition.validate().is_err());
}

#[test]
fn normalization_records_trusted_origins_and_keeps_required_tools() {
	let mut agent = agent();
	agent
		.bindings
		.push(Binding::tool(QualifiedRef::builtin("file_read")));
	agent.remove_default.push("memory_lookup".into());
	let normalized = agent.normalize().unwrap();
	assert!(
		normalized
			.iter()
			.any(|b| b.origin == BindingOrigin::Required
				&& b.binding.kind == BindingKind::Tool
				&& b.binding.target.id == "aidash.candidate_submit")
	);
	assert_eq!(
		normalized
			.iter()
			.find(|b| b.binding.target.id == "aidash.file_read")
			.unwrap()
			.origin,
		BindingOrigin::Explicit
	);
	assert!(
		!normalized
			.iter()
			.any(|b| b.binding.target.id == "aidash.memory_lookup")
	);
	agent.remove_default.push("message_read".into());
	assert!(agent.normalize().is_err());
}

#[test]
fn recovery_rejects_a_changed_normalization() {
	let mut entry: Entry = serde_json::from_value(json!({
		"id":"agent","version":"1.0.0","kind":"agent",
		"name":{"en":"Agent"},"description":{"en":"Agent"},"config":agent()
	}))
	.unwrap();
	entry.normalize_agent().unwrap();
	entry.normalized_bindings().unwrap();
	entry.binding_normalization.as_mut().unwrap().bindings.pop();
	assert!(entry.normalized_bindings().is_err());
}

#[test]
fn narrowing_intersects_and_enforces_bounds_without_changing_facts() {
	let a: Narrowing = serde_json::from_value(json!({"allowed_hosts":["a.example","b.example"],"scope":{"recipient":["a","b"]},"limits":{"maximum_bytes":100}})).unwrap();
	let b: Narrowing = serde_json::from_value(
		json!({"allowed_hosts":["a.example"],"scope":{"recipient":["b"]},"limits":{"maximum_bytes":20}}),
	)
	.unwrap();
	let effective = a.intersect(&b).unwrap();
	let mut input = json!({"url":"https://a.example/path","recipient":"b"});
	effective.apply(&mut input).unwrap();
	assert_eq!(input["maximum_bytes"], 20);
	input["maximum_bytes"] = json!(21);
	assert!(effective.apply(&mut input).is_err());
	input["maximum_bytes"] = json!(20);
	input["url"] = json!("https://b.example/path");
	assert!(effective.apply(&mut input).is_err());
	assert!(serde_json::from_value::<Narrowing>(json!({"effect":"read_only"})).is_err());
}
#[test]
fn bound_skills_require_support_tools() {
	let mut agent = agent();
	let mut binding = Binding::tool(QualifiedRef {
		id: "skill".into(),
		version: "1.0.0".into(),
	});
	binding.kind = BindingKind::Skill;
	agent.bindings.push(binding);
	assert_eq!(
		agent
			.normalize()
			.unwrap()
			.iter()
			.filter(|b| b.origin == BindingOrigin::SkillSupport)
			.count(),
		1
	);
	agent.remove_default.push("skill_asset_read".into());
	assert!(agent.normalize().is_err());
}

#[test]
fn bundle_member_ids_are_unique_across_versions() {
	let member = QualifiedRef::builtin("file_read");
	for duplicate in [
		QualifiedRef {
			version: "2.0.0".into(),
			..member.clone()
		},
		member.clone(),
	] {
		assert!(
			BundleConfig {
				members: vec![member.clone(), duplicate]
			}
			.validate()
			.is_err()
		);
	}
	BundleConfig {
		members: vec![member, QualifiedRef::builtin("file_search")],
	}
	.validate()
	.unwrap();
}

#[rstest::rstest]
#[case::tool(BindingKind::Tool, true)]
#[case::bundle(BindingKind::Bundle, true)]
#[case::skill(BindingKind::Skill, false)]
fn concurrency_narrowing_requires_a_tool_or_bundle_binding(
	#[case] kind: BindingKind,
	#[case] accepted: bool,
) {
	// Arrange: a Binding of each kind, valid without the restriction.
	let mut binding = Binding::tool(QualifiedRef {
		id: "target".into(),
		version: "1.0.0".into(),
	});
	binding.kind = kind;
	binding.validate().unwrap();
	// Act
	binding.narrow = serde_json::from_value(json!({"concurrency":"sequential"})).unwrap();
	// Assert: only Bindings that bind Tools may lower their concurrency.
	assert_eq!(binding.validate().is_ok(), accepted);
}

fn deferred() -> AgentBindings {
	agent()
}
fn skill_binding() -> Binding {
	Binding {
		kind: BindingKind::Skill,
		..Binding::tool(QualifiedRef {
			id: "skill".into(),
			version: "1.0.0".into(),
		})
	}
}
fn targets(normalized: &[NormalizedBinding]) -> BTreeSet<String> {
	normalized
		.iter()
		.map(|b| b.binding.target.id.trim_start_matches("aidash.").to_owned())
		.collect()
}

#[test]
fn deferred_normalization_requires_exposure_tools_and_forbids_legacy_skill_tools() {
	let normalized = deferred().normalize().unwrap();
	let normalized_targets = targets(&normalized);
	for tool in EXPOSURE_TOOLS.iter().copied().chain([SKILL_ASSET_READ]) {
		assert!(normalized_targets.contains(tool), "{tool}");
	}
	for tool in SKILL_TOOLS {
		assert!(!normalized_targets.contains(*tool), "{tool}");
	}
	for binding in &normalized {
		let operation = binding.binding.target.id.trim_start_matches("aidash.");
		let required = REQUIRED_TOOLS.contains(&operation) || EXPOSURE_TOOLS.contains(&operation);
		assert_eq!(
			binding.origin == BindingOrigin::Required,
			required,
			"{operation}"
		);
	}
	let mut removed = deferred();
	removed.remove_default.push(EXPOSURE_TOOLS[0].into());
	assert!(removed.normalize().is_err());
	let mut removed = deferred();
	removed.remove_default.push("skill_read".into());
	assert!(removed.validate().is_err());
	let mut removed = deferred();
	removed.remove_default.push(SKILL_ASSET_READ.into());
	assert!(!targets(&removed.normalize().unwrap()).contains(SKILL_ASSET_READ));
}

#[test]
fn deferred_skills_require_skill_asset_read_as_support() {
	let mut agent = deferred();
	agent.bindings.push(skill_binding());
	let support = agent
		.normalize()
		.unwrap()
		.into_iter()
		.filter(|b| b.origin == BindingOrigin::SkillSupport)
		.map(|b| b.binding.target.id)
		.collect::<Vec<_>>();
	assert_eq!(support, [format!("aidash.{SKILL_ASSET_READ}")]);
	agent.remove_default.push(SKILL_ASSET_READ.into());
	assert!(agent.normalize().is_err());
}

#[test]
fn binding_exposure_requires_deferred_policy_and_exposable_kind() {
	let mut eager = skill_binding();
	eager.exposure = Some(BindingExposure::Eager);
	let mut agent = deferred();
	agent.bindings.push(eager.clone());
	agent.validate().unwrap();
	agent.exposure = Some(crate::exposure::ExposurePin::Retired(
		crate::exposure::RetiredExposure::Legacy {},
	));
	assert!(matches!(
		agent.validate(),
		Err(crate::Error::ExposureRetired(_))
	));
	agent.exposure = None;
	assert!(matches!(
		agent.validate(),
		Err(crate::Error::ExposureRetired(_))
	));
}

#[test]
fn skill_only_agent_requires_at_least_one_eager_skill() {
	let mut skill_only = deferred();
	skill_only.instructions.clear();
	assert!(skill_only.validate().is_err());

	let mut deferred_skill = skill_binding();
	deferred_skill.exposure = Some(BindingExposure::Deferred);
	skill_only.bindings.push(deferred_skill);
	assert!(skill_only.validate().is_err());

	skill_only.bindings[0].exposure = Some(BindingExposure::Eager);
	skill_only.validate().unwrap();
}

#[test]
fn retired_exposure_json_keeps_definition_bytes_and_refuses_execution() {
	let input = json!({
		"model": {"id": "model", "version": "1.0.0"},
		"instructions": "Work on the Task.",
		"bindings": [{
			"kind": "tool",
			"target": {"id": "aidash.file_read", "version": "1.0.0"},
			"alias": "read",
			"narrow": {}
		}],
		"remove_default": ["memory_lookup"]
	});
	let parsed: AgentBindings = serde_json::from_value(input.clone()).unwrap();
	assert_eq!(parsed.exposure, None);
	let encoded = serde_json::to_string(&parsed).unwrap();
	assert!(!encoded.contains("exposure"));
	assert!(crate::registry::execution_exposure(parsed.exposure).is_err());
	assert!(matches!(
		parsed.validate(),
		Err(crate::Error::ExposureRetired(_))
	));

	let mut legacy_pin = input.clone();
	legacy_pin["exposure"] = json!({"version": "legacy@1"});
	let parsed_legacy: AgentBindings = serde_json::from_value(legacy_pin).unwrap();
	assert!(
		crate::registry::execution_exposure(parsed_legacy.exposure)
			.unwrap_err()
			.contains("legacy@1")
	);

	let mut deferred = input;
	deferred["exposure"] = json!({"version": "deferred@1"});
	let config: crate::registry::AgentConfig = serde_json::from_value(deferred).unwrap();
	assert!(config.exposure_policy().unwrap().is_deferred());
	assert!(config.permits_builtin("capability_load"));
	assert!(config.permits_builtin(SKILL_ASSET_READ));
	assert!(!config.permits_builtin("skill_read"));
}

#[test]
fn declared_prompt_cache_survives_the_agent_settings_view() {
	// Arrange
	let mut input = serde_json::to_value(agent()).unwrap();
	assert!(input.get("prompt_cache").is_none());
	input["projection_version"] = json!("native");
	input["prompt_cache"] = json!("explicit");
	// Act
	let decoded: AgentBindings = serde_json::from_value(input.clone()).unwrap();
	let pinned = crate::registry::AgentConfig::from_definition(decoded).definition();
	// Assert
	assert_eq!(
		pinned.prompt_cache,
		Some(crate::projection::PromptCache::Explicit)
	);
	assert_eq!(serde_json::to_value(&pinned).unwrap(), input);
	input["prompt_cache"] = json!("automatic");
	assert!(serde_json::from_value::<AgentBindings>(input).is_err());
}

#[test]
fn omitted_rendering_pins_keep_the_definition_bytes() {
	// Arrange: no definition, digest or Binding snapshot written before #531
	// names a Harness Contract.
	let input = serde_json::to_value(agent()).unwrap();
	assert!(input.get("harness_contract").is_none());
	// Act
	let parsed: AgentBindings = serde_json::from_value(input.clone()).unwrap();
	let config = crate::registry::AgentConfig::from_definition(parsed);
	// Assert
	assert_eq!(config.projection_version, None);
	assert_eq!(config.harness_contract, None);
	assert_eq!(
		crate::registry::execution_contract(config.projection_version, config.harness_contract)
			.unwrap(),
		crate::harness_contract::HarnessContract::Structured5
	);
	assert_eq!(serde_json::to_value(config).unwrap(), input);
}

#[test]
fn unknown_harness_contract_versions_are_rejected() {
	let mut input = serde_json::to_value(agent()).unwrap();
	// structured@1 and structured@2 were removed by #532; nothing accepts them.
	for contract in ["structured@1", "structured@2", "structured@6"] {
		input["harness_contract"] = json!(contract);
		assert!(serde_json::from_value::<AgentBindings>(input.clone()).is_err());
	}
}

#[test]
fn retired_rendering_pins_keep_definition_bytes_and_refuse_execution() {
	let mut input = serde_json::to_value(agent()).unwrap();
	for (field, version) in [
		("projection_version", "legacy"),
		("projection_version", "ordered"),
		("harness_contract", "legacy@1"),
	] {
		input[field] = json!(version);
		let parsed: AgentBindings = serde_json::from_value(input.clone()).unwrap();
		assert_eq!(serde_json::to_value(&parsed).unwrap(), input);
		assert!(
			crate::registry::execution_contract(parsed.projection_version, parsed.harness_contract)
				.unwrap_err()
				.contains(version)
		);
		input.as_object_mut().unwrap().remove(field);
	}
}

#[test]
fn prompt_cache_ttl_round_trips_and_omission_keeps_digest_identical() {
	let base = agent();
	let base_json = serde_json::to_value(&base).unwrap();
	assert!(base_json.get("prompt_cache_ttl").is_none());
	let base_digest = crate::registry::rules::digest(&base_json);

	for (wire, expected) in [
		("auto", crate::projection::PromptCacheTtl::Auto),
		("5m", crate::projection::PromptCacheTtl::FiveMinutes),
		("1h", crate::projection::PromptCacheTtl::OneHour),
	] {
		let mut value = base_json.clone();
		value["prompt_cache_ttl"] = json!(wire);
		let decoded: AgentBindings = serde_json::from_value(value.clone()).unwrap();
		assert_eq!(decoded.prompt_cache_ttl, Some(expected));
		let round_tripped = crate::registry::AgentConfig::from_definition(decoded).definition();
		assert_eq!(serde_json::to_value(&round_tripped).unwrap(), value);
	}

	let mut invalid = base_json.clone();
	invalid["prompt_cache_ttl"] = json!("2h");
	assert!(serde_json::from_value::<AgentBindings>(invalid).is_err());
	assert_eq!(
		crate::registry::rules::digest(&serde_json::to_value(&base).unwrap()),
		base_digest
	);
}
