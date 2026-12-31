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

#[test]
fn a_narrowed_tool_refuses_what_it_cannot_check() {
	let narrowing =
		|value: serde_json::Value| -> Narrowing { serde_json::from_value(value).unwrap() };
	let refused = |narrowing: &Narrowing, mut input: serde_json::Value| {
		narrowing.apply(&mut input).unwrap_err().to_string()
	};
	assert!(refused(&Narrowing::default(), json!([])).contains("must be an object"));
	let hosts = narrowing(json!({"allowed_hosts": ["a.example"]}));
	assert!(refused(&hosts, json!({})).contains("requires a URL"));
	assert!(refused(&hosts, json!({"url": "not a url"})).contains("requires a URL"));
	let nested = narrowing(json!({"scope": {"/target/id": ["a"]}}));
	nested.apply(&mut json!({"target": {"id": "a"}})).unwrap();
	assert!(refused(&nested, json!({"target": {"id": "b"}})).contains("exceeds Binding scope"));
	let limit = narrowing(json!({"limits": {"count": 3}}));
	assert!(refused(&limit, json!({"count": "2"})).contains("exceeds Binding limit"));
}

#[test]
fn two_narrowings_must_leave_something_to_do() {
	let narrowing =
		|value: serde_json::Value| -> Narrowing { serde_json::from_value(value).unwrap() };
	let tool = |zone: &str| {
		narrowing(json!({"provider_tool": {"max_tool_calls": 1, "parameters": {"timezone": zone}}}))
	};
	let kept = tool("UTC").intersect(&Narrowing::default()).unwrap();
	assert_eq!(kept, tool("UTC"));
	assert_eq!(Narrowing::default().intersect(&kept).unwrap(), kept);
	assert!(tool("UTC").intersect(&tool("Asia/Tokyo")).is_err());
	for (left, right) in [
		(
			json!({"allowed_hosts": ["a.example"]}),
			json!({"allowed_hosts": ["b.example"]}),
		),
		(
			json!({"scope": {"to": ["a"]}}),
			json!({"scope": {"to": ["b"]}}),
		),
		(json!({"limits": {"count": 0}}), json!({})),
	] {
		let refused = narrowing(left).intersect(&narrowing(right)).unwrap_err();
		assert!(
			refused.to_string().contains("empty intersection"),
			"{refused}"
		);
	}
}

#[test]
fn each_binding_kind_takes_only_its_own_fields() {
	let binding = |kind: &str, extra: serde_json::Value| -> Binding {
		let mut value = json!({"kind": kind, "target": {"id": "thing", "version": "1.0.0"}});
		for (key, field) in extra.as_object().unwrap() {
			value[key] = field.clone();
		}
		serde_json::from_value(value).unwrap()
	};
	for kind in [BindingKind::Tool, BindingKind::Bundle, BindingKind::Skill] {
		let plain = binding(kind.as_str(), json!({}));
		assert_eq!(plain.kind, kind);
		plain.validate().unwrap();
	}
	binding("bundle", json!({"members": ["a", "b"]}))
		.validate()
		.unwrap();
	let provider = json!({"narrow": {"provider_tool": {"max_tool_calls": 1, "parameters": {}}}});
	for (kind, extra) in [
		("skill", provider),
		("skill", json!({"narrow": {"concurrency": "sequential"}})),
		("skill", json!({"alias": "reader"})),
		("bundle", json!({"alias": "reader"})),
		("tool", json!({"alias": "not an alias"})),
		("tool", json!({"members": ["a"]})),
		("bundle", json!({"members": ["a", "a"]})),
		(
			"tool",
			json!({"target": {"id": "thing", "version": "latest"}}),
		),
		(
			"tool",
			json!({"target": {"id": "-thing", "version": "1.0.0"}}),
		),
	] {
		assert!(
			binding(kind, extra.clone()).validate().is_err(),
			"{kind} {extra}"
		);
	}
}

#[test]
fn release_owned_agents_may_miss_only_their_own_optional_tools() {
	use builtin_agents::*;
	let agent = |id: &str, version: &str| QualifiedRef {
		id: id.into(),
		version: version.into(),
	};
	for id in IDS {
		let current = agent(id, VERSION);
		let connectors: Vec<_> = connector_targets(&current).collect();
		assert!(
			connectors
				.iter()
				.all(|target| optional_tool(&current, target)),
			"{id}"
		);
		assert_eq!(connector_targets(&agent(id, "9.0.0")).count(), 0, "{id}");
		for (operation, version) in sandbox_tools(id) {
			let target = agent(&format!("aidash.{operation}"), version);
			assert!(optional_tool(&current, &target), "{id} {operation}");
			assert!(
				!optional_tool(&agent(id, "9.0.0"), &target),
				"{id} {operation}"
			);
		}
		assert!(!optional_tool(
			&current,
			&agent("aidash.message_post", "1.0.0")
		));
		assert!(!optional_tool(&current, &agent("other.shell", "1.1.0")));
	}
	let secretary = agent("aidash.secretary", VERSION);
	let mail = agent("aidash.preinstalled.gmail_create_draft", "1.0.0");
	assert!(optional_tool(&secretary, &mail));
	assert!(!optional_tool(&agent("aidash.researcher", VERSION), &mail));
	assert!(optional_page(
		&agent("aidash.researcher", VERSION),
		&page_target()
	));
	assert!(!optional_page(&secretary, &page_target()));
	// Starting a job makes its poll and cancel operations optional too.
	for (id, operation, optional) in [
		("aidash.developer", "shell_poll", true),
		("aidash.developer", "python_poll", false),
		("aidash.data-analyst", "python_cancel", true),
		("aidash.document-maker", "document_poll", true),
		("aidash.document-maker", "shell_cancel", false),
	] {
		let target = agent(&format!("aidash.{operation}"), "1.0.0");
		assert_eq!(
			optional_tool(&agent(id, VERSION), &target),
			optional,
			"{id} {operation}"
		);
	}
	let runner = agent(SCRIPT_RUNNER_ID, SCRIPT_RUNNER_VERSION);
	assert!(optional_tool(
		&runner,
		&agent("aidash.python_poll", "1.0.0")
	));
}
