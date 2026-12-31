use super::*;
use crate::tool::KnowledgeRefusal;
use crate::{
	context::{Context, ContextUsage},
	registry::bindings::{BindingOrigin, Narrowing, ResolvedBinding, ResolvedDefinition},
	tool::providers::core_descriptor,
};
use rstest::rstest;

mod in_history;
mod plugin_tools;

fn reference(id: &str) -> QualifiedRef {
	QualifiedRef {
		id: id.into(),
		version: "1.0.0".into(),
	}
}
fn entry(identity: &QualifiedRef, kind: &str, description: &str, config: Value) -> Entry {
	serde_json::from_value(json!({
		"id": identity.id,
		"version": identity.version,
		"kind": kind,
		"name": {"en": identity.id},
		"description": {"en": description},
		"config": config,
	}))
	.unwrap()
}

/// Builds an unvalidated Run snapshot plus the specs dispatch would advertise.
#[derive(Default)]
struct Run {
	agent: Vec<Value>,
	definitions: Vec<ResolvedDefinition>,
	bindings: Vec<ResolvedBinding>,
	specs: BTreeMap<String, ToolSpec>,
}
impl Run {
	fn define(&mut self, definition: Entry) -> (QualifiedRef, String) {
		let identity = QualifiedRef {
			id: definition.id.clone(),
			version: definition.version.clone(),
		};
		let digest = rules::digest(&serde_json::to_value(&definition).unwrap());
		self.definitions.push(ResolvedDefinition {
			identity: identity.clone(),
			definition,
			digest: digest.clone(),
		});
		(identity, digest)
	}
	fn bind_tool(
		&mut self,
		identity: QualifiedRef,
		alias: &str,
		descriptor: ToolDescriptor,
		description: &str,
		pad: usize,
		origin: BindingOrigin,
	) -> &mut Self {
		let definition = entry(
			&identity,
			"tool",
			description,
			serde_json::to_value(descriptor).unwrap(),
		);
		let (identity, digest) = self.define(definition.clone());
		self.bindings.push(ResolvedBinding {
			identity,
			definition,
			digest,
			origin,
			alias: Some(alias.into()),
			narrow: Narrowing::default(),
			installation: None,
			provider_contract_digest: Some("contract".into()),
			provider_implementation: Some("implementation".into()),
			excluded_reason: None,
		});
		self.specs.insert(
			alias.into(),
			ToolSpec {
				name: alias.into(),
				description: description.into(),
				parameters: json!({"type":"object","description":"x".repeat(pad)}),
			},
		);
		self
	}
	fn builtin(&mut self, operation: &str, origin: BindingOrigin) -> &mut Self {
		self.bind_tool(
			QualifiedRef::builtin(operation),
			operation,
			core_descriptor(operation).unwrap(),
			&format!("Builtin {operation}"),
			0,
			origin,
		)
	}
	fn mandatory(&mut self) -> &mut Self {
		for operation in REQUIRED_TOOLS
			.iter()
			.chain(EXPOSURE_TOOLS)
			.chain(&[SKILL_ASSET_READ])
		{
			self.builtin(operation, BindingOrigin::Required);
		}
		self
	}
	fn tool(&mut self, alias: &str, description: &str, pad: usize) -> &mut Self {
		self.bind_tool(
			reference(alias),
			alias,
			// A builtin operation: preinstalled Tools are never eager (#1359).
			core_descriptor("file_read").unwrap(),
			description,
			pad,
			BindingOrigin::Explicit,
		)
	}
	fn eager(&mut self, kind: &str, id: &str) -> &mut Self {
		self.agent.push(json!({
			"kind": kind,
			"target": reference(id),
			"exposure": "eager",
		}));
		self
	}
	fn skill(&mut self, id: &str, description: &str, instructions: &str) -> &mut Self {
		let identity = reference(id);
		let definition = entry(
			&identity,
			"skill",
			description,
			json!({"instructions": instructions, "files": [{"path":"notes.md","content":"hello"}]}),
		);
		let (identity, digest) = self.define(definition.clone());
		self.bindings.push(ResolvedBinding {
			identity,
			definition,
			digest,
			origin: BindingOrigin::Explicit,
			alias: None,
			narrow: Narrowing::default(),
			installation: None,
			provider_contract_digest: None,
			provider_implementation: None,
			excluded_reason: None,
		});
		self
	}
	fn snapshot(&mut self) -> BindingSnapshot {
		let agent = reference("agent");
		let definition = entry(
			&agent,
			"agent",
			"",
			json!({
				"model": {"id": "model", "version": "1.0.0"},
				"instructions": "Work.",
				"bindings": self.agent,
				"exposure": {"version": "deferred@1"},
			}),
		);
		self.define(definition);
		BindingSnapshot {
			workspace_id: crate::ids::WorkspaceId::new(Uuid::from_u128(1)),
			schema_version: 1,
			agent,
			bindings: self.bindings.clone(),
			definitions: self.definitions.clone(),
			agent_plugins: vec![],
		}
	}
	fn catalog(&mut self) -> Vec<Capability> {
		catalog(&self.snapshot(), &self.specs, &[], None).unwrap()
	}
}
fn capability<'a>(catalog: &'a [Capability], alias: &str) -> &'a Capability {
	catalog.iter().find(|c| c.alias == alias).unwrap()
}
fn applied(state: &ExposureState, output: &Value) -> ExposureState {
	let update: ExposureUpdate = serde_json::from_value(output["exposure_update"].clone()).unwrap();
	let mut next = state.clone();
	next.apply(&update);
	next
}
fn mandatory_aliases() -> BTreeSet<String> {
	REQUIRED_TOOLS
		.iter()
		.chain(EXPOSURE_TOOLS)
		.chain(&[SKILL_ASSET_READ])
		.map(|alias| alias.to_string())
		.collect()
}

#[test]
fn large_catalog_keeps_non_mandatory_definitions_out_of_the_request() {
	let mut run = Run::default();
	run.mandatory();
	for index in 0..30 {
		run.tool(&format!("tool_{index:02}"), "Large tool", 2_000);
	}
	let catalog = run.catalog();
	assert_eq!(catalog.len(), 30 + mandatory_aliases().len());
	assert!(catalog.windows(2).all(|pair| pair[0].alias < pair[1].alias));
	let selection = select(&catalog, &ExposureState::default());
	assert_eq!(selection.tools, mandatory_aliases());
	assert!(selection.skills.is_empty());
	assert_eq!(selection.usage.exposed.len(), mandatory_aliases().len());
	assert!(selection.index.contains("tool_00 [tool]: Large tool\n"));
	assert!(!selection.index.contains("message_read [tool]"));
}

#[test]
fn index_is_ordered_by_alias_and_degrades_across_three_tiers() {
	let mut run = Run::default();
	run.mandatory();
	for alias in ["zeta", "alpha", "mid", "beta"] {
		run.tool(alias, &format!("{alias} first line\nsecond line"), 0);
	}
	run.skill("important-guide", "Use when drafting reports.", "Body.");
	for index in 0..40 {
		run.tool(&format!("filler_{index:02}"), &"d".repeat(400), 0);
	}
	let catalog = run.catalog();
	let skill_alias = catalog
		.iter()
		.find(|c| c.kind == CapabilityKind::Skill)
		.unwrap()
		.alias
		.clone();

	// Tier 1: fits within default 16 KiB with full one-line summaries.
	let tier1 = select(&catalog, &ExposureState::default());
	assert_eq!(tier1.index_omitted, 0);
	assert!(tier1.index.starts_with(INDEX_HEADER));
	assert!(tier1.index.contains("alpha [tool]: alpha first line\n"));
	assert!(!tier1.index.contains("second line"));
	assert!(
		tier1
			.index
			.contains(&format!("filler_00 [tool]: {}\n", "d".repeat(160)))
	);
	assert!(tier1.index.contains(&format!(
		"{skill_alias} [skill]: Use when drafting reports.\n"
	)));
	let lines = tier1.index[INDEX_HEADER.len()..]
		.lines()
		.map(|line| line.split(' ').next().unwrap().to_owned())
		.collect::<Vec<_>>();
	let mut sorted = lines.clone();
	sorted.sort();
	assert_eq!(lines, sorted);
	assert_eq!(lines.len(), 45);

	// Tier 2: full summaries exceed limit, so Tool summaries drop while Skill
	// descriptions and every Tool alias stay visible.
	let tier2 = select_with_index_limit(&catalog, &ExposureState::default(), 1_500);
	assert_eq!(tier2.index_omitted, 0);
	assert!(tier2.usage.metadata_bytes <= 1_500);
	assert!(tier2.index.contains("alpha [tool]\n"));
	assert!(!tier2.index.contains("alpha first line"));
	assert!(tier2.index.contains("filler_39 [tool]\n"));
	assert!(tier2.index.contains(&format!(
		"{skill_alias} [skill]: Use when drafting reports.\n"
	)));

	// Tier 3: even alias-only exceeds a tiny limit, so Skill summaries drop too
	// and trailing aliases are replaced by the footer.
	let tier3 = select_with_index_limit(&catalog, &ExposureState::default(), 400);
	assert_eq!(
		tier3,
		select_with_index_limit(&catalog, &ExposureState::default(), 400)
	);
	assert!(tier3.index_omitted > 0);
	assert!(tier3.index.ends_with(&format!(
		"{} more — use capability_search\n",
		tier3.index_omitted
	)));
	assert!(tier3.usage.metadata_bytes <= 400);
	assert_eq!(tier3.usage.metadata_bytes, escaped_len(&tier3.index));
	let shown = tier3.index[INDEX_HEADER.len()..].lines().count() - 1;
	assert_eq!(shown + tier3.index_omitted, 45);
	assert!(tier3.index.contains("alpha [tool]\n"));
}

#[test]
fn search_scores_orders_and_pages() {
	let mut run = Run::default();
	run.mandatory()
		.tool("weather_lookup", "Read a forecast", 0)
		.tool("forecast", "Lookup weather data", 0)
		.tool("calendar", "Plan meetings", 0);
	for index in 0..20 {
		run.tool(&format!("pad_{index:02}"), "Unrelated", 0);
	}
	let catalog = run.catalog();
	let state = ExposureState::default();
	let found = search(&catalog, &state, "Weather LOOKUP!", None).unwrap();
	let aliases = found["results"]
		.as_array()
		.unwrap()
		.iter()
		.map(|item| item["alias"].as_str().unwrap())
		.collect::<Vec<_>>();
	// weather_lookup: alias+name for both tokens (8); forecast: description for both (2).
	assert_eq!(aliases, ["weather_lookup", "forecast"]);
	assert_eq!(found["truncated"], false);
	assert_eq!(found["next_cursor"], Value::Null);
	// Strict model outputs send an omitted cursor as "".
	for blank in ["", "  "] {
		assert_eq!(
			search(&catalog, &state, "Weather LOOKUP!", Some(blank)).unwrap(),
			found
		);
	}
	assert!(search(&catalog, &state, "Weather LOOKUP!", Some("next")).is_err());
	let item = &found["results"][0];
	assert_eq!(item["kind"], "tool");
	assert_eq!(item["loaded"], false);
	assert!(item.get("digest").is_none());
	let mandatory = search(&catalog, &state, "message_read", None).unwrap();
	assert_eq!(mandatory["results"][0]["loaded"], true);

	let first = search(&catalog, &state, "", None).unwrap();
	assert_eq!(first["results"].as_array().unwrap().len(), SEARCH_PAGE_SIZE);
	assert_eq!(first["truncated"], true);
	assert_eq!(first["next_cursor"], "16");
	assert_eq!(first["results"][0]["alias"], catalog[0].alias);
	let second = search(&catalog, &state, "", Some("16")).unwrap();
	assert_eq!(
		second["results"].as_array().unwrap().len(),
		SEARCH_PAGE_SIZE
	);
	assert_eq!(second["truncated"], true);
	assert_eq!(second["next_cursor"], "32");
	let last = search(&catalog, &state, "", Some("32")).unwrap();
	assert_eq!(last["truncated"], false);
	assert_eq!(last["next_cursor"], Value::Null);
	let all = [&first, &second, &last]
		.into_iter()
		.flat_map(|page| page["results"].as_array().unwrap())
		.map(|row| row["alias"].as_str().unwrap())
		.collect::<Vec<_>>();
	assert_eq!(
		all,
		catalog
			.iter()
			.map(|item| item.alias.as_str())
			.collect::<Vec<_>>()
	);
	assert!(search(&catalog, &state, "", Some("x")).is_err());
	assert!(search(&catalog, &state, "", Some("999")).is_err());
	assert!(
		search(&catalog, &state, "nothing matches", None).unwrap()["results"]
			.as_array()
			.unwrap()
			.is_empty()
	);
}

#[test]
fn load_rejects_unknown_and_changed_capabilities_and_loads_without_byte_caps() {
	let mut run = Run::default();
	run.mandatory()
		.tool("first", "First", 12_000)
		.tool("second", "Second", 12_000);
	let catalog = run.catalog();
	let state = ExposureState::default();
	assert_eq!(
		load(&catalog, &state, "missing", Some("sha256:x"), 1),
		Err(Error::ToolRefused(
			KnowledgeRefusal::CapabilityUnknown.boxed()
		))
	);
	assert_eq!(
		load(&catalog, &state, "missing", None, 1),
		Err(Error::ToolRefused(
			KnowledgeRefusal::CapabilityUnknown.boxed()
		))
	);
	assert_eq!(
		load(&catalog, &state, "first", Some("sha256:stale"), 1),
		Err(Error::ToolRefused(
			KnowledgeRefusal::CapabilityChanged.boxed()
		))
	);
	// Omitting digest resolves against the catalog entry by alias alone;
	// supplying the matching digest also succeeds and hides digest in results.
	let loaded = load(&catalog, &state, "first", None, 3).unwrap();
	assert_eq!(loaded["status"], "loaded");
	assert_eq!(loaded["alias"], "first");
	assert!(loaded.get("digest").is_none());
	assert_eq!(loaded["exposure_update"]["load"]["step"], 3);
	let state = applied(&state, &loaded);
	assert!(select(&catalog, &state).tools.contains("first"));

	let second = capability(&catalog, "second");
	let loaded_second = load(&catalog, &state, "second", Some(&second.digest), 4).unwrap();
	assert_eq!(loaded_second["status"], "loaded");
	let state = applied(&state, &loaded_second);
	let selection = select(&catalog, &state);
	assert!(selection.tools.contains("first") && selection.tools.contains("second"));
	assert!(selection.usage.schema_bytes > 24_000);
}

#[test]
fn already_exposed_capabilities_return_identity_without_body_or_update() {
	let mut run = Run::default();
	run.mandatory()
		.tool("lookup", "Lookup", 0)
		.skill("guide", "A guide", "SECRET BODY TEXT");
	let catalog = run.catalog();
	let state = ExposureState::default();
	let required = capability(&catalog, "message_read");
	let output = load(&catalog, &state, "message_read", Some(&required.digest), 1).unwrap();
	assert_eq!(
		output,
		json!({"status":"already_loaded","identity":required.identity})
	);
	let skill = catalog
		.iter()
		.find(|c| c.kind == CapabilityKind::Skill)
		.unwrap();
	let loaded = load(&catalog, &state, &skill.alias, None, 1).unwrap();
	assert_eq!(loaded["status"], "loaded");
	assert!(loaded.get("digest").is_none());
	assert!(!loaded.to_string().contains("SECRET BODY TEXT"));
	let state = applied(&state, &loaded);
	assert_eq!(
		select(&catalog, &state).skills,
		std::slice::from_ref(&skill.alias)
	);
	let again = load(&catalog, &state, &skill.alias, None, 2).unwrap();
	assert_eq!(again["status"], "already_loaded");
	assert!(again.get("exposure_update").is_none());
	assert!(!again.to_string().contains("SECRET BODY TEXT"));
}

#[test]
fn eager_capabilities_are_exposed_and_evict_loaded_drops_only_dynamic_loads_fifo() {
	let mut run = Run::default();
	run.mandatory()
		.tool("lookup", "Lookup", 0)
		.eager("tool", "lookup")
		.tool("first", "First", 100)
		.tool("second", "Second", 100)
		.tool("third", "Third", 100);
	let catalog = run.catalog();
	assert!(capability(&catalog, "lookup").eager);
	let mut state = ExposureState::default();
	state.decide_delivery(true, true);
	state.advance(&catalog);
	for (step, alias) in [(1, "first"), (2, "second"), (3, "third")] {
		let digest = capability(&catalog, alias).digest.clone();
		let output = load(&catalog, &state, alias, Some(&digest), step).unwrap();
		state = applied(&state, &output);
	}
	assert_eq!(state.loaded.len(), 3);
	assert_eq!(state.evict_loaded(2), 2);
	assert_eq!(state.loaded.len(), 1);
	assert_eq!(state.loaded[0].alias, "third");
	assert_eq!(state.head_generation, 1);
	assert!(state.head.is_none());
	let selection = select(&catalog, &state);
	assert!(selection.tools.contains("lookup"), "eager stays exposed");
	assert!(
		selection.tools.contains("message_read"),
		"mandatory stays exposed"
	);
	assert!(!selection.tools.contains("first") && !selection.tools.contains("second"));
	assert!(selection.tools.contains("third"));

	// Head-rebuild routes also advance `head_generation` on emergency FIFO eviction
	// so cache probes classify the intentional prefix change as HeadRebase rather
	// than a prefix violation.
	let mut rebuild_state = ExposureState {
		delivery: Some(ExposureDelivery::HeadRebuild),
		..Default::default()
	};
	let digest = capability(&catalog, "first").digest.clone();
	let output = load(&catalog, &rebuild_state, "first", Some(&digest), 1).unwrap();
	rebuild_state = applied(&rebuild_state, &output);
	assert_eq!(rebuild_state.head_generation, 0);
	assert_eq!(rebuild_state.evict_loaded(1), 1);
	assert_eq!(rebuild_state.head_generation, 1);
	assert!(rebuild_state.loaded.is_empty());
}

#[test]
fn bundle_eagerness_reaches_members_and_records_provenance() {
	let mut run = Run::default();
	run.mandatory().tool("member", "Bundled member", 0);
	let bundle = reference("kit");
	let definition = entry(
		&bundle,
		"bundle",
		"Kit",
		json!({"members":[reference("member")]}),
	);
	run.define(definition);
	run.eager("bundle", "kit");
	let catalog = run.catalog();
	let member = capability(&catalog, "member");
	assert!(member.eager);
	assert_eq!(member.bundle.as_deref(), Some("kit"));
	let found = search(&catalog, &ExposureState::default(), "kit", None).unwrap();
	assert_eq!(found["results"][0]["alias"], "member");
}

#[test]
fn lifecycle_companions_fold_into_their_parent() {
	let mut run = Run::default();
	run.mandatory()
		.builtin("shell", BindingOrigin::Explicit)
		.builtin("shell_poll", BindingOrigin::Companion)
		.builtin("shell_cancel", BindingOrigin::Companion);
	let catalog = run.catalog();
	assert!(
		catalog
			.iter()
			.all(|c| c.alias != "shell_poll" && c.alias != "shell_cancel")
	);
	let shell = capability(&catalog, "shell");
	assert_eq!(shell.companions, ["shell_cancel", "shell_poll"]);
	let spec = |alias: &str| tool_bytes(&run.specs[alias]).unwrap();
	assert!(spec("shell") > serde_json::to_string(&run.specs["shell"]).unwrap().len());
	assert_eq!(
		shell.definition_bytes,
		spec("shell") + spec("shell_poll") + spec("shell_cancel")
	);
	assert_eq!(
		shell.detail,
		serde_json::to_value(&run.specs["shell"]).unwrap()
	);
	let state = applied(
		&ExposureState::default(),
		&load(&catalog, &ExposureState::default(), "shell", None, 1).unwrap(),
	);
	let tools = select(&catalog, &state).tools;
	for alias in ["shell", "shell_poll", "shell_cancel"] {
		assert!(tools.contains(alias), "{alias}");
	}
}

#[test]
fn shared_lifecycle_companions_are_counted_once() {
	// Arrange: two Python parents share python_poll and python_cancel.
	let mut run = Run::default();
	run.mandatory()
		.builtin("code_interpreter", BindingOrigin::Explicit)
		.builtin("python_poll", BindingOrigin::Companion)
		.builtin("python_cancel", BindingOrigin::Companion);
	run.bind_tool(
		reference("another-python"),
		"another_python",
		core_descriptor("code_interpreter").unwrap(),
		"Another parent",
		0,
		BindingOrigin::Explicit,
	);
	let catalog = run.catalog();
	let base = select(&catalog, &ExposureState::default())
		.usage
		.schema_bytes;
	let mut state = ExposureState::default();
	for alias in ["code_interpreter", "another_python"] {
		let digest = capability(&catalog, alias).digest.clone();
		state = applied(
			&state,
			&load(&catalog, &state, alias, Some(&digest), 1).unwrap(),
		);
	}
	// Act
	let selection = select(&catalog, &state);
	// Assert
	let bytes = |alias: &str| tool_bytes(&run.specs[alias]).unwrap();
	assert_eq!(
		selection.usage.schema_bytes - base,
		bytes("code_interpreter")
			+ bytes("another_python")
			+ bytes("python_poll")
			+ bytes("python_cancel")
	);
}

#[test]
fn restricted_selection_measures_only_the_sent_tools() {
	// Arrange
	let mut run = Run::default();
	run.mandatory();
	let catalog = run.catalog();
	let mut selection = select(&catalog, &ExposureState::default());
	let sent = [run.specs["message_read"].clone()];
	// Act
	selection.restrict_tools(&sent).unwrap();
	// Assert
	assert_eq!(selection.tools.iter().collect::<Vec<_>>(), ["message_read"]);
	assert_eq!(selection.usage.schema_bytes, tool_bytes(&sent[0]).unwrap());
	assert_eq!(
		selection
			.usage
			.exposed
			.iter()
			.map(|(alias, _)| alias.as_str())
			.collect::<Vec<_>>(),
		["message_read"]
	);
}

#[test]
fn skill_aliases_are_deterministic_unique_and_valid() {
	let mut run = Run::default();
	run.mandatory()
		.skill("Data.Tool", "Dotted", "Use dots.")
		.skill("data-tool", "Dashed", "Use dashes.")
		.skill(&format!("a{}", "b".repeat(60)), "Long", "Long id.");
	let direct = DirectSkill {
		metadata: SkillMetadata {
			skill_id: Uuid::from_u128(7),
			name: "Data Tool".into(),
			description: "Mounted".into(),
			origin: "/skills/data".into(),
			digest: "sha256:direct".into(),
			license: None,
		},
		origin: SkillOriginKind::Root,
		body_bytes: 100,
		files: vec![],
	};
	let snapshot = run.snapshot();
	let first = catalog(&snapshot, &run.specs, std::slice::from_ref(&direct), None).unwrap();
	let second = catalog(&snapshot, &run.specs, std::slice::from_ref(&direct), None).unwrap();
	assert_eq!(first, second);
	let skills = first
		.iter()
		.filter(|c| c.kind == CapabilityKind::Skill)
		.collect::<Vec<_>>();
	assert_eq!(skills.len(), 4);
	assert_eq!(
		skills
			.iter()
			.map(|c| &c.alias)
			.collect::<BTreeSet<_>>()
			.len(),
		4
	);
	for skill in &skills {
		crate::registry::bindings::validate_alias(&skill.alias).unwrap();
		let (stem, hash) = skill.alias.rsplit_once('_').unwrap();
		assert!(stem.starts_with("skill_") && stem.len() <= "skill_".len() + 40);
		assert_eq!(hash.len(), 8);
		assert!(
			skill
				.alias
				.bytes()
				.all(|c| matches!(c, b'a'..=b'z' | b'0'..=b'9' | b'_'))
		);
	}
	assert_eq!(
		skills
			.iter()
			.filter(|c| c.alias.starts_with("skill_data_tool_"))
			.count(),
		3
	);
	let mounted = skills
		.iter()
		.find(|c| matches!(c.identity, CapabilityIdentity::DirectSkill { .. }))
		.unwrap();
	assert_eq!(
		mounted.definition_bytes,
		escaped_len(&resident_block(mounted, "")) + 100
	);
	let registry = skills.iter().find(|c| c.description == "Dotted").unwrap();
	assert_eq!(
		registry.definition_bytes,
		escaped_len(&resident_block(
			registry,
			&registry_skill_body(&snapshot, registry).unwrap()
		))
	);
	assert_eq!(registry.detail["files"][0]["size"], 5);
	assert!(registry.detail["files"][0].get("digest").is_none());
	assert!(resident_block(registry, "BODY").starts_with(&format!(
		"\nSkill {} (Data.Tool@1.0.0; origin registry):\nBODY\n",
		registry.alias
	)));

	// A tool aliased like a Skill is a conflict, never a silent shadow.
	let alias = registry.alias.clone();
	run.tool(&alias, "Impostor", 0);
	assert!(matches!(
		catalog(&run.snapshot(), &run.specs, &[], None),
		Err(Error::Conflict(_))
	));
}

#[test]
fn apply_is_idempotent() {
	let loaded = Loaded {
		alias: "lookup".into(),
		kind: CapabilityKind::Tool,
		identity: CapabilityIdentity::Registry(reference("lookup")),
		digest: "sha256:a".into(),
		step: 2,
	};
	let mut state = ExposureState::default();
	assert!(state.is_empty());
	let load = ExposureUpdate::Load(loaded.clone());
	state.apply(&load);
	let once = state.clone();
	state.apply(&load);
	assert_eq!(state, once);
	assert_eq!(state.loaded, std::slice::from_ref(&loaded));
	let changed = ExposureUpdate::Load(Loaded {
		digest: "sha256:b".into(),
		..loaded.clone()
	});
	state.apply(&changed);
	assert_eq!(state.loaded.len(), 1);
	assert_eq!(state.loaded[0].digest, "sha256:b");
	let encoded = serde_json::to_value(&load).unwrap();
	assert_eq!(encoded["load"]["alias"], "lookup");
	assert_eq!(
		serde_json::from_value::<ExposureUpdate>(encoded).unwrap(),
		load
	);
}

#[test]
fn staged_updates_leave_the_current_request_unchanged_until_activation() {
	// Arrange
	let mut run = Run::default();
	run.mandatory().tool("lookup", "Lookup", 0);
	let catalog = run.catalog();
	let mut state = ExposureState::default();
	let lookup = capability(&catalog, "lookup");
	let output = load(&catalog, &state, "lookup", Some(&lookup.digest), 1).unwrap();
	// Act
	state.stage(serde_json::from_value(output["exposure_update"].clone()).unwrap());
	// Assert: the response's own request never gains the loaded tool.
	assert!(!state.is_empty());
	assert!(!select(&catalog, &state).tools.contains("lookup"));
	assert!(
		select(&catalog, &state.effective())
			.tools
			.contains("lookup")
	);
	assert_eq!(
		load(&catalog, &state.effective(), "lookup", None, 1).unwrap()["status"],
		"already_loaded"
	);
	let encoded: ExposureState =
		serde_json::from_value(serde_json::to_value(&state).unwrap()).unwrap();
	assert_eq!(encoded, state);
	state.activate();
	assert!(state.pending.is_empty());
	assert!(select(&catalog, &state).tools.contains("lookup"));
}

#[test]
fn renamed_skill_asset_read_stays_mandatory_and_is_named_in_skill_guidance() {
	// Arrange: Skill support explicitly bound under a custom alias.
	let mut run = Run::default();
	for operation in REQUIRED_TOOLS.iter().chain(EXPOSURE_TOOLS) {
		run.builtin(operation, BindingOrigin::Required);
	}
	run.bind_tool(
		QualifiedRef::builtin(SKILL_ASSET_READ),
		"read_asset",
		core_descriptor(SKILL_ASSET_READ).unwrap(),
		"Read Skill assets",
		0,
		BindingOrigin::SkillSupport,
	)
	.skill("packaged", "Packaged", "Follow the notes.");
	let snapshot = run.snapshot();
	// Act
	let catalog = catalog(&snapshot, &run.specs, &[], None).unwrap();
	let selection = select(&catalog, &ExposureState::default());
	let skill = catalog
		.iter()
		.find(|c| c.kind == CapabilityKind::Skill)
		.unwrap();
	let body = registry_skill_body(&snapshot, skill).unwrap();
	// Assert
	assert!(capability(&catalog, "read_asset").mandatory);
	assert!(selection.tools.contains("read_asset"));
	assert!(body.starts_with("Follow the notes.\n\n"));
	assert!(body.contains(&format!("through read_asset with alias {}", skill.alias)));
	assert!(!body.contains(&skill.digest));
	assert!(body.ends_with("\n- notes.md\n"));
	assert!(!body.contains("skill_read"));
	assert_eq!(
		skill.definition_bytes,
		escaped_len(&resident_block(skill, &body))
	);
}

#[rstest]
#[case::eager_tool("tool", 20_000)]
#[case::eager_skill("skill", 40_000)]
fn large_eager_capabilities_are_selected_without_byte_cap_refusal(
	#[case] kind: &str,
	#[case] size: usize,
) {
	let mut run = Run::default();
	run.mandatory();
	if kind == "tool" {
		run.tool("huge", "Huge", size).eager("tool", "huge");
	} else {
		run.skill("huge", "Huge", &"x".repeat(size))
			.eager("skill", "huge");
	}
	let catalog = run.catalog();
	let selection = select(&catalog, &ExposureState::default());
	if kind == "tool" {
		assert!(selection.tools.contains("huge"));
		assert!(selection.usage.schema_bytes >= size);
	} else {
		assert_eq!(selection.skills.len(), 1);
		assert!(selection.usage.skill_bytes >= size);
	}
}

#[test]
fn describe_returns_detail_and_measured_bytes_without_budget() {
	let mut run = Run::default();
	run.mandatory().tool("lookup", "Lookup", 10);
	let catalog = run.catalog();
	let lookup = capability(&catalog, "lookup");
	let described = describe(&catalog, "lookup").unwrap();
	assert_eq!(
		described["detail"],
		serde_json::to_value(&run.specs["lookup"]).unwrap()
	);
	assert!(described.get("digest").is_none());
	assert_eq!(described["bytes"], lookup.definition_bytes);
	assert!(described.get("budget").is_none());
	assert_eq!(described["identity"]["registry"]["id"], "lookup");
	assert_eq!(
		describe(&catalog, "missing"),
		Err(Error::ToolRefused(
			KnowledgeRefusal::CapabilityUnknown.boxed()
		))
	);
}

#[test]
fn policy_accepts_only_deferred_v1_without_budget_fields() {
	let deferred: ExposurePolicy = serde_json::from_value(json!({"version":"deferred@1"})).unwrap();
	assert_eq!(deferred, ExposurePolicy::Deferred);
	deferred.validate().unwrap();
	assert_eq!(
		serde_json::to_value(deferred).unwrap(),
		json!({"version":"deferred@1"})
	);
	for rejected in [
		json!({"version":"legacy@1"}),
		json!({"version":"deferred@1","metadata_bytes":4096}),
		json!({"version":"deferred@1","schema_bytes":16384}),
		json!({"version":"deferred@1","skill_bytes":32768}),
		json!({"version":"deferred@1","tokens":1}),
		json!({"version":"deferred@2"}),
	] {
		assert!(
			serde_json::from_value::<ExposurePolicy>(rejected.clone()).is_err(),
			"{rejected}"
		);
	}
}

#[test]
fn context_and_usage_omit_empty_exposure_but_preserve_loaded_capabilities() {
	let usage = r#"{"input_tokens":1,"output_tokens":2,"context_window":3,"compactions":4}"#;
	let parsed: ContextUsage = serde_json::from_str(usage).unwrap();
	assert_eq!(parsed.exposure, None);
	assert_eq!(serde_json::to_string(&parsed).unwrap(), usage);
	let context = serde_json::to_string(&Context::default()).unwrap();
	assert!(!context.contains("exposure"));
	let parsed: Context = serde_json::from_str(&context).unwrap();
	assert!(parsed.exposure.is_empty());
	assert_eq!(serde_json::to_string(&parsed).unwrap(), context);
	assert!(
		!serde_json::to_string(&parsed.inspection())
			.unwrap()
			.contains("exposure")
	);

	let mut deferred = Context::default();
	deferred.exposure.apply(&ExposureUpdate::Load(Loaded {
		alias: "lookup".into(),
		kind: CapabilityKind::Tool,
		identity: CapabilityIdentity::Registry(reference("lookup")),
		digest: "sha256:a".into(),
		step: 1,
	}));
	let encoded = serde_json::to_string(&deferred).unwrap();
	assert!(encoded.contains(r#""exposure":{"loaded":[{"#));
	assert_eq!(
		serde_json::from_str::<Context>(&encoded).unwrap().exposure,
		deferred.exposure
	);
	assert!(
		serde_json::to_string(&deferred.inspection())
			.unwrap()
			.contains(r#""alias":"lookup""#)
	);
}

#[rstest::rstest]
#[case::text_only(Some(json!(["text"])), "image/png", 1, false)]
#[case::images(Some(json!(["text", "image"])), "image/png", 1, true)]
#[case::expired_route(Some(json!(["text", "image"])), "image/png", -1, false)]
#[case::route_without_png(Some(json!(["text", "image"])), "image/jpeg", 1, false)]
#[case::no_model_definition(None, "image/png", 1, false)]
fn the_agent_model_decides_whether_page_images_can_be_delivered(
	#[case] modalities: Option<Value>,
	#[case] route_format: &str,
	#[case] route_hours_left: i64,
	#[case] reads_images: bool,
) {
	let now = chrono::Utc::now();
	let mut run = Run::default();
	if let Some(modalities) = modalities {
		run.define(entry(
			&reference("model"),
			"model",
			"",
			json!({
				"provider":"openrouter","provider_credential":"openrouter","model_id":"vendor/model","endpoint":"https://openrouter.ai/api/v1",
				"context_window":128000,"provider_max_output_tokens": 1024,"cost":{},"modalities":modalities,
				"media_routes":[{
					"tag":"vendor/route","formats":[route_format],"source":"catalog",
					"verified_at":now - chrono::Duration::hours(2),
					"expires_at":now + chrono::Duration::hours(route_hours_left),
				}],
			}),
		));
	}
	assert_eq!(run.snapshot().model_reads_page_images(), reads_images);
}

#[test]
fn only_journal_tools_may_be_added_outside_the_runs_bindings() {
	let mut run = Run::default();
	let mut catalog = run.mandatory().catalog();
	let spec = |name: &str| ToolSpec {
		name: name.into(),
		description: format!("Intrinsic {name}"),
		parameters: json!({"type":"object"}),
	};
	let intrinsic = ["journal_query", "journal_read", "journal_search"]
		.map(|name| (name.to_owned(), spec(name)))
		.into();

	include_journal_intrinsics(&mut catalog, &intrinsic).unwrap();
	let selection = select(&catalog, &ExposureState::default());
	for name in intrinsic.keys() {
		assert!(capability(&catalog, name).mandatory);
		assert!(selection.tools.contains(name));
	}
	let original = catalog.clone();
	include_journal_intrinsics(&mut catalog, &intrinsic).unwrap();
	assert_eq!(original, catalog);
	for (alias, operation) in [("file_read", "file_read"), ("journal_read", "file_read")] {
		let invalid = [(alias.to_owned(), spec(operation))].into();
		assert!(include_journal_intrinsics(&mut catalog, &invalid).is_err());
		assert_eq!(original, catalog);
	}

	let mut conflicting = Run::default()
		.tool("journal_read", "Another tool", 16)
		.catalog();
	assert!(matches!(
		include_journal_intrinsics(&mut conflicting, &intrinsic),
		Err(Error::Conflict(_))
	));
}

#[test]
fn workspace_memory_lookup_is_deferred_until_loaded_and_excluded_bindings_are_absent() {
	let mut run = Run::default();
	run.mandatory()
		.builtin("memory_lookup", BindingOrigin::Default);
	let mut snapshot = run.snapshot();
	let capabilities = catalog(&snapshot, &run.specs, &[], None).unwrap();
	let lookup = capability(&capabilities, "memory_lookup");
	assert!(!lookup.mandatory && !lookup.eager);

	let state = ExposureState::default();
	let initial = select(&capabilities, &state);
	assert!(initial.index.contains("memory_lookup [tool]"));
	assert!(!initial.tools.contains("memory_lookup"));
	let receipt = load(&capabilities, &state, "memory_lookup", None, 1).unwrap();
	let loaded = applied(&state, &receipt);
	assert!(
		select(&capabilities, &loaded)
			.tools
			.contains("memory_lookup")
	);

	let binding = snapshot
		.bindings
		.iter_mut()
		.find(|binding| binding.identity == QualifiedRef::builtin("memory_lookup"))
		.unwrap();
	binding.excluded_reason = Some("unavailable".into());
	let filtered = catalog(&snapshot, &run.specs, &[], None).unwrap();
	assert!(!select(&filtered, &loaded).tools.contains("memory_lookup"));
	assert!(load(&filtered, &loaded, "memory_lookup", None, 2).is_err());
}

#[test]
fn stored_updates_restore_only_well_formed_loads() {
	let mut state = ExposureState::default();
	let skill = json!({
		"alias":"skill_guide_12345678","kind":"skill",
		"identity":{"registry": {"id": "guide", "version": "1.0.0"}},
		"digest":"sha256:guide", "step":2
	});
	let receipt = json!({"load":skill});
	state.apply_stored_update(receipt.clone()).unwrap();
	state.apply_stored_update(receipt).unwrap();
	assert_eq!(state.loaded.len(), 1);
	assert_eq!(state.loaded[0].alias, "skill_guide_12345678");
	assert!(
		state
			.apply_stored_update(json!({"unknown": skill}))
			.is_err()
	);
	assert_eq!(state.loaded.len(), 1);
	assert!(serde_json::from_value::<ExposureState>(json!({"loaded":[],"unknown":true})).is_err());
	assert!(
		serde_json::from_value::<ExposureEntry>(json!({"generation":1,"unknown":true})).is_err()
	);
}

#[test]
fn tier3_exact_16kib_alias_only_index_omits_nothing_and_one_byte_over_truncates_within_cap() {
	let make_cap = |alias: String, kind: CapabilityKind, description: String| Capability {
		alias: alias.clone(),
		kind,
		identity: CapabilityIdentity::Registry(QualifiedRef {
			id: alias.clone(),
			version: "1.0.0".into(),
		}),
		digest: format!("sha256:{alias}"),
		name: alias,
		description,
		bundle: None,
		companions: vec![],
		companion_bytes: vec![],
		definition_bytes: 64,
		detail: json!({}),
		mandatory: false,
		eager: false,
	};

	// Exact 16,384 escaped bytes: header (135) + 249 * 65-byte skill lines (16,185)
	// + 1 * 54-byte skill line + 1 * 10-byte tool line = 16,384.
	let long_desc = "D".repeat(160);
	let mut exact_catalog: Vec<Capability> = (0..249)
		.map(|i| {
			let alias = format!("skill_{i:03}_{}", "a".repeat(45));
			assert_eq!(alias.len(), 55);
			make_cap(alias, CapabilityKind::Skill, long_desc.clone())
		})
		.collect();
	let penultimate = format!("skill_last_{}", "b".repeat(33));
	assert_eq!(penultimate.len(), 44);
	exact_catalog.push(make_cap(
		penultimate,
		CapabilityKind::Skill,
		long_desc.clone(),
	));
	exact_catalog.push(make_cap(
		"z".into(),
		CapabilityKind::Tool,
		long_desc.clone(),
	));

	let exact = select(&exact_catalog, &ExposureState::default());
	assert_eq!(
		exact.index_omitted, 0,
		"exact 16 KiB tier 3 must omit nothing"
	);
	assert_eq!(escaped_len(&exact.index), INDEX_BYTES);
	assert!(exact.index.contains("z [tool]\n"));

	// One byte over the 16 KiB ceiling must truncate and stay within INDEX_BYTES.
	let mut over_catalog = exact_catalog;
	over_catalog[249].alias.push('x');
	let over = select(&over_catalog, &ExposureState::default());
	assert!(over.index_omitted > 0);
	assert!(
		escaped_len(&over.index) <= INDEX_BYTES,
		"truncated tier 3 exceeded INDEX_BYTES: {}",
		escaped_len(&over.index)
	);
	assert!(
		over.index.ends_with(&format!(
			"{} more — use capability_search\n",
			over.index_omitted
		)),
		"{}",
		over.index
	);

	// Escaped UTF-8 / quotes / newlines inside descriptions are accounted for by escaped_len.
	let escaped_desc = "Line 1 \"quoted\" 日本語\nLine 2".repeat(12);
	let mut utf8_catalog: Vec<Capability> = (0..260)
		.map(|i| {
			let alias = format!("skill_utf8_{i:03}_{}", "k".repeat(42));
			make_cap(alias, CapabilityKind::Skill, escaped_desc.clone())
		})
		.collect();
	utf8_catalog.push(make_cap("t".into(), CapabilityKind::Tool, escaped_desc));
	let utf8 = select(&utf8_catalog, &ExposureState::default());
	assert!(utf8.index_omitted > 0);
	assert!(escaped_len(&utf8.index) <= INDEX_BYTES);
}

#[test]
fn in_history_state_and_entries_round_trip_after_mandatory_digest_change() {
	let make_tool = |alias: &str, digest: &str, mandatory: bool| Capability {
		alias: alias.into(),
		kind: CapabilityKind::Tool,
		identity: CapabilityIdentity::Registry(QualifiedRef {
			id: format!("aidash.{alias}"),
			version: "1.0.0".into(),
		}),
		digest: digest.into(),
		name: alias.into(),
		description: alias.into(),
		bundle: None,
		companions: vec![],
		companion_bytes: vec![],
		definition_bytes: 100,
		detail: json!({}),
		mandatory,
		eager: false,
	};

	// Case 1: empty mandatory set, fresh in-history HeadSnapshot.
	let mut empty_state = ExposureState::default();
	empty_state.decide_delivery(true, true);
	empty_state.advance(&[make_tool("deferred_tool", "sha256:d1", false)]);
	let encoded_empty = serde_json::to_value(&empty_state).unwrap();
	let decoded_empty: ExposureState = serde_json::from_value(encoded_empty).unwrap();
	assert_eq!(decoded_empty, empty_state);
	assert!(decoded_empty.head.as_ref().unwrap().tools.is_empty());
	assert_eq!(decoded_empty.head.as_ref().unwrap().index_omitted, 0);

	// Case 2: populated mandatory set, then mandatory digest change triggers Head Rebase.
	let mut catalog = vec![
		make_tool("message_read", "sha256:t1", true),
		make_tool("deferred_tool", "sha256:d1", false),
	];
	let mut state = ExposureState::default();
	state.decide_delivery(true, true);
	state.advance(&catalog);
	catalog[0].digest = "sha256:t2".into();
	assert!(state.advance(&catalog).rebased);
	let encoded_changed = serde_json::to_value(&state).unwrap();
	let decoded_changed: ExposureState = serde_json::from_value(encoded_changed).unwrap();
	assert_eq!(decoded_changed.head_generation, 1);
	assert!(
		decoded_changed
			.head
			.as_ref()
			.unwrap()
			.tools
			.contains("message_read")
	);
	assert!(
		decoded_changed
			.head
			.as_ref()
			.unwrap()
			.exposed
			.contains(&("message_read".into(), "sha256:t2".into()))
	);
	assert!(!decoded_changed.fallback);
	assert!(decoded_changed.loaded.is_empty());
	assert!(decoded_changed.pending.is_empty());
	assert!(decoded_changed.appended.is_empty());
	assert_eq!(decoded_changed.delivery, Some(ExposureDelivery::InHistory));
	assert!(decoded_changed.head.as_ref().unwrap().skills.is_empty());
	assert!(!decoded_changed.head.as_ref().unwrap().index.is_empty());

	// A Skill entry is restored with the head generation that delivered it.
	let entry = ExposureEntry {
		generation: 1,
		tools: vec![],
		skills: vec![EntrySkill {
			alias: "skill_a".into(),
			text: "Body".into(),
		}],
	};
	let decoded_entry: ExposureEntry =
		serde_json::from_value(serde_json::to_value(&entry).unwrap()).unwrap();
	assert_eq!(decoded_entry.generation, 1);
	assert_eq!(decoded_entry.skills.len(), 1);
	assert!(decoded_entry.tools.is_empty());
	assert_eq!(decoded_entry, entry);
}
