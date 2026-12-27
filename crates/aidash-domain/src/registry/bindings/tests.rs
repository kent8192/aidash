use super::*;
use serde_json::{Value, json};

#[test]
fn reference_embedding_is_an_immutable_agent_definition_dependency() {
	let entry: Entry = serde_json::from_value(json!({"id":"agent","version":"1.0.0","kind":"agent","name":{"en":"Agent"},"description":{"en":"Agent"},"config":{"model":{"id":"model","version":"1.0.0"},"instructions":"Work","exposure":{"version":"deferred@1"},"reference_embedding":{"id":"image-embedding","version":"2.0.0"}}})).unwrap();
	let root = QualifiedRef {
		registry_deployment: "aidash://node-a".into(),
		id: "agent".into(),
		version: "1.0.0".into(),
	};
	let references = definition_references(&root, &entry).unwrap();
	assert!(
		references
			.iter()
			.any(|(reference, kind)| reference.id == "image-embedding"
				&& reference.version == "2.0.0"
				&& kind == "embedding")
	);
	let mut config = entry.config;
	assert!(
		crate::registry::rules::overlay_config(&mut config, &json!({"reference_embedding":null}))
			.is_err()
	);
}

mod agent_plugins;

fn agent() -> AgentBindings {
	serde_json::from_value(
		json!({"model":{"id":"model","version":"1.0.0"},"instructions":"Work on the Task.","exposure":{"version":"deferred@1"}}),
	)
	.unwrap()
}

#[test]
fn built_in_memory_is_default_and_a_custom_provider_is_refused() {
	let node = "aidash://node-a";
	let mut config = agent();
	let defaults = config.normalize(node).unwrap();
	let memories: Vec<_> = defaults
		.iter()
		.filter(|binding| binding.binding.kind == BindingKind::Memory)
		.collect();
	assert_eq!(memories.len(), 1);
	assert_eq!(memories[0].binding.target.id, "aidash.memory");
	assert_eq!(memories[0].binding.target.version, "1.0.0");
	assert_eq!(memories[0].origin, BindingOrigin::Default);
	config.bindings.push(Binding {
		kind: BindingKind::Memory,
		target: QualifiedRef {
			registry_deployment: node.into(),
			id: "custom-memory".into(),
			version: "1.0.0".into(),
		},
		alias: None,
		narrow: Narrowing::default(),
		members: vec![],
		exposure: None,
	});
	assert!(matches!(
		config.normalize(node),
		Err(crate::Error::Invalid(_))
	));
}

#[test]
fn builtin_memory_algorithms_are_internal_but_custom_provider_roles_are_dependencies() {
	let entry = memory_defaults::definitions()
		.unwrap()
		.into_iter()
		.find(|entry| entry.kind == "memory")
		.unwrap();
	let identity = QualifiedRef::builtin("aidash://node-a", "memory");
	let references = definition_references(&identity, &entry).unwrap();
	assert!(
		!references
			.iter()
			.any(|(_, kind)| kind == "reranker" || kind == "tokenizer")
	);
	// Runs keep the bytes of the release that admitted them.
	let mut pinned = entry.clone();
	pinned.config["context_source"]["query"] = json!("task-inputs@1");
	assert_eq!(
		definition_references(&identity, &pinned).unwrap(),
		references
	);
	pinned.config["policy"]["bounds"]["max_model_tokens"] = json!(65_536);
	pinned.config["policy"]["bounds"]["max_cost_micros"] = json!(1_000_000);
	assert_eq!(
		definition_references(&identity, &pinned).unwrap(),
		references
	);
	// No release shipped these bytes, so nothing excuses the retired policy.
	pinned.config["policy"]["bounds"]["max_cost_micros"] = json!(99);
	assert!(
		definition_references(&identity, &pinned)
			.unwrap_err()
			.to_string()
			.contains("task-inputs@1")
	);
	pinned.config["context_source"]["query"] = json!("accepted-inputs-first@1");
	assert!(
		definition_references(&identity, &pinned)
			.unwrap()
			.iter()
			.any(|(_, kind)| kind == "tokenizer")
	);
	let mut custom = entry.clone();
	custom.id = "tenant.memory".into();
	let references = definition_references(&identity, &custom).unwrap();
	assert!(
		references
			.iter()
			.any(|(target, kind)| target.id == memory_defaults::RERANKER_ID && kind == "reranker")
	);
	assert!(
		references
			.iter()
			.any(|(target, kind)| target.id == memory_defaults::TOKENIZER_ID && kind == "tokenizer")
	);
}

#[test]
fn agent_model_roles_do_not_add_registry_dependencies() {
	let mut policy: Value = serde_json::from_str(include_str!(
		"../../../../../tests/fixtures/native_memory_policy_baseline.json"
	))
	.unwrap();
	for role in ["extraction", "derivation", "reflection"] {
		policy[role] = json!("agent_model");
	}
	policy["embedding"] = Value::Null;
	policy["reranker"] = json!({"id":"rrf","version":"1.0.0"});
	policy["tokenizer"] = json!({"id":"utf8","version":"1.0.0"});
	let entry: Entry = serde_json::from_value(json!({"id":"memory","version":"1.0.0","kind":"memory","name":{"en":"Memory"},"description":{"en":"Memory"},"config":{"engine":"hindsight_rust","policy":policy}})).unwrap();
	let identity = QualifiedRef {
		registry_deployment: "aidash://node-a".into(),
		id: "memory".into(),
		version: "1.0.0".into(),
	};
	let refs = definition_references(&identity, &entry).unwrap();
	assert_eq!(
		refs.iter()
			.map(|(reference, kind)| (reference.id.as_str(), kind.as_str()))
			.collect::<Vec<_>>(),
		vec![("rrf", "reranker"), ("utf8", "tokenizer")]
	);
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
	agent.bindings.push(Binding::tool(QualifiedRef::builtin(
		"aidash://node-a",
		"file_read",
	)));
	agent.remove_default.push("memory_amend".into());
	let normalized = agent.normalize("aidash://node-a").unwrap();
	assert_eq!(
		normalized
			.iter()
			.filter(|b| b.origin == BindingOrigin::Required && b.binding.kind == BindingKind::Tool)
			.count(),
		7
	);
	assert!(
		normalized
			.iter()
			.any(|b| b.origin == BindingOrigin::Required
				&& b.binding.kind == BindingKind::Tool
				&& b.binding.target.id == "aidash.task_outcome")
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
			.any(|b| b.binding.target.id == "aidash.memory_amend")
	);
	agent.remove_default.push("workspace_read".into());
	assert!(agent.normalize("aidash://node-a").is_err());
}

/// Saved pins that resolve to a later version: `workspace_wait` and
/// `human_request` 1.1.0 only add inputs.
fn with_current_versions(mut bindings: Vec<NormalizedBinding>) -> Vec<NormalizedBinding> {
	for item in &mut bindings {
		item.binding.target.version = match item.binding.target.id.as_str() {
			"aidash.workspace_wait"
			| "aidash.human_request"
			| "aidash.capability_search"
			| "aidash.capability_describe"
			| "aidash.capability_load"
			| "aidash.skill_asset_read" => "1.1.0",
			_ => continue,
		}
		.into();
	}
	bindings
}

#[test]
fn existing_agent_normalization_keeps_its_original_system_bindings() {
	let config = agent();
	let old = config.normalize_mode("aidash://node-a", 1, true).unwrap();
	let mut entry: Entry = serde_json::from_value(json!({"id":"agent","version":"1.0.0","kind":"agent","name":{"en":"Agent"},"description":{"en":"Agent"},"config":config})).unwrap();
	entry.binding_normalization = Some(AgentNormalization {
		schema_version: BINDING_SCHEMA,
		registry_deployment: "aidash://node-a".into(),
		bindings: old.clone(),
	});
	assert_eq!(
		entry.normalized_bindings("aidash://node-a").unwrap(),
		with_current_versions(old)
	);
	entry.version = "1.1.0".into();
	entry.normalize_agent("aidash://node-a").unwrap();
	// A new version binds today's defaults: the Thread tools (#1008).
	let current = entry.normalized_bindings("aidash://node-a").unwrap();
	assert!(
		current
			.iter()
			.any(|b| b.binding.target.id == "aidash.thread_search")
	);
	assert!(current.iter().any(
		|b| b.binding.target.id == "aidash.thread_read" && b.binding.target.version == "1.2.0"
	));
}

#[test]
fn historical_agent_normalization_remains_valid_and_tampering_is_rejected() {
	let node = "aidash://node-a";
	let config = agent();
	let old = config.normalize_mode(node, 1, true).unwrap();
	let mut entry: Entry = serde_json::from_value(json!({"id":"agent","version":"1.0.0","kind":"agent","name":{"en":"Agent"},"description":{"en":"Agent"},"schema":{},"config":config})).unwrap();
	entry.binding_normalization = Some(AgentNormalization {
		schema_version: BINDING_SCHEMA,
		registry_deployment: node.into(),
		bindings: old.clone(),
	});
	assert!(!entry.supports_thread_attachment_selection(node).unwrap());
	let mut current = entry.clone();
	current.binding_normalization = None;
	current.normalize_agent(node).unwrap();
	assert!(current.supports_thread_attachment_selection(node).unwrap());
	assert_eq!(
		entry.normalized_bindings(node).unwrap(),
		with_current_versions(old.clone())
	);
	assert!(
		!old.iter()
			.any(|binding| binding.binding.target.id == "aidash.attachment_copy")
	);
	assert!(
		config
			.normalize(node)
			.unwrap()
			.iter()
			.any(|binding| binding.binding.target.id == "aidash.attachment_copy")
	);
	entry.binding_normalization.as_mut().unwrap().bindings.pop();
	assert!(entry.normalized_bindings(node).is_err());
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
fn an_explicit_source_does_not_restore_removed_memory_tools() {
	let node = "aidash://node-a";
	let mut config = agent();
	config.bindings.push(Binding {
		kind: BindingKind::Source,
		target: QualifiedRef {
			registry_deployment: node.into(),
			id: "retrieval".into(),
			version: "1.0.0".into(),
		},
		alias: None,
		narrow: Narrowing::default(),
		members: vec![],
		exposure: None,
	});
	let built_in_memory = ["memory_list", "memory_grep", "memory_read", "memory_amend"];
	config
		.remove_default
		.extend(built_in_memory.iter().map(|tool| (*tool).to_owned()));
	let normalized = config.normalize(node).unwrap();
	assert!(
		normalized
			.iter()
			.any(|binding| binding.binding.target.id == "retrieval")
	);
	for tool in built_in_memory {
		assert!(
			!normalized
				.iter()
				.any(|binding| binding.binding.target.id == format!("aidash.{tool}")),
			"{tool}"
		);
	}
}

#[test]
fn memory_builtins_stay_default_bindings_and_may_be_explicit() {
	let built_in_memory = ["memory_list", "memory_grep", "memory_read", "memory_amend"];
	let memory_tools = |agent: &AgentBindings| -> Vec<BindingOrigin> {
		agent
			.normalize("aidash://node-a")
			.unwrap()
			.into_iter()
			.filter(|b| {
				built_in_memory
					.iter()
					.any(|tool| b.binding.target.id == format!("aidash.{tool}"))
			})
			.map(|b| b.origin)
			.collect()
	};
	let mut agent = agent();
	// Internal Preinstalled memory tools (ADR 0241) are seeded via the Tenant
	// Registry / MemoryGroup rather than DEFAULT_TOOLS in AgentBindings::normalize.
	assert_eq!(memory_tools(&agent), vec![]);
	let explicit = Binding::tool(QualifiedRef::builtin("aidash://node-a", "memory_read"));
	agent.bindings.push(explicit.clone());
	agent.validate().unwrap();
	assert_eq!(memory_tools(&agent), vec![BindingOrigin::Explicit]);
	agent.bindings.clear();
	agent.remove_default.push("memory_read".into());
	assert_eq!(memory_tools(&agent), vec![]);
}
#[test]
fn only_a_memory_definition_without_schema_version_is_a_memory_provider() {
	use super::memory_provider;
	assert!(memory_provider(
		"memory",
		&json!({"engine":"hindsight_rust"})
	));
	for adapter in ["semantic_memory", "conversation_memory"] {
		assert!(!memory_provider(
			"memory",
			&json!({"schema_version":1,"source":{"adapter":adapter}})
		));
	}
	assert!(!memory_provider(
		"source",
		&json!({"memory":{"id":"m","version":"1.0.0"}})
	));
}
#[test]
fn bound_skills_require_support_tools() {
	let mut agent = agent();
	let mut binding = Binding::tool(QualifiedRef {
		registry_deployment: "aidash://node-a".into(),
		id: "skill".into(),
		version: "1.0.0".into(),
	});
	binding.kind = BindingKind::Skill;
	agent.bindings.push(binding);
	assert_eq!(
		agent
			.normalize("aidash://node-a")
			.unwrap()
			.iter()
			.filter(|b| b.origin == BindingOrigin::SkillSupport)
			.count(),
		1
	);
	agent.remove_default.push("skill_asset_read".into());
	assert!(agent.normalize("aidash://node-a").is_err());
}

#[test]
fn bundle_member_ids_are_unique_across_versions_and_nodes() {
	let member = QualifiedRef::builtin("aidash://node-a", "file_read");
	for duplicate in [
		QualifiedRef {
			version: "2.0.0".into(),
			..member.clone()
		},
		QualifiedRef {
			registry_deployment: "aidash://node-b".into(),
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
		members: vec![
			member,
			QualifiedRef::builtin("aidash://node-b", "file_search"),
		],
	}
	.validate()
	.unwrap();
}

#[rstest::rstest]
#[case::tool(BindingKind::Tool, true)]
#[case::bundle(BindingKind::Bundle, true)]
#[case::skill(BindingKind::Skill, false)]
#[case::memory(BindingKind::Memory, false)]
#[case::source(BindingKind::Source, false)]
#[case::decider(BindingKind::Decider, false)]
fn concurrency_narrowing_requires_a_tool_or_bundle_binding(
	#[case] kind: BindingKind,
	#[case] accepted: bool,
) {
	// Arrange: a Binding of each kind, valid without the restriction.
	let mut binding = Binding::tool(QualifiedRef {
		registry_deployment: "aidash://node-a".into(),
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
			registry_deployment: "aidash://node-a".into(),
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
	let normalized = deferred().normalize("aidash://node-a").unwrap();
	let normalized_targets = targets(&normalized);
	for tool in EXPOSURE_TOOLS.iter().copied().chain([SKILL_ASSET_READ]) {
		assert!(normalized_targets.contains(tool), "{tool}");
	}
	for tool in SKILL_TOOLS {
		assert!(!normalized_targets.contains(*tool), "{tool}");
	}
	for binding in &normalized {
		let operation = binding.binding.target.id.trim_start_matches("aidash.");
		let required = REQUIRED_TOOLS.contains(&operation)
			|| EXPOSURE_TOOLS.contains(&operation)
			|| binding.binding.target.id == source_defaults::WORKSPACE_OBSERVATION_ID;
		assert_eq!(
			binding.origin == BindingOrigin::Required,
			required,
			"{operation}"
		);
	}
	let mut removed = deferred();
	removed.remove_default.push(EXPOSURE_TOOLS[0].into());
	assert!(removed.normalize("aidash://node-a").is_err());
	let mut removed = deferred();
	removed.remove_default.push("skill_read".into());
	assert!(removed.validate().is_err());
	let mut removed = deferred();
	removed.remove_default.push(SKILL_ASSET_READ.into());
	assert!(!targets(&removed.normalize("aidash://node-a").unwrap()).contains(SKILL_ASSET_READ));
}

#[test]
fn deferred_skills_require_skill_asset_read_as_support() {
	let mut agent = deferred();
	agent.bindings.push(skill_binding());
	let support = agent
		.normalize("aidash://node-a")
		.unwrap()
		.into_iter()
		.filter(|b| b.origin == BindingOrigin::SkillSupport)
		.map(|b| b.binding.target.id)
		.collect::<Vec<_>>();
	assert_eq!(support, [format!("aidash.{SKILL_ASSET_READ}")]);
	agent.remove_default.push(SKILL_ASSET_READ.into());
	assert!(agent.normalize("aidash://node-a").is_err());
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
	let mut agent = deferred();
	agent.bindings.push(Binding {
		kind: BindingKind::Memory,
		..eager
	});
	assert!(agent.validate().is_err());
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
			"target": {"registry_deployment": "aidash://node-a", "id": "aidash.file_read", "version": "1.0.0"},
			"alias": "read",
			"narrow": {}
		}],
		"remove_default": ["memory_amend"]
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
		crate::harness_contract::HarnessContract::Structured4
	);
	assert_eq!(serde_json::to_value(config).unwrap(), input);
}

#[test]
fn unknown_harness_contract_versions_are_rejected() {
	let mut input = serde_json::to_value(agent()).unwrap();
	// structured@1 and structured@2 were removed by #532; nothing accepts them.
	for contract in ["structured@1", "structured@2", "structured@5"] {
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
fn a_workbench_test_excludes_only_the_schedule_tools() {
	// Arrange: one Schedule tool and one other default tool.
	let bound = |operation: &str| {
		let descriptor =
			crate::tool::providers::core_descriptor("aidash://node-a", operation).unwrap();
		let definition: Entry = serde_json::from_value(json!({"id":operation,"version":"1.0.0","kind":"tool","name":{"en":operation},"description":{"en":operation},"config":descriptor})).unwrap();
		ResolvedBinding {
			identity: QualifiedRef {
				registry_deployment: "aidash://node-a".into(),
				id: operation.into(),
				version: "1.0.0".into(),
			},
			definition,
			digest: String::new(),
			origin: BindingOrigin::Default,
			alias: Some(operation.into()),
			narrow: Default::default(),
			installation: None,
			provider_contract_digest: None,
			provider_implementation: None,
			excluded_reason: None,
		}
	};
	let snapshot = BindingSnapshot {
		task_model: None,
		schema_version: 1,
		agent: QualifiedRef {
			registry_deployment: "aidash://node-a".into(),
			id: "agent".into(),
			version: "1.0.0".into(),
		},
		remote: false,
		bindings: vec![bound("duty_create"), bound("task_create")],
		definitions: vec![],
		agent_plugins: vec![],
	};
	// Act
	let tested = snapshot.for_workbench_test();
	// Assert
	assert_eq!(
		tested.bindings[0].excluded_reason.as_deref(),
		Some(WORKBENCH_SCHEDULE_EXCLUSION)
	);
	assert_eq!(tested.bindings[1].excluded_reason, None);
}

#[test]
fn an_agent_normalized_before_the_schedule_tools_loads_without_them() {
	// Arrange: today's defaults as stored before #557 added the four
	// Schedule tools, and a #640-era (mode 2) normalization.
	let node = "aidash://node-a";
	let config = agent();
	let schedule_tool = |binding: &NormalizedBinding| {
		SCHEDULE_TOOLS
			.iter()
			.any(|tool| binding.binding.target == QualifiedRef::builtin(node, tool))
	};
	// Before #745 too, so its file tools are at 1.0.0 (set 6).
	let mut saved = config.normalize_mode(node, 6, true).unwrap();
	assert_eq!(saved.iter().filter(|b| schedule_tool(b)).count(), 4);
	saved.retain(|binding| !schedule_tool(binding));
	let mut entry: Entry = serde_json::from_value(json!({"id":"agent","version":"1.0.0","kind":"agent","name":{"en":"Agent"},"description":{"en":"Agent"},"config":config})).unwrap();
	entry.binding_normalization = Some(AgentNormalization {
		schema_version: BINDING_SCHEMA,
		registry_deployment: node.into(),
		bindings: saved,
	});

	// Act
	let resolved = entry.normalized_bindings(node).unwrap();
	let historical = config.normalize_mode(node, 2, true).unwrap();

	// Assert: what it pinned stands; no historical set has the new tools.
	assert!(!resolved.iter().any(schedule_tool));
	assert!(!historical.iter().any(schedule_tool));
}

#[test]
fn an_agent_normalized_before_playbooks_resolves_its_duty_tools_at_today_s_version() {
	// Arrange: today's defaults as stored before #1497 moved duty_create and
	// duty_update from 1.2.0 to 1.3.0.
	let node = "aidash://node-a";
	let config = agent();
	let today = config.normalize(node).unwrap();
	let duty = |binding: &NormalizedBinding| {
		matches!(
			binding.binding.target.id.as_str(),
			"aidash.duty_create" | "aidash.duty_update"
		)
	};
	let mut saved = today.clone();
	for item in saved.iter_mut().filter(|item| duty(item)) {
		item.binding.target.version = "1.2.0".into();
	}
	assert_eq!(saved.iter().filter(|b| duty(b)).count(), 2);
	let mut entry: Entry = serde_json::from_value(json!({"id":"agent","version":"1.0.0","kind":"agent","name":{"en":"Agent"},"description":{"en":"Agent"},"config":config})).unwrap();
	entry.binding_normalization = Some(AgentNormalization {
		schema_version: BINDING_SCHEMA,
		registry_deployment: node.into(),
		bindings: saved,
	});

	// Act
	let resolved = entry.normalized_bindings(node).unwrap();

	// Assert: the Agent still loads, with the Duty tools at 1.3.0.
	assert_eq!(resolved, today);
}

#[test]
fn an_agent_normalized_before_the_execution_pod_keeps_its_1_0_0_file_tools() {
	// Arrange: the defaults before #1008 (set 7), schedule tools included, as
	// stored before #745 moved file_read, file_search and attachment_copy to
	// 1.0.1.
	let node = "aidash://node-a";
	let config = agent();
	let today = config.normalize_mode(node, 7, true).unwrap();
	let mut saved = today.clone();
	for item in &mut saved {
		if POD_FILE_TOOLS
			.iter()
			.any(|tool| item.binding.target.id == QualifiedRef::builtin(node, tool).id)
		{
			item.binding.target.version = "1.0.0".into();
		}
	}
	assert_ne!(saved, today);
	let mut entry: Entry = serde_json::from_value(json!({"id":"agent","version":"1.0.0","kind":"agent","name":{"en":"Agent"},"description":{"en":"Agent"},"config":config})).unwrap();
	entry.binding_normalization = Some(AgentNormalization {
		schema_version: BINDING_SCHEMA,
		registry_deployment: node.into(),
		bindings: saved.clone(),
	});

	// Act
	let resolved = entry.normalized_bindings(node).unwrap();

	// Assert: the pinned 1.0.0 file tools and the later 1.0.1 set still resolve.
	assert_eq!(resolved, saved);
	let file_read = |bindings: &[NormalizedBinding]| {
		bindings
			.iter()
			.find(|b| b.binding.target.id == "aidash.file_read")
			.unwrap()
			.binding
			.target
			.version
			.clone()
	};
	assert_eq!(file_read(&resolved), "1.0.0");
	assert_eq!(file_read(&today), "1.0.1");
	assert_eq!(file_read(&config.normalize(node).unwrap()), "1.3.0");
}

#[test]
fn an_agent_normalized_before_attachment_image_search_binds_the_1_1_0_tools() {
	// Arrange: a normalization saved between image retrieval (#639) and
	// Thread Attachment image search (#622 part 2), as it was stored then
	// (the defaults before #1008, set 7).
	let node = "aidash://node-a";
	let config = agent();
	let mut saved = config.normalize_mode(node, 7, true).unwrap();
	for item in &mut saved {
		match item.binding.target.id.as_str() {
			"aidash.workspace_message" => item.binding.target.version = "1.0.1".into(),
			"aidash.workspace_search" => item.binding.target.version = "1.0.0".into(),
			_ => {}
		}
	}
	let version = |bindings: &[NormalizedBinding], id: &str| {
		bindings
			.iter()
			.find(|binding| binding.binding.target.id == id)
			.map(|binding| binding.binding.target.version.clone())
	};
	let mut entry: Entry = serde_json::from_value(json!({"id":"agent","version":"1.0.0","kind":"agent","name":{"en":"Agent"},"description":{"en":"Agent"},"config":config})).unwrap();
	entry.binding_normalization = Some(AgentNormalization {
		schema_version: BINDING_SCHEMA,
		registry_deployment: node.into(),
		bindings: saved.clone(),
	});

	// Act
	let resolved = entry.normalized_bindings(node).unwrap();

	// Assert: the two tools move to 1.1.0; workspace_read keeps its pin.
	assert_eq!(
		version(&resolved, "aidash.workspace_message").as_deref(),
		Some("1.1.0")
	);
	assert_eq!(
		version(&resolved, "aidash.workspace_search").as_deref(),
		Some("1.1.0")
	);
	assert_eq!(
		version(&resolved, "aidash.workspace_read"),
		version(&saved, "aidash.workspace_read")
	);
	entry.binding_normalization.as_mut().unwrap().bindings.pop();
	assert!(entry.normalized_bindings(node).is_err());
}

#[test]
fn an_agent_from_before_image_retrieval_binds_thread_message_1_1_0() {
	// Arrange: the #640-era defaults (mode 2) with workspace_message 1.0.1.
	let node = "aidash://node-a";
	let config = agent();
	let mut saved = config.normalize_mode(node, 2, true).unwrap();
	for item in &mut saved {
		if item.binding.target.id == "aidash.workspace_message" {
			item.binding.target.version = "1.0.1".into();
		}
	}
	let mut entry: Entry = serde_json::from_value(json!({"id":"agent","version":"1.0.0","kind":"agent","name":{"en":"Agent"},"description":{"en":"Agent"},"config":config})).unwrap();
	entry.binding_normalization = Some(AgentNormalization {
		schema_version: BINDING_SCHEMA,
		registry_deployment: node.into(),
		bindings: saved,
	});

	// Act
	let resolved = entry.normalized_bindings(node).unwrap();

	// Assert
	let message = resolved
		.iter()
		.find(|item| item.binding.target.id == "aidash.workspace_message")
		.unwrap();
	assert_eq!(message.binding.target.version, "1.1.0");
	let read = resolved
		.iter()
		.find(|item| item.binding.target.id == "aidash.workspace_read")
		.unwrap();
	assert_eq!(read.binding.target.version, "1.0.1");
	assert!(
		!resolved
			.iter()
			.any(|item| item.binding.target.id == "aidash.workspace_search")
	);
}

#[test]
fn preinstalled_memory_exclusions_apply_to_lookup_and_edit_switches() {
	use crate::tool::preinstalled::disabled;
	let id = QualifiedRef::builtin("aidash://node-a", "agent");
	let mut config = agent();
	assert!(!config.memory_lookup_disabled(&[]));
	assert!(!config.memory_edit_disabled(&[]));
	for (name, lookup) in [
		("aidash.memory_lookup", true),
		("memory_read", true),
		("aidash.memory_edit", false),
		("memory_amend", false),
	] {
		config.exposure = Some(crate::exposure::ExposurePin::Active(
			ExposurePolicy::Deferred,
		));
		config.remove_default = vec![name.into()];
		config.validate().unwrap();
		assert_eq!(config.memory_lookup_disabled(&[]), lookup);
		assert_eq!(config.memory_edit_disabled(&[]), !lookup);
		let defaults = config.internal_memory_defaults(&id);
		assert_eq!(defaults.len(), if lookup { 1 } else { 3 });
		assert!(
			defaults
				.iter()
				.all(|binding| (binding.binding.target.id == "aidash.memory_amend") == lookup)
		);
	}
	for switch in [
		"aidash.memory_lookup",
		"aidash.memory_list",
		"aidash.memory_grep",
		"aidash.memory_read",
	] {
		let tenant = [switch.to_string()];
		assert!(agent().memory_lookup_disabled(&tenant));
		assert!(!agent().memory_edit_disabled(&tenant));
		assert!(disabled("aidash.memory_list", &tenant));
		assert!(disabled("aidash.memory_grep", &tenant));
		assert!(disabled("aidash.memory_read", &tenant));
		assert!(!disabled("aidash.memory_amend", &tenant));
	}
}

#[test]
fn home_participant_lookup_follows_the_current_internal_memory_bindings() {
	use crate::tool::{conductor, preinstalled::MEMORY_LOOKUP};

	let node = "aidash://node-a";
	let id = QualifiedRef::builtin(node, "agent");
	let mut config = agent();
	config.exposure = None;
	assert!(config.participant_lookups(&id, &[]).is_empty());
	config.exposure = Some(serde_json::from_value(json!({"version":"deferred@1"})).unwrap());
	let tools: Vec<_> = MEMORY_LOOKUP
		.iter()
		.map(|operation| QualifiedRef::builtin(node, operation))
		.collect();
	assert_eq!(config.participant_lookups(&id, &[]), tools);
	config.remove_default = vec!["memory_edit".into()];
	assert_eq!(
		config.participant_lookups(&id, &["aidash.memory_amend".into()]),
		tools
	);
	let conductor = QualifiedRef {
		id: conductor::ID.into(),
		version: conductor::VERSION.into(),
		..id.clone()
	};
	assert!(config.participant_lookups(&conductor, &[]).is_empty());
	// A single narrowed read alongside the default list and grep cannot
	// authorize a bank mapping that also permits Personal reads.
	let mut restricted = config.clone();
	let mut read = Binding::tool(QualifiedRef::builtin(node, "memory_read"));
	read.narrow
		.scope
		.insert("scope".into(), ["node".into()].into());
	restricted.bindings.push(read);
	assert!(restricted.participant_lookups(&id, &[]).is_empty());
	for target in &tools {
		let mut binding = Binding::tool(target.clone());
		binding.alias = Some(format!("lookup_{}", config.bindings.len()));
		config.bindings.push(binding);
	}
	assert_eq!(config.participant_lookups(&id, &[]), tools);
	for removed in ["memory_lookup", "memory_read", "aidash.memory_grep"] {
		assert!(
			config
				.participant_lookups(&id, &[removed.into()])
				.is_empty()
		);
		config.remove_default = vec![removed.into()];
		assert!(config.participant_lookups(&id, &[]).is_empty());
		config.remove_default.clear();
	}
	for binding in &mut config.bindings {
		binding
			.narrow
			.scope
			.insert("scope".into(), ["node".into()].into());
	}
	assert!(config.participant_lookups(&id, &[]).is_empty());
}

#[test]
fn only_a_current_name_takes_document_lookup_away() {
	use crate::tool::conductor;
	let conductor = QualifiedRef {
		registry_deployment: "aidash://node-a".into(),
		id: conductor::ID.into(),
		version: conductor::VERSION.into(),
	};
	let member = QualifiedRef::builtin("aidash://node-a", "agent");
	for (removed, conductor_loses, member_loses) in [
		(&["memory_edit"][..], false, false),
		(&["memory_lookup"][..], true, true),
		(&["aidash.memory_lookup"][..], true, true),
	] {
		let mut config = agent();
		config.remove_default = removed.iter().map(|name| (*name).into()).collect();
		assert_eq!(
			config.excludes_document_lookup(&conductor),
			conductor_loses,
			"{removed:?}"
		);
		assert_eq!(
			config.excludes_document_lookup(&member),
			member_loses,
			"{removed:?}"
		);
	}
}

#[test]
fn fresh_exposure_tools_use_latest_while_saved_pins_stay_immutable() {
	// New admissions bind capability_load@1.2.0 and skill_asset_read@1.1.0
	// (alias-only, optional digest, no budgets/unload), while saved
	// normalizations preserve historical 1.0.0 and 1.1.0 pins verbatim so
	// admitted Runs keep validating across upgrades.
	let node = "aidash://node-a";
	let exposure_tools = |bindings: &[NormalizedBinding]| {
		bindings
			.iter()
			.filter(|item| {
				matches!(
					item.binding.target.id.as_str(),
					"aidash.capability_load" | "aidash.skill_asset_read"
				)
			})
			.map(|item| {
				(
					item.binding.target.id.clone(),
					item.binding.target.version.clone(),
				)
			})
			.collect::<Vec<_>>()
	};
	assert_eq!(
		exposure_tools(&agent().normalize(node).unwrap()),
		[
			("aidash.capability_load".into(), "1.2.0".into()),
			("aidash.skill_asset_read".into(), "1.1.0".into()),
		]
	);
	let config = agent();
	for (load_ver, read_ver) in [("1.0.0", "1.0.0"), ("1.1.0", "1.0.0")] {
		let mut saved = config.normalize_mode(node, 0, false).unwrap();
		for item in &mut saved {
			match item.binding.target.id.as_str() {
				"aidash.capability_load" => item.binding.target.version = load_ver.into(),
				"aidash.skill_asset_read" => item.binding.target.version = read_ver.into(),
				_ => {}
			}
		}
		let mut entry: Entry = serde_json::from_value(json!({"id":"agent","version":"1.0.0","kind":"agent","name":{"en":"Agent"},"description":{"en":"Agent"},"config":config})).unwrap();
		entry.binding_normalization = Some(AgentNormalization {
			schema_version: BINDING_SCHEMA,
			registry_deployment: node.into(),
			bindings: saved,
		});
		assert_eq!(
			exposure_tools(&entry.normalized_bindings(node).unwrap()),
			[
				("aidash.capability_load".into(), load_ver.into()),
				("aidash.skill_asset_read".into(), read_ver.into()),
			]
		);
	}
	// A retired legacy@1 Agent with a saved normalization must report
	// ExposureRetired rather than a generic normalization mismatch.
	let mut legacy_config = serde_json::to_value(agent()).unwrap();
	legacy_config["exposure"] = json!({"version": "legacy@1"});
	let mut legacy_entry: Entry = serde_json::from_value(json!({"id":"legacy-agent","version":"1.0.0","kind":"agent","name":{"en":"Legacy"},"description":{"en":"Legacy"},"config":legacy_config})).unwrap();
	legacy_entry.binding_normalization = Some(AgentNormalization {
		schema_version: BINDING_SCHEMA,
		registry_deployment: node.into(),
		bindings: vec![],
	});
	assert!(matches!(
		legacy_entry.normalized_bindings(node),
		Err(Error::ExposureRetired(_))
	));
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

/// Default context entries are not provider operations. Both the local and
/// federated 0138 fixtures need the typed Source, Memory and its dependencies.
pub(crate) fn context_fixture(
	item: &NormalizedBinding,
) -> Option<(ResolvedBinding, Vec<ResolvedDefinition>)> {
	let target = &item.binding.target;
	let context = match item.binding.kind {
		BindingKind::Source => vec![source_defaults::workspace_observation().unwrap()],
		BindingKind::Memory => memory_defaults::definitions().unwrap(),
		_ => return None,
	};
	let defs: Vec<_> = context
		.into_iter()
		.map(|entry| {
			let key = QualifiedRef {
				registry_deployment: target.registry_deployment.clone(),
				id: entry.id.clone(),
				version: entry.version.clone(),
			};
			ResolvedDefinition::new(key, entry).unwrap()
		})
		.collect();
	let def = defs.iter().find(|d| &d.identity == target).unwrap();
	let binding = ResolvedBinding {
		identity: target.clone(),
		origin: item.origin,
		digest: def.digest.clone(),
		alias: None,
		narrow: Narrowing::default(),
		provider_contract_digest: None,
		provider_implementation: None,
		excluded_reason: None,
		installation: None,
		definition: def.definition.clone(),
	};
	Some((binding, defs))
}

#[rstest::rstest]
#[case::saved(true, true)]
#[case::implicit_with_budgets(false, true)]
#[case::implicit_without_budgets(false, false)]
fn stored_pre_0138_binding_snapshot_validates_while_new_registration_rejects_retired_budget_keys(
	#[case] saved_normalization: bool,
	#[case] budget_keys: bool,
) {
	let node = "aidash://node-a";
	let pre_0138_config = json!({
		"model": {"id": "m", "version": "1.0.0"},
		"instructions": "Work",
		"exposure": {
			"version": "deferred@1",
			"metadata_bytes": 4096,
			"schema_bytes": 16384,
			"skill_bytes": 32768
		},
		"remove_default": DEFAULT_TOOLS
			.iter()
			.copied()
			.filter(|name| !SKILL_TOOLS.contains(name))
			.chain([SKILL_ASSET_READ])
			.collect::<Vec<_>>(),
	});

	// Strict new registration still rejects retired budget keys.
	assert!(serde_json::from_value::<AgentBindings>(pre_0138_config.clone()).is_err());

	// Stored/snapshot decode accepts only the three retired budget keys and rejects bogus keys.
	let decoded = AgentBindings::from_stored(pre_0138_config.clone()).unwrap();
	assert_eq!(decoded.exposure_policy(), ExposurePolicy::Deferred);
	let mut bogus = pre_0138_config.clone();
	bogus["exposure"]["unknown_key"] = json!(123);
	assert!(AgentBindings::from_stored(bogus).is_err());

	// Pre-0138 AgentNormalization pinning capability_describe@1.0.0, capability_load@1.0.0,
	// and retired capability_unload@1.0.0 validates cleanly on upgraded binaries.
	let mut saved = decoded.normalize(node).unwrap();
	for item in &mut saved {
		if matches!(
			item.binding.target.id.as_str(),
			"aidash.capability_describe" | "aidash.capability_load"
		) {
			item.binding.target.version = "1.0.0".into();
		}
	}
	let load_index = saved
		.iter()
		.position(|item| item.binding.target.id == "aidash.capability_load")
		.unwrap();
	saved.insert(
		load_index + 1,
		NormalizedBinding {
			binding: Binding::tool(QualifiedRef {
				registry_deployment: node.into(),
				id: "aidash.capability_unload".into(),
				version: "1.0.0".into(),
			}),
			origin: BindingOrigin::Required,
		},
	);
	let mut agent_entry: Entry = serde_json::from_value(json!({
		"id": "agent",
		"version": "1.0.0",
		"kind": "agent",
		"name": {"en": "Agent"},
		"description": {"en": "Pre-0138 Agent"},
		"config": pre_0138_config,
	}))
	.unwrap();
	agent_entry.binding_normalization = Some(AgentNormalization {
		schema_version: BINDING_SCHEMA,
		registry_deployment: node.into(),
		bindings: saved,
	});
	let normalized = agent_entry.normalized_bindings(node).unwrap();
	assert!(
		normalized
			.iter()
			.any(|item| item.binding.target.id == "aidash.capability_unload")
	);

	// System Agents were admitted with implicit defaults. A Conductor
	// carried budget keys, while other built-ins only named the policy.
	if !saved_normalization {
		agent_entry.binding_normalization = None;
	}
	if !budget_keys {
		agent_entry.config["exposure"] = json!({"version":"deferred@1"});
	}

	// Construct a complete pre-0138 immutable BindingSnapshot including retired capability_unload.
	let mut definitions = Vec::new();
	let mut resolved_bindings = Vec::new();
	let push_def = |defs: &mut Vec<ResolvedDefinition>, id: QualifiedRef, definition: Entry| {
		let digest = super::super::rules::digest(&serde_json::to_value(&definition).unwrap());
		defs.push(ResolvedDefinition {
			identity: id,
			digest,
			definition,
		});
	};
	let agent_ref = QualifiedRef {
		registry_deployment: node.into(),
		id: "agent".into(),
		version: "1.0.0".into(),
	};
	push_def(&mut definitions, agent_ref.clone(), agent_entry);
	let model_ref = QualifiedRef {
		registry_deployment: node.into(),
		id: "m".into(),
		version: "1.0.0".into(),
	};
	let model_entry: Entry = serde_json::from_value(json!({
		"id": "m",
		"version": "1.0.0",
		"kind": "model",
		"name": {"en": "Model"},
		"description": {"en": "Model"},
		"config": {}
	}))
	.unwrap();
	push_def(&mut definitions, model_ref, model_entry);
	for item in &normalized {
		let target = &item.binding.target;
		if let Some((binding, context)) = context_fixture(item) {
			resolved_bindings.push(binding);
			definitions.extend(context);
			continue;
		}
		assert_eq!(item.binding.kind, BindingKind::Tool);
		let operation = target.id.trim_start_matches("aidash.");
		let (entry, contract_digest) = if operation == "capability_unload" {
			(
				canonical_retired_capability_unload(node),
				retired_capability_unload_contract_digest(node),
			)
		} else {
			let descriptor = crate::tool::providers::core_descriptor(node, operation).unwrap();
			let contract = descriptor.declared_contract(target.clone()).unwrap();
			let entry =
				canonical_exposure_entry(node, operation, &target.version).unwrap_or_else(|| {
					serde_json::from_value(json!({
						"id": target.id,
						"version": target.version,
						"kind": "tool",
						"name": {"en": operation},
						"description": {"en": operation},
						"config": serde_json::to_value(&descriptor).unwrap(),
					}))
					.unwrap()
				});
			(entry, contract.digest().unwrap())
		};
		let entry_digest = super::super::rules::digest(&serde_json::to_value(&entry).unwrap());
		push_def(&mut definitions, target.clone(), entry.clone());
		resolved_bindings.push(ResolvedBinding {
			identity: target.clone(),
			origin: item.origin,
			digest: entry_digest,
			alias: Some(operation.into()),
			narrow: Narrowing::default(),
			provider_contract_digest: Some(contract_digest),
			provider_implementation: Some("core:aidash-0.1.0".into()),
			excluded_reason: None,
			installation: None,
			definition: entry,
		});
	}
	let snapshot = BindingSnapshot {
		schema_version: BINDING_SCHEMA,
		agent: agent_ref,
		task_model: None,
		remote: false,
		bindings: resolved_bindings,
		definitions,
		agent_plugins: vec![],
	};

	snapshot.validate().unwrap();
	assert_eq!(
		ExposurePolicy::of_snapshot(&snapshot).unwrap(),
		ExposurePolicy::Deferred
	);
	if !saved_normalization {
		verify_implicit_exposure(&snapshot);
	}
	let specs: BTreeMap<String, crate::provider::ToolSpec> = snapshot
		.bindings
		.iter()
		.filter_map(|b| b.alias.as_ref())
		.map(|alias| {
			(
				alias.clone(),
				crate::provider::ToolSpec {
					name: alias.clone(),
					description: alias.clone(),
					parameters: json!({"type": "object", "properties": {}}),
				},
			)
		})
		.collect();
	let catalog = crate::exposure::catalog(&snapshot, &specs, &[], None).unwrap();
	assert!(
		catalog.iter().all(|cap| cap.alias != "capability_unload"),
		"retired capability_unload must be excluded from exposure catalog"
	);
	assert!(catalog.iter().any(|cap| cap.alias == "capability_describe"));
	assert!(catalog.iter().any(|cap| cap.alias == "capability_load"));

	// Post-0138 admissions omit `capability_unload` and pin `1.1.0` exposure
	// declarations, which pre-0138 readers expecting 4 EXPOSURE_TOOLS at 1.0.0
	// cannot validate — motivating the coordinated cutover and 0138 rollback guard (ADR 0272).
	let post_0138_normalized = decoded.normalize(node).unwrap();
	assert!(
		post_0138_normalized
			.iter()
			.all(|item| item.binding.target.id != "aidash.capability_unload")
	);
	for (id, version) in [
		("aidash.capability_describe", "1.2.0"),
		("aidash.capability_load", "1.2.0"),
	] {
		assert!(post_0138_normalized.iter().any(|item| {
			item.origin == BindingOrigin::Required
				&& item.binding.target.id == id
				&& item.binding.target.version == version
		}));
	}
}

fn verify_implicit_exposure(snapshot: &BindingSnapshot) {
	let root = snapshot
		.definitions
		.iter()
		.find(|d| d.identity == snapshot.agent)
		.unwrap();
	// Admission and durable validation deliberately see different default versions.
	let fresh = definition_references(&root.identity, &root.definition).unwrap();
	let stored = snapshot.references(root).unwrap();
	assert!(
		fresh
			.iter()
			.any(|(key, _)| key.id == "aidash.capability_load" && key.version == "1.2.0")
	);
	assert!(
		!fresh
			.iter()
			.any(|(key, _)| key.id == "aidash.capability_unload")
	);
	let tools = stored
		.iter()
		.filter(|(key, _)| key.id.starts_with("aidash.capability_"))
		.map(|(key, kind)| {
			assert_eq!(key.version, "1.0.0");
			assert_eq!(kind, "tool");
			key.id.as_str()
		})
		.collect::<Vec<_>>();
	assert_eq!(
		tools,
		[
			"aidash.capability_search",
			"aidash.capability_describe",
			"aidash.capability_load",
			"aidash.capability_unload"
		]
	);
	let mut authored = snapshot.clone();
	let agent = authored
		.definitions
		.iter_mut()
		.find(|d| d.identity == snapshot.agent)
		.unwrap();
	agent.definition.config["bindings"] = json!([Binding::tool(QualifiedRef::builtin(
		&agent.identity.registry_deployment,
		"capability_load"
	))]);
	agent.digest = super::super::rules::digest(&serde_json::to_value(&agent.definition).unwrap());
	assert!(
		authored.validate().is_err(),
		"an authored current version must not fall back"
	);
	for id in [
		"aidash.capability_describe",
		"aidash.capability_load",
		"aidash.capability_unload",
	] {
		let mut missing = snapshot.clone();
		missing.bindings.retain(|b| b.identity.id != id);
		assert!(missing.validate().is_err(), "{id}");
		let mut wrong_origin = snapshot.clone();
		wrong_origin
			.bindings
			.iter_mut()
			.find(|b| b.identity.id == id)
			.unwrap()
			.origin = BindingOrigin::Explicit;
		assert!(wrong_origin.validate().is_err(), "{id}");
		// Consistent replacement digests cannot turn a different definition
		// into evidence for the historical canonical tool.
		let mut substituted = snapshot.clone();
		let def = substituted
			.definitions
			.iter_mut()
			.find(|d| d.identity.id == id)
			.unwrap();
		def.definition
			.description
			.insert("en".into(), "Different tool".into());
		def.digest = super::super::rules::digest(&serde_json::to_value(&def.definition).unwrap());
		let binding = substituted
			.bindings
			.iter_mut()
			.find(|b| b.identity.id == id)
			.unwrap();
		binding.definition = def.definition.clone();
		binding.digest = def.digest.clone();
		assert!(substituted.validate().is_err(), "{id}");
		let mut changed = snapshot.clone();
		changed
			.definitions
			.iter_mut()
			.find(|d| d.identity.id == id)
			.unwrap()
			.digest
			.push('0');
		assert!(changed.validate().is_err(), "{id}");
	}
}

#[test]
fn canonical_registration_value_ignores_normalization_and_retired_budgets_but_preserves_authored_fields()
 {
	let base = json!({
		"id": "agent-a",
		"version": "1.0.0",
		"kind": "agent",
		"name": {"en": "Agent A"},
		"description": {"en": "Deferred agent"},
		"schema": {},
		"config": {
			"model": {"id": "model-a", "version": "1.0.0"},
			"instructions": "Original goal.",
			"exposure": {"version": "deferred@1"}
		}
	});
	let mut with_retired_and_old_norm = base.clone();
	with_retired_and_old_norm["binding_normalization"] =
		json!({"schema_version": 1, "bindings": [{"origin": "required"}]});
	with_retired_and_old_norm["config"]["exposure"] = json!({
		"version": "deferred@1",
		"metadata_bytes": 4096,
		"schema_bytes": 16384,
		"skill_bytes": 32768
	});
	with_retired_and_old_norm["config"]["bindings"] = json!([{
		"kind": "tool",
		"target": {
			"registry_deployment": "aidash://node-a",
			"id": "aidash.capability_unload",
			"version": "1.0.0"
		},
		"alias": "capability_unload",
		"narrow": {}
	}]);

	let mut with_new_norm = base.clone();
	with_new_norm["binding_normalization"] =
		json!({"schema_version": 1, "bindings": [{"origin": "default"}]});
	with_new_norm["config"]["bindings"] = json!([]);

	assert_eq!(
		canonical_registration_value(&base),
		canonical_registration_value(&with_retired_and_old_norm)
	);
	assert_eq!(
		canonical_registration_value(&base),
		canonical_registration_value(&with_new_norm)
	);

	// Non-retired bindings must remain significant.
	let mut with_other_binding = base.clone();
	with_other_binding["config"]["bindings"] = json!([{
		"kind": "tool",
		"target": {
			"registry_deployment": "aidash://node-a",
			"id": "aidash.file_read",
			"version": "1.3.0"
		},
		"alias": "file_read",
		"narrow": {}
	}]);
	assert_ne!(
		canonical_registration_value(&base),
		canonical_registration_value(&with_other_binding)
	);

	// Caller-authored differences must still produce distinct canonical values.
	let mut changed_model = base.clone();
	changed_model["config"]["model"] = json!({"id": "model-b", "version": "1.0.0"});
	assert_ne!(
		canonical_registration_value(&base),
		canonical_registration_value(&changed_model)
	);

	let mut changed_instructions = base.clone();
	changed_instructions["config"]["instructions"] = json!("Different goal.");
	assert_ne!(
		canonical_registration_value(&base),
		canonical_registration_value(&changed_instructions)
	);

	let mut unknown_exposure_field = base.clone();
	unknown_exposure_field["config"]["exposure"]["extra"] = json!(1);
	assert_ne!(
		canonical_registration_value(&base),
		canonical_registration_value(&unknown_exposure_field)
	);

	// Non-Agent definitions are compared verbatim.
	let skill_a =
		json!({"id": "s", "version": "1.0.0", "kind": "skill", "config": {"instructions": "a"}});
	let skill_b =
		json!({"id": "s", "version": "1.0.0", "kind": "skill", "config": {"instructions": "b"}});
	assert_ne!(
		canonical_registration_value(&skill_a),
		canonical_registration_value(&skill_b)
	);
}

#[test]
fn as_pinned_preserves_digest_only_for_exact_0138_migrated_agents() {
	use super::super::rules::digest;
	let node = "aidash://node-a";
	let saved_config = json!({
		"model": {"id": "m", "version": "1.0.0"},
		"instructions": "Work",
		"exposure": {
			"version": "deferred@1",
			"metadata_bytes": 4096,
			"schema_bytes": 16384,
			"skill_bytes": 32768
		},
		"bindings": [
			{
				"kind": "tool",
				"target": {"registry_deployment": node, "id": "aidash.capability_unload", "version": "1.0.0"},
				"alias": "capability_unload",
				"narrow": {}
			},
			{
				"kind": "tool",
				"target": {"registry_deployment": node, "id": "aidash.file_read", "version": "1.3.0"},
				"alias": "file_read",
				"narrow": {}
			}
		]
	});
	let mut saved: Entry = serde_json::from_value(json!({
		"id": "agent",
		"version": "1.0.0",
		"kind": "agent",
		"name": {"en": "Agent"},
		"description": {"en": "Pre-0138 pinned agent"},
		"schema": {},
		"config": saved_config,
	}))
	.unwrap();
	let normalized = AgentBindings::from_stored(saved.config.clone())
		.unwrap()
		.normalize(node)
		.unwrap();
	saved.binding_normalization = Some(AgentNormalization {
		schema_version: BINDING_SCHEMA,
		registry_deployment: node.into(),
		bindings: normalized,
	});
	let saved_digest = digest(&serde_json::to_value(&saved).unwrap());

	// Exact migration 0138 rewrite (binding_normalization cleared): matches saved digest.
	let migrated_value = retire_exposure_budgets_0138_value(&serde_json::to_value(&saved).unwrap());
	let migrated: Entry = serde_json::from_value(migrated_value).unwrap();
	assert!(migrated.binding_normalization.is_none());
	let aligned = memory_defaults::as_pinned(migrated.clone(), &saved);
	assert_eq!(
		digest(&serde_json::to_value(&aligned).unwrap()),
		saved_digest
	);

	// Guard path (`check_binding` copies saved.binding_normalization back before calling as_pinned).
	let mut with_copied_norm = migrated.clone();
	with_copied_norm.binding_normalization = saved.binding_normalization.clone();
	let aligned_guard = memory_defaults::as_pinned(with_copied_norm, &saved);
	assert_eq!(
		digest(&serde_json::to_value(&aligned_guard).unwrap()),
		saved_digest
	);

	// Any caller-authored mutation (e.g. instructions or model) must NOT match saved digest.
	let mut tampered = migrated.clone();
	tampered.config["instructions"] = json!("Tampered instructions");
	let unaligned = memory_defaults::as_pinned(tampered.clone(), &saved);
	assert_eq!(unaligned, tampered);
	assert_ne!(
		digest(&serde_json::to_value(&unaligned).unwrap()),
		saved_digest
	);

	// A different binding_normalization must also NOT match.
	let mut tampered_norm = migrated.clone();
	tampered_norm.binding_normalization = Some(AgentNormalization {
		schema_version: BINDING_SCHEMA,
		registry_deployment: node.into(),
		bindings: vec![],
	});
	assert_eq!(
		memory_defaults::as_pinned(tampered_norm.clone(), &saved),
		tampered_norm
	);

	// An Agent untouched by 0138 (no budgets/unload) must not bypass digest verification.
	let untouched_saved: Entry = serde_json::from_value(json!({
		"id": "clean",
		"version": "1.0.0",
		"kind": "agent",
		"name": {"en": "Clean"},
		"description": {"en": "Untouched"},
		"schema": {},
		"config": {
			"model": {"id": "m", "version": "1.0.0"},
			"instructions": "Work",
			"exposure": {"version": "deferred@1"}
		}
	}))
	.unwrap();
	let mut untouched_changed = untouched_saved.clone();
	untouched_changed
		.description
		.insert("en".into(), "Changed".into());
	assert_eq!(
		memory_defaults::as_pinned(untouched_changed.clone(), &untouched_saved),
		untouched_changed
	);
}

#[test]
fn explicit_historical_1_0_0_exposure_pins_do_not_duplicate_required_bindings() {
	let node = "aidash://node-a";
	let mut config = deferred();
	for id in ["aidash.capability_describe", "aidash.capability_load"] {
		config.bindings.push(Binding::tool(QualifiedRef {
			registry_deployment: node.into(),
			id: id.into(),
			version: "1.0.0".into(),
		}));
	}

	let normalized = config.normalize(node).unwrap();
	for id in ["aidash.capability_describe", "aidash.capability_load"] {
		let matching: Vec<_> = normalized
			.iter()
			.filter(|item| item.binding.target.id == id)
			.collect();
		assert_eq!(
			matching.len(),
			1,
			"{id} must not be duplicated when explicitly pinned at 1.0.0: {matching:?}"
		);
		assert_eq!(matching[0].origin, BindingOrigin::Required);
		assert_eq!(matching[0].binding.target.version, "1.0.0");
	}

	// Pre-0138 saved normalization with explicit 1.0.0 exposure pins plus retired
	// capability_unload@1.0.0 must still reconstruct and match without extra entries.
	let mut saved = normalized.clone();
	let load_index = saved
		.iter()
		.position(|item| item.binding.target.id == "aidash.capability_load")
		.unwrap();
	saved.insert(
		load_index + 1,
		NormalizedBinding {
			binding: Binding::tool(QualifiedRef {
				registry_deployment: node.into(),
				id: "aidash.capability_unload".into(),
				version: "1.0.0".into(),
			}),
			origin: BindingOrigin::Required,
		},
	);
	let mut entry: Entry = serde_json::from_value(json!({
		"id": "explicit-exposure-agent",
		"version": "1.0.0",
		"kind": "agent",
		"name": {"en": "Agent"},
		"description": {"en": "Explicit 1.0.0 exposure pins"},
		"schema": {},
		"config": config,
	}))
	.unwrap();
	entry.binding_normalization = Some(AgentNormalization {
		schema_version: BINDING_SCHEMA,
		registry_deployment: node.into(),
		bindings: saved.clone(),
	});
	assert_eq!(entry.normalized_bindings(node).unwrap(), saved);
}

#[test]
fn explicit_historical_unload_binding_reconstructs_in_required_slot_with_alias_and_narrow() {
	let node = "aidash://node-a";
	let unload_ref = QualifiedRef {
		registry_deployment: node.into(),
		id: "aidash.capability_unload".into(),
		version: "1.0.0".into(),
	};
	for custom_alias in [None, Some("drop_cap".to_owned())] {
		let mut explicit_unload = Binding::tool(unload_ref.clone());
		explicit_unload.alias = custom_alias.clone();

		let mut config = deferred();
		config.bindings.push(explicit_unload.clone());

		// Reconstruct the exact pre-0138 normalizer output: required exposure tools at 1.0.0,
		// with the explicitly configured `capability_unload` merged into the Required slot
		// immediately after `capability_load` (never appended as Explicit at the tail).
		let mut saved = config.normalize(node).unwrap();
		saved.retain(|item| item.binding.target != unload_ref);
		for item in &mut saved {
			if matches!(
				item.binding.target.id.as_str(),
				"aidash.capability_describe" | "aidash.capability_load"
			) {
				item.binding.target.version = "1.0.0".into();
			}
		}
		let load_index = saved
			.iter()
			.position(|item| item.binding.target.id == "aidash.capability_load")
			.unwrap();
		saved.insert(
			load_index + 1,
			NormalizedBinding {
				binding: explicit_unload,
				origin: BindingOrigin::Required,
			},
		);

		let mut entry: Entry = serde_json::from_value(json!({
			"id": "explicit-unload-agent",
			"version": "1.0.0",
			"kind": "agent",
			"name": {"en": "Agent"},
			"description": {"en": "Pre-0138 Agent with explicit unload binding"},
			"schema": {},
			"config": config,
		}))
		.unwrap();
		entry.binding_normalization = Some(AgentNormalization {
			schema_version: BINDING_SCHEMA,
			registry_deployment: node.into(),
			bindings: saved.clone(),
		});

		let reconstructed = entry.normalized_bindings(node).unwrap();
		assert_eq!(reconstructed, saved);
		assert_eq!(
			reconstructed[load_index + 1].origin,
			BindingOrigin::Required
		);
		assert_eq!(reconstructed[load_index + 1].binding.alias, custom_alias);

		// Tampering with the saved alias must still be rejected.
		let mut tampered = entry.clone();
		tampered.binding_normalization.as_mut().unwrap().bindings[load_index + 1]
			.binding
			.alias = Some("tampered_alias".into());
		assert!(tampered.normalized_bindings(node).is_err());
	}
}

#[test]
fn canonical_exposure_entries_match_exact_pre_0138_digests_and_reject_spoofing() {
	use sha2::{Digest, Sha256};

	let node = "aidash://local";
	let sha = |entry: &Entry| format!("{:x}", Sha256::digest(serde_json::to_vec(entry).unwrap()));

	let unload = canonical_retired_capability_unload(node);
	assert_eq!(
		sha(&unload),
		"97fb32dc10315d0af6bf5db300b8ba93588d9c1c240b06d8f46cfdb5030d1ed5"
	);
	assert_eq!(
		sha(&canonical_exposure_entry(node, "capability_describe", "1.0.0").unwrap()),
		"0f73cdda83850dc543bf67cda4d285056063cf5cc70f9c1cbea7a3da6b8bf7cb"
	);
	assert_eq!(
		sha(&canonical_exposure_entry(node, "capability_load", "1.0.0").unwrap()),
		"d6d9209e9a923613d81bea660c8ba550c1e8ef81fca99a21e6ec7b2df7f875ba"
	);

	let unload_digest = super::super::rules::digest(&serde_json::to_value(&unload).unwrap());
	assert!(is_retired_capability_unload(&unload));
	assert!(is_retired_capability_unload_pinned(&unload, &unload_digest));
	assert!(!is_retired_capability_unload_pinned(
		&unload,
		"sha256:0000000000000000000000000000000000000000000000000000000000000000"
	));

	// Spoofed peer metadata carrying `operation: "capability_unload"` must never match.
	let mut spoof_id = unload.clone();
	spoof_id.id = "custom.capability_unload".into();
	assert!(!is_retired_capability_unload(&spoof_id));

	let mut spoof_provider = unload.clone();
	spoof_provider.config["provider"] = json!("custom.provider@1");
	assert!(!is_retired_capability_unload(&spoof_provider));

	let mut spoof_desc = unload.clone();
	spoof_desc
		.description
		.insert("en".into(), "Tampered".into());
	assert!(!is_retired_capability_unload(&spoof_desc));

	let mut spoof_version = unload;
	spoof_version.version = "1.0.1".into();
	assert!(!is_retired_capability_unload(&spoof_version));
}

#[test]
fn as_pinned_matches_unchanged_config_agent_whose_stale_unload_normalization_was_cleared() {
	let node = "aidash://fixture";
	let config = json!({
		"model": {"id": "model", "version": "1.0.0"},
		"instructions": "Work.",
		"exposure": {"version": "deferred@1"}
	});
	let mut bindings = AgentBindings::from_stored(config.clone())
		.unwrap()
		.normalize(node)
		.unwrap();
	for item in &mut bindings {
		if matches!(
			item.binding.target.id.as_str(),
			"aidash.capability_describe" | "aidash.capability_load"
		) {
			item.binding.target.version = "1.0.0".into();
		}
	}
	let load_idx = bindings
		.iter()
		.position(|item| item.binding.target.id == "aidash.capability_load")
		.unwrap();
	bindings.insert(
		load_idx + 1,
		NormalizedBinding {
			binding: Binding::tool(QualifiedRef {
				registry_deployment: node.into(),
				id: "aidash.capability_unload".into(),
				version: "1.0.0".into(),
			}),
			origin: BindingOrigin::Required,
		},
	);
	let mut saved: Entry = serde_json::from_value(json!({
		"id": "unchanged-deferred",
		"version": "1.0.0",
		"kind": "agent",
		"name": {"en": "Unchanged deferred"},
		"description": {"en": "No budget keys, stale pre-0138 unload normalization"},
		"schema": {},
		"config": config,
	}))
	.unwrap();
	saved.binding_normalization = Some(AgentNormalization {
		schema_version: BINDING_SCHEMA,
		registry_deployment: node.into(),
		bindings,
	});

	let mut migrated = saved.clone();
	migrated.binding_normalization = None;
	assert_eq!(memory_defaults::as_pinned(migrated.clone(), &saved), saved);

	let mut altered = migrated;
	altered.config["instructions"] = json!("Tampered.");
	assert_ne!(memory_defaults::as_pinned(altered, &saved), saved);
}

#[test]
fn unnormalized_pre_0138_deferred_snapshot_validates_exact_v1_exposure_pair() {
	// System Agents (such as `aidash.conductor`) and Agents whose `binding_normalization`
	// was cleared by earlier migrations (0137/0190) have `binding_normalization: None`
	// inside their immutable pre-0138 BindingSnapshots while pinning canonical 1.0.0
	// describe/load + retired capability_unload@1.0.0 (ADR 0272).
	let node = "aidash://local";
	let config = json!({
		"model": {"id": "m", "version": "1.0.0"},
		"instructions": "Work.",
		"exposure": {"version": "deferred@1"}
	});
	let mut normalized = AgentBindings::from_stored(config.clone())
		.unwrap()
		.normalize(node)
		.unwrap();
	for item in &mut normalized {
		if matches!(
			item.binding.target.id.as_str(),
			"aidash.capability_describe" | "aidash.capability_load"
		) {
			item.binding.target.version = "1.0.0".into();
		}
	}
	let load_idx = normalized
		.iter()
		.position(|item| item.binding.target.id == "aidash.capability_load")
		.unwrap();
	normalized.insert(
		load_idx + 1,
		NormalizedBinding {
			binding: Binding::tool(QualifiedRef {
				registry_deployment: node.into(),
				id: "aidash.capability_unload".into(),
				version: "1.0.0".into(),
			}),
			origin: BindingOrigin::Required,
		},
	);
	let agent_entry: Entry = serde_json::from_value(json!({
		"id": "unnormalized-agent",
		"version": "1.0.0",
		"kind": "agent",
		"name": {"en": "Unnormalized"},
		"description": {"en": "Pre-0138 unnormalized deferred Agent"},
		"schema": {},
		"config": config,
	}))
	.unwrap();
	assert!(agent_entry.binding_normalization.is_none());

	let mut definitions = Vec::new();
	let mut resolved_bindings = Vec::new();
	let push_def = |defs: &mut Vec<ResolvedDefinition>, id: QualifiedRef, definition: Entry| {
		let digest = super::super::rules::digest(&serde_json::to_value(&definition).unwrap());
		defs.push(ResolvedDefinition {
			identity: id,
			digest,
			definition,
		});
	};
	let agent_ref = QualifiedRef {
		registry_deployment: node.into(),
		id: "unnormalized-agent".into(),
		version: "1.0.0".into(),
	};
	push_def(&mut definitions, agent_ref.clone(), agent_entry);
	let model_ref = QualifiedRef {
		registry_deployment: node.into(),
		id: "m".into(),
		version: "1.0.0".into(),
	};
	push_def(
		&mut definitions,
		model_ref,
		serde_json::from_value(json!({
			"id": "m",
			"version": "1.0.0",
			"kind": "model",
			"name": {"en": "Model"},
			"description": {"en": "Model"},
			"config": {}
		}))
		.unwrap(),
	);
	for item in &normalized {
		let target = &item.binding.target;
		if let Some((binding, context)) = context_fixture(item) {
			resolved_bindings.push(binding);
			definitions.extend(context);
			continue;
		}
		assert_eq!(item.binding.kind, BindingKind::Tool);
		let operation = target.id.trim_start_matches("aidash.");
		let (entry, contract_digest) = if operation == "capability_unload" {
			(
				canonical_retired_capability_unload(node),
				retired_capability_unload_contract_digest(node),
			)
		} else {
			let descriptor = crate::tool::providers::core_descriptor(node, operation).unwrap();
			let contract = descriptor.declared_contract(target.clone()).unwrap();
			let entry =
				canonical_exposure_entry(node, operation, &target.version).unwrap_or_else(|| {
					serde_json::from_value(json!({
						"id": target.id,
						"version": target.version,
						"kind": "tool",
						"name": {"en": operation},
						"description": {"en": operation},
						"config": serde_json::to_value(&descriptor).unwrap(),
					}))
					.unwrap()
				});
			(entry, contract.digest().unwrap())
		};
		let entry_digest = super::super::rules::digest(&serde_json::to_value(&entry).unwrap());
		push_def(&mut definitions, target.clone(), entry.clone());
		resolved_bindings.push(ResolvedBinding {
			identity: target.clone(),
			origin: item.origin,
			digest: entry_digest,
			alias: Some(operation.into()),
			narrow: Narrowing::default(),
			provider_contract_digest: Some(contract_digest),
			provider_implementation: Some("core:aidash-0.1.0".into()),
			excluded_reason: None,
			installation: None,
			definition: entry,
		});
	}
	let snapshot = BindingSnapshot {
		schema_version: BINDING_SCHEMA,
		agent: agent_ref,
		task_model: None,
		remote: false,
		bindings: resolved_bindings,
		definitions,
		agent_plugins: vec![],
	};
	snapshot.validate().unwrap();

	// Mixing 1.0.0 describe with 1.1.0 load must NOT be accepted.
	let mut mixed = snapshot;
	let load_1_1 = canonical_exposure_entry(node, "capability_load", "1.1.0").unwrap();
	let load_1_1_digest = super::super::rules::digest(&serde_json::to_value(&load_1_1).unwrap());
	let load_def = mixed
		.definitions
		.iter_mut()
		.find(|d| d.identity.id == "aidash.capability_load")
		.unwrap();
	load_def.identity.version = "1.1.0".into();
	load_def.definition = load_1_1.clone();
	load_def.digest = load_1_1_digest.clone();
	let load_bind = mixed
		.bindings
		.iter_mut()
		.find(|b| b.identity.id == "aidash.capability_load")
		.unwrap();
	load_bind.identity.version = "1.1.0".into();
	load_bind.definition = load_1_1;
	load_bind.digest = load_1_1_digest;
	load_bind.provider_contract_digest = Some(
		crate::tool::providers::core_descriptor(node, "capability_load")
			.unwrap()
			.declared_contract(load_bind.identity.clone())
			.unwrap()
			.digest()
			.unwrap(),
	);
	assert!(mixed.validate().is_err());
}

#[rstest::rstest]
#[case::all_explicit(true)]
#[case::explicit_search_and_unload_only(false)]
fn unnormalized_pre_0138_deferred_snapshot_with_explicit_exposure_tools_uses_required_origin(
	#[case] all_explicit: bool,
) {
	let node = "aidash://node-a";
	let mut explicit_bindings = vec![
		json!({
			"kind": "tool",
			"target": {"registry_deployment": node, "id": "aidash.capability_search", "version": "1.0.0"},
			"alias": "capability_search",
			"narrow": {}
		}),
		json!({
			"kind": "tool",
			"target": {"registry_deployment": node, "id": "aidash.capability_unload", "version": "1.0.0"},
			"alias": "capability_unload",
			"narrow": {}
		}),
	];
	if all_explicit {
		explicit_bindings.extend([
			json!({
				"kind": "tool",
				"target": {"registry_deployment": node, "id": "aidash.capability_describe", "version": "1.0.0"},
				"alias": "capability_describe",
				"narrow": {}
			}),
			json!({
				"kind": "tool",
				"target": {"registry_deployment": node, "id": "aidash.capability_load", "version": "1.0.0"},
				"alias": "capability_load",
				"narrow": {}
			}),
		]);
	}
	let config = json!({
		"model": {"id": "m", "version": "1.0.0"},
		"instructions": "Work",
		"exposure": {"version": "deferred@1"},
		"bindings": explicit_bindings,
		"remove_default": DEFAULT_TOOLS
			.iter()
			.copied()
			.filter(|name| !SKILL_TOOLS.contains(name))
			.chain([SKILL_ASSET_READ])
			.collect::<Vec<_>>(),
	});
	let decoded = AgentBindings::from_stored(config.clone()).unwrap();
	let mut normalized = decoded.normalize(node).unwrap();
	Entry::pin_historical_exposure(node, &mut normalized, |_| Some("1.0.0"));
	let agent_entry: Entry = serde_json::from_value(json!({
		"id": "unnormalized-explicit-agent",
		"version": "1.0.0",
		"kind": "agent",
		"name": {"en": "Unnormalized Explicit"},
		"description": {"en": "Pre-0138 unnormalized Agent with explicit exposure bindings"},
		"schema": {},
		"config": config,
	}))
	.unwrap();
	assert!(agent_entry.binding_normalization.is_none());

	let mut definitions = Vec::new();
	let mut resolved_bindings = Vec::new();
	let push_def = |defs: &mut Vec<ResolvedDefinition>, id: QualifiedRef, definition: Entry| {
		let digest = super::super::rules::digest(&serde_json::to_value(&definition).unwrap());
		defs.push(ResolvedDefinition {
			identity: id,
			digest,
			definition,
		});
	};
	let agent_ref = QualifiedRef {
		registry_deployment: node.into(),
		id: "unnormalized-explicit-agent".into(),
		version: "1.0.0".into(),
	};
	push_def(&mut definitions, agent_ref.clone(), agent_entry);
	push_def(
		&mut definitions,
		QualifiedRef {
			registry_deployment: node.into(),
			id: "m".into(),
			version: "1.0.0".into(),
		},
		serde_json::from_value(json!({
			"id": "m",
			"version": "1.0.0",
			"kind": "model",
			"name": {"en": "Model"},
			"description": {"en": "Model"},
			"config": {}
		}))
		.unwrap(),
	);
	for item in &normalized {
		let target = &item.binding.target;
		if let Some((binding, context)) = context_fixture(item) {
			resolved_bindings.push(binding);
			definitions.extend(context);
			continue;
		}
		assert_eq!(item.binding.kind, BindingKind::Tool);
		let operation = target.id.trim_start_matches("aidash.");
		if matches!(
			operation,
			"capability_search" | "capability_describe" | "capability_load" | "capability_unload"
		) {
			assert_eq!(
				item.origin,
				BindingOrigin::Required,
				"historical exposure tool {operation} always has Required origin"
			);
			assert_eq!(target.version, "1.0.0");
		}
		let (entry, contract_digest) = if operation == "capability_unload" {
			(
				canonical_retired_capability_unload(node),
				retired_capability_unload_contract_digest(node),
			)
		} else {
			let descriptor = crate::tool::providers::core_descriptor(node, operation).unwrap();
			let contract = descriptor.declared_contract(target.clone()).unwrap();
			let entry =
				canonical_exposure_entry(node, operation, &target.version).unwrap_or_else(|| {
					serde_json::from_value(json!({
						"id": target.id,
						"version": target.version,
						"kind": "tool",
						"name": {"en": operation},
						"description": {"en": operation},
						"config": serde_json::to_value(&descriptor).unwrap(),
					}))
					.unwrap()
				});
			(entry, contract.digest().unwrap())
		};
		let entry_digest = super::super::rules::digest(&serde_json::to_value(&entry).unwrap());
		push_def(&mut definitions, target.clone(), entry.clone());
		resolved_bindings.push(ResolvedBinding {
			identity: target.clone(),
			origin: item.origin,
			digest: entry_digest,
			alias: item
				.binding
				.alias
				.clone()
				.or_else(|| Some(operation.into())),
			narrow: item.binding.narrow.clone(),
			provider_contract_digest: Some(contract_digest),
			provider_implementation: Some("core:aidash-0.1.0".into()),
			excluded_reason: None,
			installation: None,
			definition: entry,
		});
	}
	let snapshot = BindingSnapshot {
		schema_version: BINDING_SCHEMA,
		agent: agent_ref,
		task_model: None,
		remote: false,
		bindings: resolved_bindings,
		definitions,
		agent_plugins: vec![],
	};
	snapshot.validate().unwrap();

	// Flipping an exposure tool binding's origin to Explicit must still be rejected.
	let mut wrong_origin = snapshot;
	wrong_origin
		.bindings
		.iter_mut()
		.find(|b| b.identity.id == "aidash.capability_search")
		.unwrap()
		.origin = BindingOrigin::Explicit;
	assert!(wrong_origin.validate().is_err());
}
