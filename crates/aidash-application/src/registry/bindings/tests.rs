use super::*;
use crate::ports::bindings::StoredAgentPlugin;
use aidash_domain::ForbiddenReason;
use aidash_domain::tool::{ToolContract, providers::*};
use async_trait::async_trait;
use serde_json::{Value, json};

mod agent_plugins;
mod plugin_tools;

const NODE: &str = "aidash://node-a";
/// Assemble the Run's tools as a worker does, with its task's token.
async fn resolve_tools(
	resolver: &execution::PinnedResolver,
	run: &Run,
) -> Result<crate::ports::execution::Tools> {
	crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| resolver.tools(outside, run).await,
	))
	.await
}
fn reference(id: &str) -> QualifiedRef {
	QualifiedRef {
		registry_deployment: NODE.into(),
		id: id.into(),
		version: "1.0.0".into(),
	}
}
fn entry(id: &str, kind: &str, config: Value) -> Entry {
	Entry {
		binding_normalization: None,
		installation: None,
		id: id.into(),
		version: "1.0.0".into(),
		kind: kind.into(),
		name: BTreeMap::from([("en".into(), id.into())]),
		description: BTreeMap::from([("en".into(), id.into())]),
		capabilities: vec![],
		tags: vec![],
		languages: vec![],
		schema: json!({"type":"object"}),
		config,
	}
}
struct Catalog {
	entries: BTreeMap<QualifiedRef, Entry>,
	reject_installations: bool,
	plugins: BTreeMap<String, StoredAgentPlugin>,
}
impl Catalog {
	fn new() -> Self {
		let mut result = Self {
			entries: BTreeMap::new(),
			reject_installations: false,
			plugins: BTreeMap::new(),
		};
		result.insert(entry("model", "model", json!({})));
		result.insert(
			aidash_domain::registry::bindings::source_defaults::workspace_observation().unwrap(),
		);
		for definition in aidash_domain::registry::bindings::memory_defaults::definitions().unwrap()
		{
			result.insert(definition);
		}
		for operation in crate::registry::system::operations() {
			result.core(operation);
			if matches!(
				operation,
				"workspace_read"
					| "workspace_observe"
					| "workspace_message"
					| "subnode_task"
					| "skill_asset_read"
					| "capability_search"
					| "capability_describe"
					| "capability_load"
					| "agent_discover"
					| "task_create" | "task_delegate"
			) {
				result.insert(entry(
					&format!("aidash.{operation}"),
					"tool",
					serde_json::to_value(core_descriptor(NODE, operation).unwrap()).unwrap(),
				));
			}
		}
		result
	}
	fn insert(&mut self, entry: Entry) {
		let mut id = reference(&entry.id);
		id.version = entry.version.clone();
		self.entries.insert(id, entry);
	}
	fn core(&mut self, operation: &str) -> QualifiedRef {
		let descriptor = core_descriptor(NODE, operation).unwrap();
		let reference = QualifiedRef::builtin(NODE, operation);
		let mut definition = entry(
			&reference.id,
			"tool",
			serde_json::to_value(descriptor).unwrap(),
		);
		definition.version = reference.version.clone();
		self.insert(definition);
		if operation == "workspace_read" {
			let mut current = self.entries[&reference].clone();
			current.version = "1.0.1".into();
			self.insert(current);
		}
		// The Sandboxed group's current declaration (Working Area removal).
		if operation == "apply_patch" {
			let mut current = self.entries[&reference].clone();
			current.version = "1.1.0".into();
			self.insert(current);
		}
		if matches!(operation, "file_read" | "file_search" | "attachment_copy") {
			// The declarations from before #745 stay seeded for pinned Agents.
			let mut previous = self.entries[&reference].clone();
			previous.version = "1.0.0".into();
			self.insert(previous);
		}
		reference
	}
	fn bundle(&mut self, id: &str, members: Vec<QualifiedRef>) -> QualifiedRef {
		self.insert(entry(id, "bundle", json!({"members":members})));
		reference(id)
	}
}
#[async_trait]
impl BindingCatalog for Catalog {
	async fn agent_plugin(&mut self, digest: &str) -> Result<Option<StoredAgentPlugin>> {
		Ok(self.plugins.get(digest).cloned())
	}
	async fn definition(&mut self, reference: &QualifiedRef) -> Result<Entry> {
		self.entries
			.get(reference)
			.cloned()
			.ok_or_else(|| Error::NotFound(reference.id.clone()))
	}
	async fn installation(&mut self, _: &aidash_domain::registry::Projection) -> Result<()> {
		if self.reject_installations {
			Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))
		} else {
			Ok(())
		}
	}
	async fn source(&mut self, _: &Entry) -> Result<()> {
		Ok(())
	}
}
struct Providers {
	unavailable: Option<String>,
}
impl ProviderCatalog for Providers {
	fn decision_implementation(
		&self,
		config: &aidash_domain::decision::DeciderConfig,
	) -> Result<String> {
		config.validate()?;
		if self.unavailable.as_deref() == Some("decision") {
			return Err(Error::Invalid("DECISION_PROVIDER_UNAVAILABLE".into()));
		}
		Ok("node-a/decision-adapter-v2".into())
	}
	fn contract(
		&self,
		descriptor: &ToolDescriptor,
		identity: &QualifiedRef,
	) -> Result<ToolContract> {
		Ok(descriptor.declared_contract(identity.clone())?)
	}
	fn implementation(&self, descriptor: &ToolDescriptor) -> Result<String> {
		if self.unavailable.as_deref() == Some(&descriptor.operation) {
			return Err(Error::Invalid(format!(
				"PROVIDER_UNAVAILABLE: {}",
				descriptor.operation
			)));
		}
		Ok("test-implementation".into())
	}
}
#[tokio::test]
async fn configurator_pins_offered_sandbox_tools_and_their_lifecycle() {
	use crate::registry::system::configurator::{self, SANDBOX};
	let [guide, agent] = configurator::definitions(NODE).unwrap();
	let mut catalog = Catalog::new();
	catalog.insert(guide);
	catalog.insert(crate::registry::system::skills::configuring_apps_and_scripts().unwrap());
	let companions = ["shell_poll", "shell_cancel", "python_poll", "python_cancel"];
	for name in SANDBOX.iter().copied().chain(companions) {
		catalog.core(name);
	}
	let root = QualifiedRef {
		registry_deployment: NODE.into(),
		id: agent.id.clone(),
		version: agent.version.clone(),
	};
	for unavailable in [None, Some("shell")] {
		let providers = Providers {
			unavailable: unavailable.map(str::to_owned),
		};
		if unavailable.is_some() {
			catalog
				.entries
				.remove(&QualifiedRef::builtin(NODE, "shell"));
		}
		let snapshot = resolve(&mut catalog, &providers, root.clone(), &agent, false)
			.await
			.unwrap();
		snapshot.validate().unwrap();
		for name in SANDBOX.iter().copied().chain(companions) {
			let offered =
				unavailable.is_none() || !matches!(name, "shell" | "shell_poll" | "shell_cancel");
			assert_eq!(
				snapshot
					.bindings
					.iter()
					.any(|b| b.alias.as_deref() == Some(name)),
				offered,
				"{name}"
			);
		}
	}
}

#[tokio::test]
async fn configurator_tool_specs_explain_scratch_paths() {
	use crate::registry::system::configurator::{self, SANDBOX};
	let [guide, agent] = configurator::definitions(NODE).unwrap();
	let mut catalog = Catalog::new();
	catalog.insert(guide);
	catalog.insert(crate::registry::system::skills::configuring_apps_and_scripts().unwrap());
	for name in SANDBOX.iter().copied().chain([
		"shell_poll",
		"shell_cancel",
		"python_poll",
		"python_cancel",
	]) {
		catalog.core(name);
	}
	for name in ["shell", "code_interpreter"] {
		let id = QualifiedRef::builtin(NODE, name);
		catalog.entries.get_mut(&id).unwrap().schema = json!({
			"type": "object",
			"properties": {"timeout_seconds": {"description": "Changes under /work are saved."}},
		});
	}
	let root = QualifiedRef {
		registry_deployment: NODE.into(),
		id: agent.id.clone(),
		version: agent.version.clone(),
	};
	let snapshot = resolve(&mut catalog, &providers(), root, &agent, false)
		.await
		.unwrap();
	let specs = execution::bound_specifications(&snapshot, |binding, descriptor| {
		Ok(ToolSpec {
			name: descriptor.operation,
			description: String::new(),
			parameters: binding.definition.schema.clone(),
		})
	})
	.unwrap();
	for name in ["shell", "code_interpreter"] {
		let spec = &specs[name];
		assert!(
			spec.description
				.contains("/scratch and /work are two mounts of the same Scratch Space")
		);
		let timeout = spec.parameters["properties"]["timeout_seconds"]["description"]
			.as_str()
			.unwrap();
		assert!(timeout.contains("Time limit"));
		assert!(!timeout.contains("saved"));
	}
	for name in ["file_read", "file_search"] {
		assert!(specs[name].description.contains("relative to /scratch"));
	}
}
fn agent_config() -> AgentBindings {
	serde_json::from_value(json!({"model":{"id":"model","version":"1.0.0"},"instructions":"Test","exposure":{"version":"deferred@1"}}))
		.unwrap()
}
fn agent_entry(config: &AgentBindings) -> Entry {
	entry("agent", "agent", serde_json::to_value(config).unwrap())
}
fn providers() -> Providers {
	Providers { unavailable: None }
}
async fn snapshot(
	catalog: &mut Catalog,
	config: &AgentBindings,
	remote: bool,
) -> Result<BindingSnapshot> {
	resolve(
		catalog,
		&providers(),
		reference("agent"),
		&agent_entry(config),
		remote,
	)
	.await
}

#[tokio::test]
async fn develop_normalization_keeps_legacy_tool_versions() {
	let mut config = agent_config();
	config
		.bindings
		.push(aidash_domain::registry::bindings::Binding::tool(reference(
			"aidash.subnode_task",
		)));
	let mut agent = agent_entry(&config);
	agent.normalize_agent(NODE).unwrap();
	for binding in &mut agent.binding_normalization.as_mut().unwrap().bindings {
		if binding.binding.target.id.as_str() == "aidash.subnode_task" {
			binding.binding.target.version = "1.0.0".into();
		}
	}
	let original = agent.binding_normalization.clone();
	let resolved = resolve(
		&mut Catalog::new(),
		&providers(),
		reference("agent"),
		&agent,
		false,
	)
	.await
	.unwrap();
	assert_eq!(
		resolved
			.definitions
			.iter()
			.find(|definition| definition.identity == resolved.agent)
			.unwrap()
			.definition
			.binding_normalization,
		original
	);
	assert!(
		resolved
			.bindings
			.iter()
			.any(|binding| binding.identity.id == "aidash.subnode_task"
				&& binding.identity.version == "1.0.0")
	);
}

#[tokio::test]
async fn previously_normalized_agent_resolves_without_rewriting_its_builtin_bindings() {
	let mut agent = agent_entry(&agent_config());
	agent.normalize_agent(NODE).unwrap();
	let saved = agent.binding_normalization.as_mut().unwrap();
	// Saved before #1008, it binds the Workspace tools the Thread tools replace.
	for binding in &mut saved.bindings {
		let former = binding
			.binding
			.target
			.id
			.strip_prefix("aidash.")
			.and_then(aidash_domain::tool::thread_tools::former);
		if let Some(former) = former {
			binding.binding.target =
				aidash_domain::registry::bindings::QualifiedRef::builtin(NODE, former);
			if binding.binding.alias.is_some() {
				binding.binding.alias = Some(former.into());
			}
		}
	}
	// A normalization saved before #640 and #639 has neither default, nor
	// the Schedule tools #557 added later.
	saved.bindings.retain(|binding| {
		!matches!(
			binding.binding.target.id.as_str(),
			"aidash.attachment_copy"
				| "aidash.workspace_search"
				| "aidash.duty_create"
				| "aidash.duty_list"
				| "aidash.duty_update"
				| "aidash.duty_delete"
		)
	});
	for binding in &mut saved.bindings {
		if matches!(
			binding.binding.target.id.as_str(),
			"aidash.workspace_read"
				| "aidash.task_create"
				| "aidash.task_delegate"
				| "aidash.workspace_observe"
				| "aidash.workspace_message"
				| "aidash.subnode_task"
				| "aidash.file_read"
				| "aidash.file_search"
				| "aidash.skill_asset_read"
				| "aidash.capability_search"
				| "aidash.capability_describe"
				| "aidash.capability_load"
				| "aidash.agent_discover"
				| "aidash.workspace_wait"
		) {
			binding.binding.target.version = "1.0.0".into();
		}
	}
	let original = agent.binding_normalization.clone();
	let resolved = resolve(
		&mut Catalog::new(),
		&providers(),
		reference("agent"),
		&agent,
		false,
	)
	.await
	.unwrap();
	resolved.validate().unwrap();
	let root = resolved
		.definitions
		.iter()
		.find(|definition| definition.identity == resolved.agent)
		.unwrap();
	assert_eq!(root.definition.binding_normalization, original);
	assert!(
		resolved
			.bindings
			.iter()
			.any(|binding| binding.identity.id == "aidash.workspace_read"
				&& binding.identity.version == "1.0.0")
	);
	assert!(!resolved.bindings.iter().any(|binding| matches!(
		binding.identity.id.as_str(),
		"aidash.attachment_copy" | "aidash.workspace_search"
	)));
}

#[rstest::rstest]
#[case("reference_attachments", 1, 1, false, true)]
#[case("reference_attachments", 1, 1, true, false)]
#[case("reference_attachments", 129, 128, false, false)]
#[case("skill_attachments", 1, 1, false, true)]
#[case("skill_attachments", 1, 1, true, false)]
#[case("skill_attachments", 9, 8, false, false)]
#[case("skill_roots", 1, 1, false, true)]
#[case("skill_roots", 1, 1, true, false)]
#[case("skill_roots", 5, 4, false, false)]
#[tokio::test]
async fn mounted_source_aggregation_rejects_ambiguous_ids_and_shared_limits(
	#[case] adapter: &str,
	#[case] first_count: usize,
	#[case] second_count: usize,
	#[case] duplicate: bool,
	#[case] accepted: bool,
	#[values(false, true)] remote: bool,
) {
	fn source(adapter: &str, count: usize, offset: usize) -> Value {
		let ids = (offset..offset + count).map(|id| uuid::Uuid::from_u128(id as u128));
		match adapter {
			"reference_attachments" => {
				json!({"adapter":adapter,"references":ids.map(|id|json!({"reference_id":id,"digest":"a".repeat(64),"path":format!("{id}.md")})).collect::<Vec<_>>()})
			}
			"skill_attachments" => json!({"adapter":adapter,"attachments":ids.map(|id| {
				let mut skill: aidash_domain::capabilities::SkillAttachment = serde_json::from_value(json!({"skill_id":id,"origin":"fixture","digest":"","instructions":"---\nname: test\ndescription: Fixture\n---\nRead this.","files":[]})).unwrap();
				skill.digest = aidash_domain::capabilities::skills::content_digest(&skill);
				skill
			}).collect::<Vec<_>>()}),
			_ => {
				json!({"adapter":adapter,"roots":(offset..offset+count).map(|id|format!("root-{id}/.agents/skills")).collect::<Vec<_>>()})
			}
		}
	}
	let mut catalog = Catalog::new();
	let mut config = agent_config();
	for (id, count, offset) in [
		("first", first_count, 1),
		("second", second_count, if duplicate { 1 } else { 21 }),
	] {
		catalog.insert(entry(
			id,
			"source",
			json!({"schema_version":1,"source":source(adapter,count,offset)}),
		));
		config.bindings.push(Binding {
			kind: BindingKind::Source,
			target: reference(id),
			alias: None,
			narrow: Default::default(),
			members: vec![],
			exposure: None,
		});
	}
	let result = snapshot(&mut catalog, &config, remote).await;
	assert_eq!(result.is_ok(), accepted, "{adapter}: {result:?}");
	if let Ok(snapshot) = result {
		snapshot.validate().unwrap();
		aidash_domain::registry::AgentConfig::from_snapshot(&snapshot).unwrap();
	} else {
		assert!(result.unwrap_err().to_string().contains("aggregate"));
	}
}

#[tokio::test]
async fn defaults_are_exact_and_a_saved_snapshot_is_immutable() {
	let mut catalog = Catalog::new();
	let saved = snapshot(&mut catalog, &agent_config(), false)
		.await
		.unwrap();
	let encoded = serde_json::to_value(&saved).unwrap();
	catalog
		.entries
		.get_mut(&QualifiedRef::builtin(NODE, "workspace_read"))
		.unwrap()
		.name
		.insert("en".into(), "changed".into());
	assert_eq!(serde_json::to_value(&saved).unwrap(), encoded);
	assert_eq!(
		saved.bindings.len(),
		REQUIRED_TOOLS.len()
			+ DEFAULT_TOOLS.len()
			+ aidash_domain::registry::bindings::EXPOSURE_TOOLS.len()
			+ 2
	);
	// Model and thread source dependencies remain pinned; the built-in
	// memory's RRF and UTF-8 algorithms are internal implementation details.
	assert_eq!(saved.definitions.len(), saved.bindings.len() + 2);
	let recovered: BindingSnapshot = serde_json::from_value(encoded).unwrap();
	recovered.validate().unwrap();
}
#[tokio::test]
async fn missing_required_and_tampered_definitions_fail_closed() {
	let mut catalog = Catalog::new();
	let mut saved = snapshot(&mut catalog, &agent_config(), false)
		.await
		.unwrap();
	saved
		.bindings
		.retain(|binding| binding.alias.as_deref() != Some("thread_read"));
	assert!(saved.validate().is_err());
	let mut saved = snapshot(&mut catalog, &agent_config(), false)
		.await
		.unwrap();
	saved.definitions[0]
		.definition
		.name
		.insert("en".into(), "changed".into());
	assert!(saved.validate().is_err());
	catalog
		.entries
		.remove(&QualifiedRef::builtin(NODE, "human_request"));
	assert!(
		snapshot(&mut catalog, &agent_config(), false)
			.await
			.is_err()
	);
}
#[tokio::test]
async fn a_python_start_pins_its_poll_and_cancel_companions() {
	let mut catalog = Catalog::new();
	let mut config = agent_config();
	let code = catalog.core("code_interpreter");
	catalog.core("python_poll");
	catalog.core("python_cancel");
	let bundle = catalog.bundle("python", vec![code]);
	config.bindings.push(Binding {
		kind: BindingKind::Bundle,
		target: bundle,
		alias: None,
		narrow: Narrowing::default(),
		members: vec![],
		exposure: None,
	});
	let saved = snapshot(&mut catalog, &config, false).await.unwrap();
	for operation in ["code_interpreter", "python_poll", "python_cancel"] {
		assert_eq!(
			saved
				.bindings
				.iter()
				.filter(|binding| binding.alias.as_deref() == Some(operation))
				.count(),
			1
		);
	}
	assert_eq!(
		saved
			.bindings
			.iter()
			.filter(|binding| binding.origin == BindingOrigin::Companion)
			.count(),
		2
	);
}
#[tokio::test]
async fn selecting_async_start_also_pins_companions_but_not_other_starts() {
	let mut catalog = Catalog::new();
	let mut config = agent_config();
	let code = catalog.core("code_interpreter");
	let shell = catalog.core("shell");
	catalog.core("shell_poll");
	catalog.core("shell_cancel");
	catalog.core("python_poll");
	catalog.core("python_cancel");
	let bundle = catalog.bundle("host", vec![code.clone(), shell]);
	config.bindings.push(Binding {
		kind: BindingKind::Bundle,
		target: bundle,
		alias: None,
		narrow: Narrowing::default(),
		members: vec![code.id],
		exposure: None,
	});
	let saved = snapshot(&mut catalog, &config, false).await.unwrap();
	assert!(
		saved
			.bindings
			.iter()
			.any(|binding| binding.alias.as_deref() == Some("python_poll"))
	);
	assert!(
		!saved
			.bindings
			.iter()
			.any(|binding| binding.alias.as_deref() == Some("shell"))
	);
}
#[tokio::test]
async fn incompatible_companions_cycles_and_undeclared_members_are_rejected() {
	let mut catalog = Catalog::new();
	let mut config = agent_config();
	let shell = catalog.core("shell");
	catalog.core("shell_poll");
	catalog.core("shell_cancel");
	let poll = catalog
		.entries
		.get_mut(&QualifiedRef::builtin(NODE, "shell_poll"))
		.unwrap();
	poll.config = serde_json::to_value(core_descriptor(NODE, "python_poll").unwrap()).unwrap();
	config.bindings.push(Binding::tool(shell));
	assert!(snapshot(&mut catalog, &config, false).await.is_err());
	let mut catalog = Catalog::new();
	let mut config = agent_config();
	let cycle = catalog.bundle("cycle", vec![reference("cycle")]);
	config.bindings.push(Binding {
		kind: BindingKind::Bundle,
		target: cycle,
		alias: None,
		narrow: Narrowing::default(),
		members: vec![],
		exposure: None,
	});
	assert!(snapshot(&mut catalog, &config, false).await.is_err());
	config.bindings[0].members = vec!["absent".into()];
	assert!(snapshot(&mut catalog, &config, false).await.is_err());
}
#[tokio::test]
async fn alias_collisions_are_checked_after_expansion() {
	let mut catalog = Catalog::new();
	let mut config = agent_config();
	let get = catalog.core("outbound_get");
	let patch = catalog.core("apply_patch");
	let mut a = Binding::tool(get);
	a.alias = Some("lookup".into());
	let mut b = Binding::tool(patch);
	b.alias = Some("lookup".into());
	config.bindings = vec![a, b];
	assert!(snapshot(&mut catalog, &config, false).await.is_err());
	config.bindings.pop();
	config.bindings[0].alias = Some("thread_read".into());
	assert!(snapshot(&mut catalog, &config, false).await.is_err());
}
#[test]
fn memory_builtins_use_the_default_provider_without_an_explicit_provider() {
	use crate::test_support::{agent, binding, entry, resolve, try_resolve};
	let node = "aidash://node-a";
	let built_in_memory = ["memory_list", "memory_grep", "memory_read", "memory_amend"];
	let memory_tools = |saved: &BindingSnapshot| -> Vec<Option<String>> {
		saved
			.bindings
			.iter()
			.filter(|b| {
				built_in_memory
					.iter()
					.any(|tool| b.identity.id == format!("aidash.{tool}"))
			})
			.inspect(|b| {
				assert_eq!(b.origin, BindingOrigin::Default);
				assert_eq!(
					b.excluded_reason.is_some(),
					b.provider_implementation.is_none()
				);
			})
			.map(|b| b.excluded_reason.clone())
			.collect()
	};
	let entries = crate::test_support::builtin_entries(node);
	let deferred = serde_json::to_value(aidash_domain::exposure::ExposurePolicy::Deferred).unwrap();
	let mut default_agent = agent("agent");
	default_agent.config["exposure"] = deferred.clone();
	let saved = resolve(node, &default_agent, false, entries.clone());
	let reasons = memory_tools(&saved);
	assert_eq!(reasons, vec![None; 4]);
	saved.operation("memory_read").unwrap();

	let mut root = agent("agent");
	root.config["exposure"] = deferred;
	root.config["bindings"] = json!([binding("tool", node, "aidash.memory_read")]);
	let saved = resolve(node, &root, false, entries.clone());
	assert_eq!(
		aidash_domain::registry::AgentConfig::from_snapshot(&saved)
			.unwrap()
			.memory
			.unwrap()
			.id,
		"aidash.memory"
	);
	assert!(saved.operation("memory_read").is_ok());
	for adapter in ["semantic_memory", "conversation_memory"] {
		let mut entries = entries.clone();
		entries.push(entry(
			adapter,
			"memory",
			json!({"schema_version":1,"source":{"adapter":adapter}}),
		));
		root.config["bindings"] = json!([binding("memory", node, adapter)]);
		assert!(
			try_resolve(node, &root, false, entries)
				.unwrap_err()
				.to_string()
				.contains("built in")
		);
	}
}
#[tokio::test]
async fn remote_defaults_have_durable_exclusion_reasons_and_explicit_inputs_fail() {
	let mut catalog = Catalog::new();
	let mut config = agent_config();
	let saved = resolve(
		&mut catalog,
		&Providers {
			unavailable: Some("duty_list".into()),
		},
		reference("agent"),
		&agent_entry(&config),
		true,
	)
	.await
	.unwrap();
	let files = saved
		.bindings
		.iter()
		.find(|binding| binding.identity.id == "aidash.duty_list")
		.unwrap();
	assert!(files.excluded_reason.is_some());
	assert!(files.provider_implementation.is_none());
	assert!(
		saved
			.bindings
			.iter()
			.any(|binding| binding.alias.as_deref() == Some("human_request")
				&& binding.excluded_reason.is_none())
	);
	config
		.bindings
		.push(Binding::tool(QualifiedRef::builtin(NODE, "duty_list")));
	assert!(snapshot(&mut catalog, &config, true).await.is_err());
}

#[tokio::test]
async fn recovered_remote_snapshots_preserve_exclusions_and_provider_evidence_at_run_boundaries() {
	let saved = snapshot(&mut Catalog::new(), &agent_config(), true)
		.await
		.unwrap();
	assert!(saved.remote);
	let encoded = serde_json::to_value(&saved).unwrap();
	let recovered: BindingSnapshot = serde_json::from_value(encoded.clone()).unwrap();
	recovered.validate().unwrap();
	let mut missing_placement = encoded;
	missing_placement.as_object_mut().unwrap().remove("remote");
	assert!(serde_json::from_value::<BindingSnapshot>(missing_placement).is_err());

	let mut run = admitted_run().await;
	run.context.binding_snapshot = None;
	run.home_node = "aidash://home/brave-otter-k3m9q2xa".into();
	run.bind(recovered).unwrap();
	let live = Arc::new(Live::new());
	let resolver = execution::PinnedResolver {
		providers: live.clone(),
		authority: live.clone(),
		sessions: None,
	};
	let tools = resolve_tools(&resolver, &run).await.unwrap();
	// A Never tool stays out; a listable one stays a candidate (ADR 0139).
	assert!(!tools.contains_key("duty_list"));
	assert!(!live.steps.lock().unwrap()[0].contains_key("aidash.duty_list"));
	// A remote Run hands work on through its Home, so these stay candidates (#1013).
	assert!(tools.contains_key("agent_discover"));
	assert!(tools.contains_key("task_delegate"));
	assert!(tools.contains_key("thread_read"));
	assert!(tools.contains_key("human_request"));

	for mutation in 0..6 {
		let mut altered = saved.clone();
		let memory = altered
			.bindings
			.iter_mut()
			.find(|binding| binding.alias.as_deref() == Some("duty_list"))
			.unwrap();
		match mutation {
			0 => {
				memory.excluded_reason = None;
				memory.provider_implementation = Some("injected-implementation".into());
			}
			1 => memory.excluded_reason = Some("different reason".into()),
			2 => memory.provider_implementation = Some("injected-implementation".into()),
			3 => memory.provider_contract_digest = Some("changed-contract".into()),
			4 => altered.remote = false,
			5 => {
				let read = altered
					.bindings
					.iter_mut()
					.find(|binding| binding.alias.as_deref() == Some("thread_read"))
					.unwrap();
				read.provider_implementation = None;
			}
			_ => unreachable!(),
		}
		let altered: BindingSnapshot =
			serde_json::from_value(serde_json::to_value(altered).unwrap()).unwrap();
		assert!(altered.validate().is_err(), "mutation {mutation}");
		run.context.binding_snapshot = None;
		assert!(run.bind(altered.clone()).is_err(), "mutation {mutation}");
		assert!(run.context.binding_snapshot.is_none());
		run.context.binding_snapshot = Some(Box::new(altered));
		assert!(
			resolve_tools(&resolver, &run).await.is_err(),
			"mutation {mutation}"
		);
	}

	let mut local = snapshot(&mut Catalog::new(), &agent_config(), false)
		.await
		.unwrap();
	assert!(!local.remote);
	let memory = local
		.bindings
		.iter_mut()
		.find(|binding| binding.alias.as_deref() == Some("duty_list"))
		.unwrap();
	memory.excluded_reason = Some("provider contract is ineligible for remote execution".into());
	memory.provider_implementation = None;
	assert!(local.validate().is_err());
}
#[tokio::test]
async fn installed_exact_revisions_and_current_provider_availability_are_required() {
	let mut catalog = Catalog::new();
	let mut config = agent_config();
	let get = catalog.core("outbound_get");
	catalog.entries.get_mut(&get).unwrap().installation =
		Some(aidash_domain::registry::Projection {
			contract: 1,
			tenant: "tenant".into(),
			installation: "install".into(),
			revision: 2,
		});
	config.bindings.push(Binding::tool(get));
	catalog.reject_installations = true;
	assert!(snapshot(&mut catalog, &config, false).await.is_err());
	catalog.reject_installations = false;
	assert!(
		resolve(
			&mut catalog,
			&Providers {
				unavailable: Some("outbound_get".into())
			},
			reference("agent"),
			&agent_entry(&config),
			false
		)
		.await
		.is_err()
	);
}
#[tokio::test]
async fn node_identity_cannot_be_replaced_by_a_same_named_local_definition() {
	let mut catalog = Catalog::new();
	let mut config = agent_config();
	let mut target = catalog.core("outbound_get");
	target.registry_deployment = "aidash://other".into();
	config.bindings.push(Binding::tool(target));
	assert!(snapshot(&mut catalog, &config, false).await.is_err());
}
#[tokio::test]
async fn bundle_selections_reject_undeclared_ids_with_complete_defaults() {
	for nested in [false, true] {
		let mut catalog = Catalog::new();
		let get = catalog.core("outbound_get");
		let selected = if nested {
			catalog.bundle("inner", vec![get])
		} else {
			get
		};
		let bundle = catalog.bundle("coordinator-tools", vec![selected.clone()]);
		let mut coordinator = agent_config();
		coordinator.bindings.push(Binding {
			kind: BindingKind::Bundle,
			target: bundle,
			alias: None,
			narrow: Default::default(),
			members: vec![selected.id.clone()],
			exposure: None,
		});
		let valid = entry(
			"coordinator",
			"agent",
			serde_json::to_value(&coordinator).unwrap(),
		);
		resolve(
			&mut catalog,
			&providers(),
			reference("coordinator"),
			&valid,
			false,
		)
		.await
		.unwrap();
		for members in [
			vec!["absent".into()],
			vec![selected.id.clone(), "absent".into()],
		] {
			coordinator.bindings[0].members = members;
			let invalid = entry(
				"coordinator",
				"agent",
				serde_json::to_value(&coordinator).unwrap(),
			);
			let error = resolve(
				&mut catalog,
				&providers(),
				reference("coordinator"),
				&invalid,
				false,
			)
			.await
			.unwrap_err();
			assert!(matches!(&error, Error::Invalid(message) if message.contains("undeclared")));
		}
	}
}

use crate::ports::{
	bindings::{BindingAuthority, BindingDemand, BindingResolver, ProviderSet},
	execution::ExecutionTool,
};

#[tokio::test]
async fn complete_snapshot_retains_delegation_dependencies_and_rejects_wrong_kinds() {
	let mut catalog = Catalog::new();
	let mut config = agent_config();
	catalog.insert(agent_entry(&config));
	let mut delegated = agent_config();
	delegated.model = Some(reference("delegated-model").local());
	catalog.insert(entry(
		"delegate",
		"agent",
		serde_json::to_value(&delegated).unwrap(),
	));
	catalog.insert(entry("delegated-model", "model", json!({})));
	let descriptor = ToolDescriptor {
		registry_deployment: NODE.into(),
		provider: "integration.agent@1".into(),
		operation: "invoke".into(),
		default_alias: "delegate_peer".into(),
		tier: ToolTier::Integration,
		narrow: Default::default(),
		lifecycle: None,
		transport: Some(aidash_domain::tool::ToolConfig::Agent {
			node_id: NODE.into(),
			agent: reference("delegate").local(),
		}),
	};
	catalog.insert(entry(
		"delegation",
		"tool",
		serde_json::to_value(descriptor).unwrap(),
	));
	config.bindings.push(Binding::tool(reference("delegation")));
	let graph = snapshot(&mut catalog, &config, false).await.unwrap();
	assert!(
		graph
			.definitions
			.iter()
			.any(|r| r.identity == reference("delegate"))
	);
	assert!(
		graph
			.definitions
			.iter()
			.any(|r| r.identity == reference("delegated-model"))
	);
	// Only the delegated agent uses its model; the root uses the tool, the
	// delegated agent (ADR 0095).
	assert_eq!(
		graph.delegated_users().unwrap(),
		BTreeMap::from([(
			reference("delegated-model"),
			BTreeSet::from([reference("delegate")])
		)])
	);
	let mut incomplete = graph.clone();
	incomplete
		.definitions
		.retain(|r| r.identity != reference("delegated-model"));
	assert!(incomplete.validate().is_err());
	catalog
		.entries
		.get_mut(&reference("delegated-model"))
		.unwrap()
		.kind = "skill".into();
	assert!(snapshot(&mut catalog, &config, false).await.is_err());
}

#[tokio::test]
async fn context_recovery_uses_the_agents_pinned_model() {
	let mut catalog = Catalog::new();
	let config = agent_config();
	let graph = snapshot(&mut catalog, &config, false).await.unwrap();
	graph.validate().unwrap();
	assert!(
		graph
			.definitions
			.iter()
			.any(|item| item.identity.id == config.model.as_ref().unwrap().id
				&& item.definition.kind == "model")
	);
	assert!(
		!graph
			.definitions
			.iter()
			.any(|item| item.identity.id == "summarizer")
	);
}

#[tokio::test]
async fn root_installation_and_unselected_recursive_bundle_members_are_checked() {
	let mut catalog = Catalog::new();
	let config = agent_config();
	let mut root = agent_entry(&config);
	root.installation = Some(aidash_domain::registry::Projection {
		contract: 1,
		tenant: "tenant".into(),
		installation: "root".into(),
		revision: 1,
	});
	catalog.reject_installations = true;
	assert!(matches!(
		resolve(&mut catalog, &providers(), reference("agent"), &root, false).await,
		Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))
	));
	catalog.reject_installations = false;
	let first = catalog.bundle("cycle-first", vec![reference("cycle-second")]);
	catalog.bundle("cycle-second", vec![first.clone()]);
	let safe = catalog.core("outbound_get");
	let bundle = catalog.bundle("selected", vec![safe.clone(), first]);
	let mut config = agent_config();
	config.bindings.push(Binding {
		kind: BindingKind::Bundle,
		target: bundle,
		alias: None,
		narrow: Default::default(),
		members: vec![safe.id],
		exposure: None,
	});
	assert!(snapshot(&mut catalog, &config, false).await.is_err());
}

#[tokio::test]
async fn native_context_is_explicit_and_skill_sources_cannot_omit_support() {
	let mut catalog = Catalog::new();
	catalog.insert(entry(
		"memory",
		"memory",
		json!({"schema_version":1,"source":{"adapter":"conversation_memory"}}),
	));
	let mut config = agent_config();
	let initial = snapshot(&mut catalog, &config, false).await.unwrap();
	assert!(
		initial
			.bindings
			.iter()
			.any(|b| b.identity.id == aidash_domain::registry::bindings::memory_defaults::MEMORY_ID)
	);
	assert!(
		initial
			.bindings
			.iter()
			.all(|b| b.identity != reference("memory"))
	);
	let automatic = aidash_domain::registry::AgentConfig::automatic_context(&initial).unwrap();
	assert_eq!(
		automatic.memory.as_ref().unwrap().id,
		aidash_domain::registry::bindings::memory_defaults::MEMORY_ID
	);
	assert!(!automatic.semantic_memory && !automatic.conversation_memory);
	config.bindings.push(Binding {
		kind: BindingKind::Memory,
		target: reference("memory"),
		alias: None,
		narrow: Default::default(),
		members: vec![],
		exposure: None,
	});
	assert!(
		snapshot(&mut catalog, &config, false)
			.await
			.unwrap_err()
			.to_string()
			.contains("built in")
	);
	config.bindings.clear();
	catalog.insert(entry(
		"skills-root",
		"source",
		json!({"schema_version":1,"source":{"adapter":"skill_roots","roots":[".agents/skills"]}}),
	));
	config.bindings.push(Binding {
		kind: BindingKind::Source,
		target: reference("skills-root"),
		alias: None,
		narrow: Default::default(),
		members: vec![],
		exposure: None,
	});
	for remote in [false, true] {
		let sources = snapshot(&mut catalog, &config, remote).await.unwrap();
		assert_eq!(
			sources.operation(SKILL_ASSET_READ).unwrap().origin,
			BindingOrigin::SkillSupport,
		);
	}
	config.remove_default.push(SKILL_ASSET_READ.into());
	for remote in [false, true] {
		assert!(snapshot(&mut catalog, &config, remote).await.is_err());
	}
}

#[rstest::rstest]
#[tokio::test]
async fn deferred_skill_sources_require_exposure_support_with_canonical_aliases(
	#[values(false, true)] remote: bool,
) {
	let mut catalog = Catalog::new();
	catalog.insert(entry(
		"skills-root",
		"source",
		json!({"schema_version":1,"source":{"adapter":"skill_roots","roots":[".agents/skills"]}}),
	));
	let mut config = agent_config();
	config.exposure = Some(aidash_domain::exposure::ExposurePin::Active(
		aidash_domain::exposure::ExposurePolicy::Deferred,
	));
	config.bindings.push(Binding {
		kind: BindingKind::Source,
		target: reference("skills-root"),
		alias: None,
		narrow: Default::default(),
		members: vec![],
		exposure: None,
	});
	let sources = snapshot(&mut catalog, &config, remote).await.unwrap();
	sources.validate().unwrap();
	let origin = |operation: &str| {
		sources
			.bindings
			.iter()
			.find(|b| b.identity == QualifiedRef::builtin(NODE, operation))
			.map(|b| (b.origin, b.alias.clone()))
	};
	for operation in EXPOSURE_TOOLS {
		assert_eq!(
			origin(operation),
			Some((BindingOrigin::Required, Some(operation.to_string())))
		);
	}
	assert_eq!(
		origin(SKILL_ASSET_READ),
		Some((BindingOrigin::SkillSupport, Some(SKILL_ASSET_READ.into())))
	);
	for operation in SKILL_TOOLS {
		assert_eq!(origin(operation), None);
	}
	let mut renamed = config.clone();
	renamed.bindings.push(Binding {
		kind: BindingKind::Tool,
		target: QualifiedRef::builtin(NODE, SKILL_ASSET_READ),
		alias: Some("read_asset".into()),
		narrow: Default::default(),
		members: vec![],
		exposure: None,
	});
	assert!(snapshot(&mut catalog, &renamed, remote).await.is_err());
	config.remove_default.push(SKILL_ASSET_READ.into());
	assert!(snapshot(&mut catalog, &config, remote).await.is_err());
}

#[rstest::rstest]
#[case::roots("skill_roots")]
#[case::attachments("skill_attachments")]
#[tokio::test]
async fn skill_sources_require_canonical_support_aliases_at_admission_and_recovery(
	#[case] adapter: &str,
	#[values("skill_asset_read")] operation: &str,
	#[values("admission", "recovery")] boundary: &str,
) {
	let mut catalog = Catalog::new();
	let source = if adapter == "skill_roots" {
		json!({"adapter":adapter,"roots":[".agents/skills"]})
	} else {
		let mut skill: aidash_domain::capabilities::SkillAttachment = serde_json::from_value(
			json!({"skill_id":uuid::Uuid::new_v4(),"origin":"fixture","digest":"","instructions":"---\nname: test\ndescription: Fixture\n---\nRead this.","files":[]}),
		)
		.unwrap();
		skill.digest = aidash_domain::capabilities::skills::content_digest(&skill);
		json!({"adapter":adapter,"attachments":[skill]})
	};
	catalog.insert(entry(
		"skills-source",
		"source",
		json!({"schema_version":1,"source":source}),
	));
	let mut config = agent_config();
	config.bindings.push(Binding {
		kind: BindingKind::Source,
		target: reference("skills-source"),
		alias: None,
		narrow: Default::default(),
		members: vec![],
		exposure: None,
	});
	let mut support = Binding::tool(QualifiedRef::builtin(NODE, operation));
	support.alias = Some(operation.into());
	config.bindings.push(support);
	let mut saved = snapshot(&mut catalog, &config, false).await.unwrap();
	saved.validate().unwrap();

	config.bindings.last_mut().unwrap().alias = Some("renamed_skill_support".into());
	let result = if boundary == "admission" {
		snapshot(&mut catalog, &config, false)
			.await
			.map(|_| ())
			.map_err(|error| error.to_string())
	} else {
		// A restored closure must reject the same alias even when its Agent
		// normalization and all definition digests are internally consistent.
		let root = saved
			.definitions
			.iter_mut()
			.find(|definition| definition.identity == saved.agent)
			.unwrap();
		root.definition.config = serde_json::to_value(&config).unwrap();
		root.definition.normalize_agent(NODE).unwrap();
		root.digest = aidash_domain::registry::rules::digest(
			&serde_json::to_value(&root.definition).unwrap(),
		);
		saved
			.bindings
			.iter_mut()
			.find(|binding| binding.identity == QualifiedRef::builtin(NODE, operation))
			.unwrap()
			.alias = Some("renamed_skill_support".into());
		saved.validate().map_err(|error| error.to_string())
	};
	let error = result.expect_err("renamed Skill support must be rejected");
	assert!(error.contains("canonical"), "{boundary}: {error}");
}

#[tokio::test]
async fn full_host_bundles_share_explicit_and_generated_poll_cancel_members() {
	let mut catalog = Catalog::new();
	let operations = [
		"shell",
		"shell_poll",
		"shell_cancel",
		"code_interpreter",
		"python_poll",
		"python_cancel",
	];
	let members = operations
		.into_iter()
		.map(|operation| catalog.core(operation))
		.collect();
	let bundle = catalog.bundle("host", members);
	let mut config = agent_config();
	config.bindings.push(Binding {
		kind: BindingKind::Bundle,
		target: bundle,
		alias: None,
		narrow: Default::default(),
		members: vec![],
		exposure: None,
	});
	let saved = snapshot(&mut catalog, &config, false).await.unwrap();
	for operation in operations {
		let bindings = saved
			.bindings
			.iter()
			.filter(|binding| binding.identity == QualifiedRef::builtin(NODE, operation))
			.collect::<Vec<_>>();
		assert_eq!(bindings.len(), 1);
		assert_eq!(bindings[0].origin, BindingOrigin::Explicit);
	}
}

#[tokio::test]
async fn explicit_member_exposure_overrides_an_eager_bundle_member() {
	// Arrange: an eager bundle plus an explicit deferred Binding of one member.
	let mut catalog = Catalog::new();
	let patch = catalog.core("apply_patch");
	let share = catalog.core("file_share");
	let bundle = catalog.bundle("editing", vec![patch.clone(), share.clone()]);
	let mut config = agent_config();
	config.exposure = Some(aidash_domain::exposure::ExposurePin::Active(
		aidash_domain::exposure::ExposurePolicy::Deferred,
	));
	config.bindings.push(Binding {
		kind: BindingKind::Bundle,
		target: bundle,
		alias: None,
		narrow: Default::default(),
		members: vec![],
		exposure: Some(aidash_domain::exposure::BindingExposure::Eager),
	});
	let mut member = Binding::tool(patch.clone());
	member.exposure = Some(aidash_domain::exposure::BindingExposure::Deferred);
	config.bindings.push(member);
	// Act
	let saved = snapshot(&mut catalog, &config, false).await.unwrap();
	// Assert: one Binding per member, and recovery rebuilds the same closure.
	saved.validate().unwrap();
	for target in [&patch, &share] {
		let count = saved
			.bindings
			.iter()
			.filter(|binding| &binding.identity == target)
			.count();
		assert_eq!(count, 1, "{target:?}");
	}
	let specs = saved
		.bindings
		.iter()
		.filter(|binding| binding.definition.kind == "tool")
		.filter_map(|binding| binding.alias.clone())
		.map(|alias| {
			let spec = ToolSpec {
				name: alias.clone(),
				description: "Fixture".into(),
				parameters: json!({"type":"object"}),
			};
			(alias, spec)
		})
		.collect();
	let capabilities = aidash_domain::exposure::catalog(&saved, &specs, &[], None).unwrap();
	let exposure = |alias: &str| {
		capabilities
			.iter()
			.find(|capability| capability.alias == alias)
			.map(|capability| (capability.eager, capability.bundle.clone()))
	};
	assert_eq!(
		exposure("apply_patch"),
		Some((false, Some("editing".into())))
	);
	assert_eq!(exposure("file_share"), Some((true, Some("editing".into()))));
}
use aidash_domain::{Run, RunControl, context::Context, provider::ToolSpec};
use std::sync::{
	Arc,
	atomic::{AtomicBool, AtomicUsize, Ordering},
};
struct Live {
	disable_lookup: AtomicBool,
	available: AtomicBool,
	authorized: AtomicBool,
	invocations: Arc<AtomicUsize>,
	/// The Bindings of each step it was asked about, by ID.
	steps: std::sync::Mutex<Vec<BTreeMap<String, BindingDemand>>>,
	/// How often it was asked about one invocation.
	checks: AtomicUsize,
}
impl Live {
	fn new() -> Self {
		Self {
			disable_lookup: AtomicBool::new(false),
			available: AtomicBool::new(true),
			authorized: AtomicBool::new(true),
			invocations: Arc::new(AtomicUsize::new(0)),
			steps: Default::default(),
			checks: AtomicUsize::new(0),
		}
	}
	fn authorize(&self, binding: &ResolvedBinding) -> Result<()> {
		if self.disable_lookup.load(Ordering::SeqCst)
			&& aidash_domain::tool::preinstalled::disabled(
				&binding.identity.id,
				&["aidash.memory_lookup".into()],
			) {
			return Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied));
		}
		if self.authorized.load(Ordering::SeqCst) {
			Ok(())
		} else {
			Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))
		}
	}
}
impl ProviderCatalog for Live {
	fn contract(
		&self,
		descriptor: &ToolDescriptor,
		identity: &QualifiedRef,
	) -> Result<ToolContract> {
		Ok(descriptor.declared_contract(identity.clone())?)
	}
	fn implementation(&self, _: &ToolDescriptor) -> Result<String> {
		if self.available.load(Ordering::SeqCst) {
			Ok("implementation".into())
		} else {
			Err(Error::Invalid("PROVIDER_UNAVAILABLE".into()))
		}
	}
}
#[async_trait]
impl ProviderSet for Live {
	async fn bind(&self, _: &Run, binding: &ResolvedBinding) -> Result<Arc<dyn ExecutionTool>> {
		Ok(Arc::new(Echo {
			contract: recheck_provider(self, binding)?,
			invocations: self.invocations.clone(),
		}))
	}
}
#[async_trait]
impl BindingAuthority for Live {
	async fn check(
		&self,
		_outside: &mut crate::OutsideTx,
		_: &Run,
		binding: &ResolvedBinding,
	) -> Result<()> {
		self.checks.fetch_add(1, Ordering::SeqCst);
		self.authorize(binding)
	}
	async fn available<'a>(
		&self,
		_outside: &mut crate::OutsideTx,
		_: &Run,
		bindings: Vec<(&'a ResolvedBinding, BindingDemand)>,
	) -> Result<Vec<&'a ResolvedBinding>> {
		self.steps.lock().unwrap().push(
			bindings
				.iter()
				.map(|(binding, demand)| (binding.identity.id.clone(), *demand))
				.collect(),
		);
		let mut available = vec![];
		for (binding, demand) in bindings {
			match self.authorize(binding) {
				Err(Error::ForbiddenBecause(_)) if demand == BindingDemand::Optional => {}
				authorized => {
					authorized?;
					available.push(binding);
				}
			}
		}
		Ok(available)
	}
}
struct Echo {
	contract: ToolContract,
	invocations: Arc<AtomicUsize>,
}
#[async_trait]
impl ExecutionTool for Echo {
	fn agent_result(
		&self,
		receipt: Value,
		_replay_safe: bool,
	) -> aidash_domain::agent_result::AgentResult {
		aidash_domain::agent_result::AgentResult::Done { data: receipt }
	}
	fn specification(&self) -> ToolSpec {
		ToolSpec {
			name: "unstable-provider-name".into(),
			description: "Changed provider description".into(),
			parameters: json!({"type":"string"}),
		}
	}
	fn contract(&self) -> ToolContract {
		self.contract.clone()
	}
	fn replay_safe(&self) -> bool {
		self.contract.replay_safe()
	}
	async fn invoke(
		&self,
		_outside: &mut crate::OutsideTx,
		_: &Run,
		input: Value,
		_: &str,
	) -> Result<Value> {
		self.invocations.fetch_add(1, Ordering::SeqCst);
		Ok(input)
	}
}
async fn admitted_run() -> Run {
	let mut config = agent_config();
	let mut read = Binding::tool(QualifiedRef::builtin(NODE, "workspace_read"));
	read.narrow.limits.insert("max_chars".into(), 128);
	config.bindings.push(read);
	bound_run(&config).await
}
async fn bound_run(config: &AgentBindings) -> Run {
	let saved = snapshot(&mut Catalog::new(), config, false).await.unwrap();
	let mut run = Run {
		node: "brave-otter-k3m9q2xa".parse().unwrap(),
		id: uuid::Uuid::new_v4(),
		task_id: uuid::Uuid::new_v4(),
		thread_id: uuid::Uuid::new_v4(),
		home_node: format!("{NODE}/brave-otter-k3m9q2xa"),
		agent_id: "agent".into(),
		agent_version: "1.0.0".into(),
		state_version: Default::default(),
		state: Default::default(),
		recovery: Default::default(),
		control: RunControl::Active,
		context: Context::default(),
		step: 0,
		revision: 0,
		observed_input_seq: 0,
		ledger_worker_ready: false,
		control_revision: 0,
		control_source: Default::default(),
		causes: Default::default(),
		lease_owner: None,
		updated_at: chrono::Utc::now(),
	};
	run.bind(saved).unwrap();
	run
}
/// The tool definitions a model request carries, in the order they are sent.
async fn sent_tool_definitions(bindings: [&str; 3]) -> String {
	let mut config = agent_config();
	config.bindings.extend(
		bindings
			.into_iter()
			.map(|name| Binding::tool(QualifiedRef::builtin(NODE, name))),
	);
	let run = bound_run(&config).await;
	let live = Arc::new(Live::new());
	let resolver = execution::PinnedResolver {
		providers: live.clone(),
		authority: live,
		sessions: None,
	};
	let tools = resolve_tools(&resolver, &run).await.unwrap();
	let specifications = tools
		.values()
		.map(|tool| tool.specification())
		.collect::<Vec<_>>();
	serde_json::to_string(&specifications).unwrap()
}
/// Tool definitions precede every cache breakpoint, so their bytes must not
/// depend on the order an Agent declares its Bindings (ADR 0019).
#[tokio::test]
async fn tool_definitions_are_byte_identical_for_any_binding_order() {
	let declared = sent_tool_definitions(["workspace_read", "file_read", "deliverable_note"]).await;
	let reversed = sent_tool_definitions(["deliverable_note", "file_read", "workspace_read"]).await;
	assert_eq!(declared, reversed);
}

async fn admit_tool(tool: &dyn ExecutionTool, run: &Run, input: Value) -> Result<Value> {
	crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| tool.admit(outside, run, input).await,
	))
	.await
}

async fn dispatch_tool(
	tool: &dyn ExecutionTool,
	run: &Run,
	admitted: Value,
	key: &str,
) -> Result<Value> {
	crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| tool.dispatch(outside, run, admitted, key).await,
	))
	.await
}

async fn invoke_tool(
	tool: &dyn ExecutionTool,
	run: &Run,
	input: Value,
	key: &str,
) -> Result<Value> {
	crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| tool.invoke(outside, run, input, key).await,
	))
	.await
}

#[rstest::rstest]
#[case::read_before_attachments(
	"workspace_read", "1.0.0",
	json!({"kind":"attachment","id":"attachment-id","representation":"model_input"}),
	Some("/kind")
)]
#[case::read_with_attachments(
	"workspace_read", "1.0.1",
	json!({"kind":"attachment","id":"attachment-id","representation":"model_input"}),
	None
)]
#[case::message_before_attachments(
	"workspace_message", "1.0.0",
	json!({"content":"See the image","files":["image.png"],"image_descriptions":{"image.png":"A mountain"}}),
	Some("files")
)]
#[tokio::test]
async fn pinned_workspace_tool_validates_its_declared_arguments(
	#[case] operation: &str,
	#[case] version: &str,
	#[case] input: Value,
	#[case] rejected: Option<&str>,
) {
	let seed = crate::test_support::migrated_develop_seed();
	let identity = QualifiedRef {
		version: version.into(),
		..QualifiedRef::builtin(NODE, operation)
	};
	let mut declaration = seed
		.into_iter()
		.find(|entry| entry.id == identity.id && entry.version == identity.version)
		.unwrap();
	declaration.config["registry_deployment"] = json!(NODE);
	let mut catalog = Catalog::new();
	catalog.insert(declaration);
	let mut config = agent_config();
	config.bindings.push(Binding::tool(identity));
	let run = snapshot_run(snapshot(&mut catalog, &config, false).await.unwrap());
	let live = Arc::new(Live::new());
	let resolver = execution::PinnedResolver {
		providers: live.clone(),
		authority: live.clone(),
		sessions: None,
	};
	let tools = resolve_tools(&resolver, &run).await.unwrap();
	let implementations = crate::tools::builtins();
	crate::tools::validate_arguments(&implementations[operation].schema, &input).unwrap();

	let result = invoke_tool(tools[operation].as_ref(), &run, input.clone(), "call").await;

	if let Some(argument) = rejected {
		let Err(Error::Invalid(message)) = result else {
			panic!("expected a schema error for {operation} {version}, got {result:?}");
		};
		assert!(
			message.contains(&format!("aidash.{operation}@{version}")),
			"{message}"
		);
		assert!(message.contains(argument), "{message}");
		assert_eq!(live.invocations.load(Ordering::SeqCst), 0);
	} else {
		assert_eq!(result.unwrap(), input);
		assert_eq!(live.invocations.load(Ordering::SeqCst), 1);
	}
}

#[tokio::test]
async fn saved_dispatch_enforces_narrowing_and_rechecks_revocation_and_provider_loss_before_effects()
 {
	let run = admitted_run().await;
	let live = Arc::new(Live::new());
	let resolver = execution::PinnedResolver {
		providers: live.clone(),
		authority: live.clone(),
		sessions: None,
	};
	let tools = resolve_tools(&resolver, &run).await.unwrap();
	let read = &tools["workspace_read"];
	assert_eq!(read.specification().name, "workspace_read");
	assert_eq!(read.specification().parameters, json!({"type":"object"}));
	let input = json!({"kind":"task","id":run.task_id});
	let output = invoke_tool(read.as_ref(), &run, input.clone(), "one")
		.await
		.unwrap();
	assert_eq!(output["max_chars"], 128);
	assert!(
		invoke_tool(read.as_ref(), &run, json!({"max_chars":129}), "two")
			.await
			.is_err()
	);
	live.authorized.store(false, Ordering::SeqCst);
	assert!(
		invoke_tool(read.as_ref(), &run, input.clone(), "three")
			.await
			.is_err()
	);
	live.authorized.store(true, Ordering::SeqCst);
	live.available.store(false, Ordering::SeqCst);
	assert!(
		invoke_tool(read.as_ref(), &run, input.clone(), "four")
			.await
			.is_err()
	);
	live.available.store(true, Ordering::SeqCst);
	let mut other = run.clone();
	other.id = uuid::Uuid::new_v4();
	assert!(
		invoke_tool(read.as_ref(), &other, input, "five")
			.await
			.is_err()
	);
	assert_eq!(live.invocations.load(Ordering::SeqCst), 1);
}
#[tokio::test]
async fn activation_cannot_add_or_replace_a_binding_graph_after_execution_starts() {
	let mut run = admitted_run().await;
	let saved = (**run.context.binding_snapshot.as_ref().unwrap()).clone();
	run.bind(saved.clone()).unwrap();
	let mut changed = saved.clone();
	changed.bindings[0].provider_implementation = Some("replacement".into());
	assert!(run.bind(changed).is_err());
	run.context.binding_snapshot = None;
	run.step = 1;
	assert!(run.bind(saved).is_err());
	let resolver = execution::PinnedResolver {
		providers: Arc::new(Live::new()),
		authority: Arc::new(Live::new()),
		sessions: None,
	};
	assert!(resolve_tools(&resolver, &run).await.is_err());
}

#[tokio::test]
async fn another_nodes_valid_snapshot_cannot_be_admitted_or_dispatch_for_the_same_agent() {
	let foreign = "aidash://node-b";
	let mut catalog = Catalog::new();
	catalog.entries = catalog
		.entries
		.into_iter()
		.map(|(mut identity, mut entry)| {
			identity.registry_deployment = foreign.into();
			if entry.kind == "tool" {
				let descriptor: ToolDescriptor = serde_json::from_value(entry.config).unwrap();
				entry.config =
					serde_json::to_value(core_descriptor(foreign, &descriptor.operation).unwrap())
						.unwrap();
			}
			(identity, entry)
		})
		.collect();
	let config = agent_config();
	let saved = resolve(
		&mut catalog,
		&providers(),
		QualifiedRef {
			registry_deployment: foreign.into(),
			..reference("agent")
		},
		&agent_entry(&config),
		false,
	)
	.await
	.unwrap();
	saved.validate().unwrap();
	let mut run = admitted_run().await;
	run.context.binding_snapshot = None;
	assert!(matches!(
		run.bind(saved.clone()),
		Err(aidash_domain::Error::Invalid(_))
	));
	assert!(run.context.binding_snapshot.is_none());

	// Persisted or adapter-supplied context must pass the same qualified identity check.
	run.context.binding_snapshot = Some(Box::new(saved));
	let live = Arc::new(Live::new());
	let resolver = execution::PinnedResolver {
		providers: live.clone(),
		authority: live.clone(),
		sessions: None,
	};
	assert!(matches!(
		resolve_tools(&resolver, &run).await,
		Err(Error::Conflict(_))
	));
	assert_eq!(live.invocations.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn recovered_snapshots_must_match_the_agent_binding_closure_before_run_admission() {
	let mut catalog = Catalog::new();
	let mut config = agent_config();
	config.remove_default.push("memory_amend".into());
	let mut get = Binding::tool(catalog.core("outbound_get"));
	get.alias = Some("lookup".into());
	get.narrow.allowed_hosts = Some(BTreeSet::from(["example.com".into()]));
	config.bindings.push(get);
	for (id, kind, source) in [
		("skill", BindingKind::Skill, json!({"instructions":"Work"})),
		(
			"skills-root",
			BindingKind::Source,
			json!({"schema_version":1,"source":{"adapter":"skill_roots","roots":[".agents/skills"]}}),
		),
	] {
		catalog.insert(entry(
			id,
			if kind == BindingKind::Skill {
				"skill"
			} else {
				"source"
			},
			source,
		));
		config.bindings.push(Binding {
			kind,
			target: reference(id),
			alias: None,
			narrow: Default::default(),
			members: vec![],
			exposure: None,
		});
	}
	let code = catalog.core("code_interpreter");
	let shell = catalog.core("shell");
	catalog.core("shell_poll");
	catalog.core("shell_cancel");
	catalog.core("python_poll");
	catalog.core("python_cancel");
	let bundle = catalog.bundle("host", vec![code.clone(), shell.clone()]);
	config.bindings.push(Binding {
		kind: BindingKind::Bundle,
		target: bundle,
		alias: None,
		narrow: Default::default(),
		members: vec![code.id.clone()],
		exposure: None,
	});
	let saved = snapshot(&mut catalog, &config, false).await.unwrap();
	let recovered: BindingSnapshot =
		serde_json::from_value(serde_json::to_value(&saved).unwrap()).unwrap();
	recovered.validate().unwrap();

	let mut altered = vec![];
	for id in [
		"aidash.outbound_get",
		"skill",
		"skills-root",
		"aidash.code_interpreter",
		"aidash.python_poll",
		"aidash.file_read",
	] {
		let mut missing = recovered.clone();
		missing.bindings.retain(|binding| binding.identity.id != id);
		altered.push(missing);
	}
	for field in ["alias", "origin", "narrow"] {
		let mut changed = recovered.clone();
		let get = changed
			.bindings
			.iter_mut()
			.find(|binding| binding.identity.id == "aidash.outbound_get")
			.unwrap();
		match field {
			"alias" => get.alias = Some("different".into()),
			"origin" => get.origin = BindingOrigin::Default,
			_ => get.narrow = Default::default(),
		}
		altered.push(changed);
	}
	let mut duplicate = recovered.clone();
	duplicate.bindings.push(duplicate.bindings[0].clone());
	altered.push(duplicate);
	let mut expanded_config = config.clone();
	expanded_config.bindings.last_mut().unwrap().members.clear();
	expanded_config
		.bindings
		.push(Binding::tool(catalog.core("apply_patch")));
	let expanded = snapshot(&mut catalog, &expanded_config, false)
		.await
		.unwrap();
	for identity in [shell, QualifiedRef::builtin(NODE, "apply_patch")] {
		let mut added = recovered.clone();
		added.bindings.push(
			expanded
				.bindings
				.iter()
				.find(|b| b.identity == identity)
				.unwrap()
				.clone(),
		);
		if !added.definitions.iter().any(|d| d.identity == identity) {
			added.definitions.push(
				expanded
					.definitions
					.iter()
					.find(|d| d.identity == identity)
					.unwrap()
					.clone(),
			);
		}
		altered.push(added);
	}
	let mut run = admitted_run().await;
	run.context.binding_snapshot = None;
	for changed in altered {
		assert!(changed.validate().is_err());
		assert!(run.bind(changed).is_err());
		assert!(run.context.binding_snapshot.is_none());
	}
	run.bind(recovered).unwrap();
}

#[tokio::test]
async fn bundle_selection_rejects_same_id_on_different_nodes_or_versions() {
	for (node, version) in [(NODE, "2.0.0"), ("aidash://node-b", "1.0.0")] {
		let mut catalog = Catalog::new();
		let member = catalog.core("outbound_get");
		let mut other = member.clone();
		other.registry_deployment = node.into();
		other.version = version.into();
		let bundle = catalog.bundle("ambiguous", vec![member.clone(), other]);
		let mut config = agent_config();
		config.bindings.push(Binding {
			kind: BindingKind::Bundle,
			target: bundle,
			alias: None,
			narrow: Default::default(),
			members: vec![member.id],
			exposure: None,
		});
		assert!(snapshot(&mut catalog, &config, false).await.is_err());
	}
}

#[tokio::test]
async fn remote_registry_skill_asset_reader_does_not_require_a_native_working_area() {
	let mut catalog = Catalog::new();
	let mut config = agent_config();
	catalog.insert(entry(
		"thread-retrieval",
		"source",
		json!({"schema_version":1,"source":{"adapter":"workspace_retrieval"}}),
	));
	config.bindings.push(Binding {
		kind: BindingKind::Source,
		target: reference("thread-retrieval"),
		alias: None,
		narrow: Default::default(),
		members: vec![],
		exposure: None,
	});
	let admitted = snapshot(&mut catalog, &config, true).await.unwrap();
	assert!(admitted.operation("skill_asset_read").is_ok());
	let settings = aidash_domain::registry::AgentConfig::from_snapshot(&admitted).unwrap();
	assert!(settings.thread_context);
	// File tools are candidates for a remote Run now; the receiver gives it a
	// Working Area of its own (ADR 0139), so they need area authority there.
	assert!(settings.needs_context_authority());
	assert!(settings.core_capabilities.files);
	assert!(!settings.core_capabilities.skills);
}

/// An Agent cannot bind an Agent on another Node (#373): the resolver asks the
/// catalog for it like any other definition, and a snapshot that still pins one
/// is refused.
#[tokio::test]
async fn an_agent_transport_to_another_node_is_resolved_like_any_other_reference() {
	let node = "aidash://node-b";
	let child = QualifiedRef {
		registry_deployment: node.into(),
		..reference("child")
	};
	let mut catalog = Catalog::new();
	let descriptor = ToolDescriptor {
		registry_deployment: NODE.into(),
		provider: "integration.agent@1".into(),
		operation: "invoke".into(),
		default_alias: "remote_child".into(),
		tier: ToolTier::Integration,
		narrow: Default::default(),
		lifecycle: None,
		transport: Some(aidash_domain::tool::ToolConfig::Agent {
			node_id: child.registry_deployment.clone(),
			agent: child.local(),
		}),
	};
	catalog.insert(entry(
		"foreign-transport",
		"tool",
		serde_json::to_value(descriptor).unwrap(),
	));
	let mut config = agent_config();
	config
		.bindings
		.push(Binding::tool(reference("foreign-transport")));
	assert!(matches!(
		snapshot(&mut catalog, &config, false).await,
		Err(Error::NotFound(id)) if id == "child"
	));

	// Even a catalog that hands out the other Node's whole closure cannot get
	// it pinned.
	let peer = Catalog::new();
	for (mut identity, mut entry) in peer.entries {
		identity.registry_deployment = node.into();
		if entry.kind == "tool" {
			let descriptor: ToolDescriptor = serde_json::from_value(entry.config).unwrap();
			entry.config =
				serde_json::to_value(core_descriptor(node, &descriptor.operation).unwrap())
					.unwrap();
		}
		catalog.entries.insert(identity, entry);
	}
	let mut remote = agent_entry(&agent_config());
	remote.id = child.id.clone();
	catalog.entries.insert(child.clone(), remote);
	let result = snapshot(&mut catalog, &config, false).await;
	assert!(
		matches!(&result, Err(Error::Domain(aidash_domain::Error::Invalid(message))) if message == "snapshot binds an Agent on another Node"),
		"{result:?}"
	);
}

#[tokio::test]
async fn standalone_host_operations_derive_only_their_resource_authority() {
	let mut catalog = Catalog::new();
	let mut config = agent_config();
	config.remove_default.push("task_delegate".into());
	config
		.bindings
		.push(Binding::tool(catalog.core("outbound_get")));
	config
		.bindings
		.push(Binding::tool(catalog.core("task_assign")));
	let admitted = snapshot(&mut catalog, &config, false).await.unwrap();
	let settings = aidash_domain::registry::AgentConfig::from_snapshot(&admitted).unwrap();
	assert!(aidash_domain::tool::CorePermission::Outbound.permitted(&settings.core_capabilities));
	assert!(aidash_domain::tool::AgentFlag::Delegation.permitted(&settings));
	assert!(!settings.core_capabilities.shell);
	assert!(!settings.core_capabilities.python);
	assert!(admitted.operation("shell").is_err());
	assert!(admitted.operation("task_delegate").is_err());
}

#[tokio::test]
async fn aggregate_reference_mounts_require_files_and_unique_identities() {
	let mut catalog = Catalog::new();
	let mut config = agent_config();
	let reference_id = uuid::Uuid::new_v4();
	for name in ["first", "second"] {
		catalog.insert(entry(name, "source", json!({"schema_version":1,"source":{"adapter":"reference_attachments","references":[{"reference_id":reference_id,"digest":"a".repeat(64),"path":"shared.md"}]}})));
		config.bindings.push(Binding {
			kind: BindingKind::Source,
			target: reference(name),
			alias: None,
			narrow: Default::default(),
			members: vec![],
			exposure: None,
		});
	}
	assert!(snapshot(&mut catalog, &config, false).await.is_err());
	config.bindings.pop();
	assert!(snapshot(&mut catalog, &config, false).await.is_ok());
	config
		.remove_default
		.extend(["file_search".into(), "file_read".into()]);
	assert!(snapshot(&mut catalog, &config, false).await.is_err());
	config.bindings.clear();
	assert!(snapshot(&mut catalog, &config, false).await.is_ok());
}

#[test]
fn builtin_memory_respects_removed_read_operations() {
	let mut root = crate::test_support::agent("memory-read-disabled");
	root.config["remove_default"] = json!(["memory_list", "memory_grep", "memory_read"]);
	let admitted = crate::test_support::resolve(
		NODE,
		&root,
		true,
		crate::test_support::builtin_entries(NODE),
	);
	let settings = aidash_domain::registry::AgentConfig::from_snapshot(&admitted).unwrap();
	assert_eq!(
		settings.memory.as_ref().unwrap().id,
		aidash_domain::registry::bindings::memory_defaults::MEMORY_ID
	);
	assert!(!aidash_domain::tool::contract::AgentFlag::MemoryRead.permitted(&settings));
	assert!(admitted.operation("memory_list").is_err());
	assert!(admitted.operation("memory_grep").is_err());
	assert!(admitted.operation("memory_read").is_err());
}

#[tokio::test]
async fn custom_decider_bindings_are_refused_for_local_and_remote_agents() {
	let mut catalog = Catalog::new();
	let mut custom = crate::registry::system::approval_decider().unwrap();
	custom.id = "custom-decider".into();
	catalog.insert(custom);
	let mut config = agent_config();
	config.bindings.push(
		serde_json::from_value(json!({"kind":"decider","target":reference("custom-decider")}))
			.unwrap(),
	);
	for remote in [false, true] {
		let error = snapshot(&mut catalog, &config, remote).await.unwrap_err();
		assert!(error.to_string().contains("built in"), "{error}");
	}
}

#[test]
fn decider_bindings_reject_deletion_widening_and_tool_only_fields() {
	for narrow in [
		json!({"decision":{"threshold":"3fe3333333333333"}}),
		json!({"decision":{"preserve_recent":5}}),
		json!({"allowed_hosts":["example.test"]}),
		json!({"limits":{"max_calls":10}}),
	] {
		let binding: Binding = serde_json::from_value(
			json!({"kind":"decider","target":reference("decider"),"narrow":narrow}),
		)
		.unwrap();
		assert!(binding.validate().is_err());
	}
	let mut tool = Binding::tool(reference("tool"));
	tool.narrow.decision = Some(Default::default());
	assert!(tool.validate().is_err());
}

// Tool Batch concurrency is pinned with the Run: a Run admitted before its
// provider declared SharedRead keeps the operation Sequential, and Registry
// configuration may only lower the provider's declaration.
use aidash_domain::tool::{
	Concurrency,
	concurrency::{ConcurrentCall, OutputKind},
};

/// A provider bound like the Node's: its contract is the provider's current one.
struct CurrentProviders;
impl ProviderCatalog for CurrentProviders {
	fn decision_implementation(
		&self,
		config: &aidash_domain::decision::DeciderConfig,
	) -> Result<String> {
		providers().decision_implementation(config)
	}
	fn contract(
		&self,
		descriptor: &ToolDescriptor,
		identity: &QualifiedRef,
	) -> Result<ToolContract> {
		Ok(descriptor.declared_contract(identity.clone())?)
	}
	fn implementation(&self, _: &ToolDescriptor) -> Result<String> {
		Ok("implementation".into())
	}
}
#[async_trait]
impl ProviderSet for CurrentProviders {
	async fn bind(&self, _: &Run, binding: &ResolvedBinding) -> Result<Arc<dyn ExecutionTool>> {
		let descriptor: ToolDescriptor = serde_json::from_value(binding.definition.config.clone())?;
		Ok(Arc::new(SharedReader {
			operation: descriptor.operation.clone(),
			contract: self.contract(&descriptor, &binding.identity)?,
		}))
	}
}
#[async_trait]
impl BindingAuthority for CurrentProviders {
	async fn check(
		&self,
		_outside: &mut crate::OutsideTx,
		_: &Run,
		_: &ResolvedBinding,
	) -> Result<()> {
		Ok(())
	}
	async fn available<'a>(
		&self,
		_outside: &mut crate::OutsideTx,
		_: &Run,
		bindings: Vec<(&'a ResolvedBinding, BindingDemand)>,
	) -> Result<Vec<&'a ResolvedBinding>> {
		Ok(bindings.into_iter().map(|(binding, _)| binding).collect())
	}
}
/// Provider code that always derives a batchable call, so only the Binding decides.
struct SharedReader {
	operation: String,
	contract: ToolContract,
}
#[async_trait]
impl ExecutionTool for SharedReader {
	fn agent_result(
		&self,
		receipt: Value,
		_replay_safe: bool,
	) -> aidash_domain::agent_result::AgentResult {
		aidash_domain::agent_result::AgentResult::Done { data: receipt }
	}
	fn specification(&self) -> ToolSpec {
		ToolSpec {
			name: self.operation.clone(),
			description: String::new(),
			parameters: json!({"type":"object"}),
		}
	}
	fn contract(&self) -> ToolContract {
		self.contract.clone()
	}
	fn replay_safe(&self) -> bool {
		self.contract.replay_safe()
	}
	fn concurrent_call(&self, _: &Value) -> Option<ConcurrentCall> {
		Some(ConcurrentCall {
			claims: vec![],
			output_bytes: 0,
			output: OutputKind::Text,
		})
	}
	async fn invoke(
		&self,
		_outside: &mut crate::OutsideTx,
		_: &Run,
		input: Value,
		_: &str,
	) -> Result<Value> {
		Ok(input)
	}
}
fn snapshot_run(saved: BindingSnapshot) -> Run {
	let mut run = Run {
		node: "brave-otter-k3m9q2xa".parse().unwrap(),
		id: uuid::Uuid::new_v4(),
		task_id: uuid::Uuid::new_v4(),
		thread_id: uuid::Uuid::new_v4(),
		home_node: format!("{NODE}/brave-otter-k3m9q2xa"),
		agent_id: "agent".into(),
		agent_version: "1.0.0".into(),
		state_version: Default::default(),
		state: Default::default(),
		recovery: Default::default(),
		control: RunControl::Active,
		context: Context::default(),
		step: 0,
		revision: 0,
		observed_input_seq: 0,
		ledger_worker_ready: false,
		control_revision: 0,
		control_source: Default::default(),
		causes: Default::default(),
		lease_owner: None,
		updated_at: chrono::Utc::now(),
	};
	run.bind(saved).unwrap();
	run
}
fn file_read_binding(snapshot: &mut BindingSnapshot) -> &mut ResolvedBinding {
	snapshot
		.bindings
		.iter_mut()
		.find(|binding| binding.alias.as_deref() == Some("file_read"))
		.unwrap()
}
/// The digest a Run admitted before Concurrency existed pinned for `binding`.
fn sequential_digest(binding: &ResolvedBinding) -> String {
	let descriptor: ToolDescriptor =
		serde_json::from_value(binding.definition.config.clone()).unwrap();
	let mut contract = descriptor
		.declared_contract(binding.identity.clone())
		.unwrap();
	contract.behavior.concurrency = Concurrency::Sequential;
	assert!(
		serde_json::to_value(&contract).unwrap()["behavior"]
			.get("concurrency")
			.is_none(),
		"a Sequential contract must serialize exactly as before the field existed"
	);
	contract.digest().unwrap()
}
async fn file_read_tool(run: &Run) -> (ToolContract, Option<ConcurrentCall>) {
	let providers = Arc::new(CurrentProviders);
	let resolver = execution::PinnedResolver {
		providers: providers.clone(),
		authority: providers,
		sessions: None,
	};
	let tools = resolve_tools(&resolver, run).await.unwrap();
	let read = &tools["file_read"];
	let input = json!({"file_id":uuid::Uuid::new_v4()});
	invoke_tool(read.as_ref(), run, input.clone(), "pinned-read")
		.await
		.unwrap();
	(read.contract(), read.concurrent_call(&input))
}

#[rstest::rstest]
#[case::drive_reader(true)]
#[case::older_reader(false)]
#[tokio::test]
async fn pinned_drive_reader_distinguishes_read_and_search_scope(#[case] drive: bool) {
	let mut catalog = Catalog::new();
	let mut schema = json!({"type":"object","properties":{
		"scope":{"type":["string","null"]}, "path":{"type":["string","null"]}
	}});
	if drive {
		schema["properties"]["drive"] = json!({"type":["object","null"]});
	}
	for name in ["file_read", "file_search"] {
		catalog
			.entries
			.get_mut(&QualifiedRef::builtin(NODE, name))
			.unwrap()
			.schema = schema.clone();
	}
	let saved = snapshot(&mut catalog, &agent_config(), false)
		.await
		.unwrap();
	let run = snapshot_run(saved);
	let providers = Arc::new(CurrentProviders);
	let resolver = execution::PinnedResolver {
		providers: providers.clone(),
		authority: providers,
		sessions: None,
	};
	let tools = resolve_tools(&resolver, &run).await.unwrap();
	let read = tools["file_read"].specification();
	let search = tools["file_search"].specification();
	assert_eq!(read.description.contains("scope = null"), drive);
	assert!(!search.description.contains("scope = null"));
	assert_eq!(read.parameters["properties"], schema["properties"]);
	let mixed = json!({"drive":{"node":"books","path":"volume.pdf"},"scope":"drive"});
	assert_eq!(search.parameters, schema);
	if !drive {
		assert!(read.parameters.get("not").is_none());
	}
	if drive {
		let error = crate::tools::check_call_arguments("file_read", &read.parameters, &mixed)
			.expect_err("Drive and scope must be rejected before dispatch");
		assert!(matches!(error, Error::Invalid(message) if message.contains("leave scope")));
		let input = json!({"drive":{"node":"books","path":"volume.pdf"},"scope":null});
		crate::tools::check_call_arguments("file_read", &read.parameters, &input).unwrap();
		assert_eq!(
			invoke_tool(
				tools["file_read"].as_ref(),
				&run,
				input.clone(),
				"read-drive"
			)
			.await
			.unwrap(),
			input
		);
	}
}

#[tokio::test]
async fn current_file_read_pin_is_shared_read() {
	// Arrange: a Run admitted after file_read declared SharedRead.
	let saved = snapshot(&mut Catalog::new(), &agent_config(), false)
		.await
		.unwrap();
	let run = snapshot_run(saved);
	// Act
	let (contract, call) = file_read_tool(&run).await;
	// Assert
	assert_eq!(contract.behavior.concurrency, Concurrency::SharedRead);
	assert!(call.is_some());
}

#[tokio::test]
async fn run_pinned_before_shared_read_keeps_file_read_sequential() {
	// Arrange: the same snapshot, but file_read pinned under the digest a Run
	// admitted before the provider declared Concurrency safety would hold.
	let mut saved = snapshot(&mut Catalog::new(), &agent_config(), false)
		.await
		.unwrap();
	let binding = file_read_binding(&mut saved);
	let legacy = sequential_digest(binding);
	assert_ne!(binding.provider_contract_digest.as_deref(), Some(&*legacy));
	binding.provider_contract_digest = Some(legacy.clone());
	// Act: recovery validation, provider recheck and pinned dispatch.
	saved.validate().unwrap();
	let pinned = recheck_provider(&CurrentProviders, file_read_binding(&mut saved)).unwrap();
	let run = snapshot_run(saved);
	let (contract, call) = file_read_tool(&run).await;
	// Assert: the pin still resolves, but the operation never joins a batch.
	assert_eq!(pinned.behavior.concurrency, Concurrency::Sequential);
	assert_eq!(pinned.digest().unwrap(), legacy);
	assert_eq!(contract.behavior.concurrency, Concurrency::Sequential);
	assert!(call.is_none());
}

#[tokio::test]
async fn unknown_file_read_pin_is_rejected() {
	// Arrange: a digest matching neither the current nor the pre-Concurrency contract.
	let mut saved = snapshot(&mut Catalog::new(), &agent_config(), false)
		.await
		.unwrap();
	file_read_binding(&mut saved).provider_contract_digest = Some("0".repeat(64));
	// Act / Assert
	assert!(saved.validate().is_err());
	assert!(recheck_provider(&CurrentProviders, file_read_binding(&mut saved)).is_err());
}

#[rstest::rstest]
#[case::binding(false)]
#[case::descriptor(true)]
#[tokio::test]
async fn sequential_narrowing_lowers_shared_read(#[case] descriptor: bool) {
	// Arrange: lower file_read either on the Agent Binding or on its descriptor.
	let mut catalog = Catalog::new();
	let mut config = agent_config();
	let target = QualifiedRef::builtin(NODE, "file_read");
	if descriptor {
		catalog.entries.get_mut(&target).unwrap().config["narrow"]["concurrency"] =
			json!("sequential");
	} else {
		let mut read = Binding::tool(target);
		read.narrow = serde_json::from_value(json!({"concurrency":"sequential"})).unwrap();
		config.bindings.push(read);
	}
	let saved = snapshot(&mut catalog, &config, false).await.unwrap();
	let run = snapshot_run(saved);
	// Act
	let (contract, call) = file_read_tool(&run).await;
	// Assert
	assert_eq!(contract.behavior.concurrency, Concurrency::Sequential);
	assert!(call.is_none());
}

#[rstest::rstest]
#[case::binding(false)]
#[case::descriptor(true)]
#[tokio::test]
async fn shared_read_claim_above_a_sequential_provider_is_rejected(#[case] descriptor: bool) {
	// Arrange: thread_read's provider is Sequential.
	let mut catalog = Catalog::new();
	let mut config = agent_config();
	let target = QualifiedRef::builtin(NODE, "thread_read");
	if descriptor {
		let current = target.clone();
		catalog.entries.get_mut(&current).unwrap().config["narrow"]["concurrency"] =
			json!("shared_read");
	} else {
		let mut read = Binding::tool(target);
		read.narrow = serde_json::from_value(json!({"concurrency":"shared_read"})).unwrap();
		config.bindings.push(read);
	}
	// Act
	let resolved = snapshot(&mut catalog, &config, false).await;
	// Assert
	let error = resolved.expect_err("a claim above the provider must be rejected");
	assert!(
		error
			.to_string()
			.contains("claims more concurrency safety than its provider"),
		"{error}"
	);
}

#[rstest::rstest]
#[case::one_opted_in(&["degrade"], true)]
#[case::default_pause(&["pause"], false)]
#[case::one_source_without_opt_in(&["degrade", "pause"], false)]
#[case::no_thread_source(&[], false)]
#[tokio::test]
async fn the_thread_slot_degrades_only_when_every_source_feeding_it_opted_in(
	#[case] policies: &[&str],
	#[case] degrades: bool,
) {
	let mut catalog = Catalog::new();
	let mut config = agent_config();
	for (index, policy) in policies.iter().enumerate() {
		let id = format!("thread-{index}");
		catalog.insert(entry(
			&id,
			"source",
			json!({"schema_version":1,"source":{"adapter":"workspace_retrieval","on_unavailable":policy}}),
		));
		config.bindings.push(
			serde_json::from_value(json!({"kind":"source","target":reference(&id)})).unwrap(),
		);
	}
	let admitted = snapshot(&mut catalog, &config, false).await.unwrap();
	let settings = aidash_domain::registry::AgentConfig::from_snapshot(&admitted).unwrap();
	assert_eq!(settings.thread_context, !policies.is_empty());
	assert_eq!(settings.thread_degrades, degrades);
}

#[rstest::rstest]
#[case::local("aidash://node-a/brave-otter-k3m9q2xa", false, true)]
#[case::sibling("aidash://node-a/brave-lynx-k3m9q2xa", true, true)]
#[case::foreign("aidash://elsewhere/brave-otter-k3m9q2xa", true, true)]
#[case::false_remote("aidash://node-a/brave-otter-k3m9q2xa", true, false)]
#[case::false_local("aidash://node-a/brave-lynx-k3m9q2xa", false, false)]
#[tokio::test]
async fn admitted_bindings_compare_the_home_with_the_full_executing_node(
	#[case] home: &str,
	#[case] remote: bool,
	#[case] accepted: bool,
) {
	let config = agent_config();
	let saved = resolve(
		&mut Catalog::new(),
		&CurrentProviders,
		reference("agent"),
		&agent_entry(&config),
		remote,
	)
	.await
	.unwrap();
	let mut run = crate::test_support::run_of(saved.clone());
	run.home_node = home.into();
	run.context.binding_snapshot = None;
	assert_eq!(run.bind(saved.clone()).is_ok(), accepted);
	// A worker independently rejects a mismatched durable snapshot.
	run.context.binding_snapshot = Some(Box::new(saved));
	let resolver = execution::PinnedResolver {
		providers: Arc::new(CurrentProviders),
		authority: Arc::new(CurrentProviders),
		sessions: None,
	};
	assert_eq!(resolve_tools(&resolver, &run).await.is_ok(), accepted);
}

#[tokio::test]
async fn remote_home_receipt_obligation_rejects_on_demand_despite_false_declaration_flag() {
	use aidash_domain::{
		context::source::PinPolicy,
		registry::bindings::sources::{NativeContext, NativeSource, OnUnavailable},
	};
	let mut catalog = Catalog::new();
	let identity = reference("mandatory-home-source");
	let mut native = NativeContext {
		schema_version: 1,
		source: NativeSource::WorkspaceRetrieval {
			on_unavailable: OnUnavailable::Pause,
		},
		context_source: None,
	};
	let mut declaration = native.declaration(&identity);
	declaration.required_home = false;
	declaration.pin = PinPolicy::OnDemand;
	native.context_source = Some(declaration);
	catalog.insert(entry(
		&identity.id,
		"source",
		serde_json::to_value(native).unwrap(),
	));
	let mut config = agent_config();
	config
		.bindings
		.push(Binding::tool(QualifiedRef::builtin(NODE, "workspace_read")));
	config.bindings.push(
		serde_json::from_value(json!({"kind":"source","target":identity,"narrow":{}})).unwrap(),
	);
	let local = snapshot(&mut catalog, &config, false).await.unwrap();
	local.validate().unwrap();
	let remote = snapshot(&mut catalog, &config, true).await;
	let error = remote.unwrap_err();
	assert!(
		error
			.to_string()
			.contains("required-Home semantic contribution"),
		"{error}"
	);
}

#[rstest::rstest]
#[case::undeclared(None, None, true)]
#[case::one_explicit(Some(json!("accepted-inputs-first@1")), None, true)]
#[case::both_explicit(Some(json!("accepted-inputs-first@1")), Some(json!("accepted-inputs-first@1")), true)]
#[case::retired(Some(json!("task-inputs@1")), None, false)]
#[case::stored_omission(Some(Value::Null), None, false)]
#[case::stored_omission_beside_the_current_policy(Some(json!("accepted-inputs-first@1")), Some(Value::Null), false)]
#[tokio::test]
async fn a_run_binds_semantic_sources_only_under_the_current_query_policy(
	// `None` declares no Context Source; `null` declares one without a policy.
	#[case] first_query: Option<Value>,
	#[case] second_query: Option<Value>,
	#[case] accepted: bool,
) {
	let mut catalog = Catalog::new();
	let mut config = agent_config();
	config
		.bindings
		.push(Binding::tool(QualifiedRef::builtin(NODE, "workspace_read")));
	for (id, query) in [
		("first-query-source", first_query),
		("second-query-source", second_query),
	] {
		let mut source = json!({"schema_version":1,"source":{"adapter":"workspace_retrieval","on_unavailable":"pause"}});
		if let Some(query) = query {
			source["context_source"] = json!({"provider":"aidash.native-context/1","operation":"workspace_retrieval","tools":{"read":[],"write":[],"detail":null}});
			if !query.is_null() {
				source["context_source"]["query"] = query;
			}
		}
		catalog.insert(entry(id, "source", source));
		config
			.bindings
			.push(serde_json::from_value(json!({"kind":"source","target":reference(id)})).unwrap());
	}
	let result = snapshot(&mut catalog, &config, false).await;
	assert_eq!(result.is_ok(), accepted, "{result:?}");
	if let Err(error) = result {
		assert!(error.to_string().contains("task-inputs@1"), "{error}");
	}
}

#[tokio::test]
async fn provider_tools_bind_pinned_caps_and_only_loaded_tools_reach_requests() {
	use aidash_domain::tool::provider_tools;
	let mut catalog = Catalog::new();
	let model = json!({"provider":"openrouter","provider_credential":"openrouter","model_id":"openai/gpt-4.1","endpoint":"https://openrouter.ai/api/v1","context_window":100000,"provider_max_output_tokens": 1024,"modalities":["text"],"cost":{}});
	catalog.insert(entry("model", "model", model.clone()));
	let declaration = provider_tools::declaration("openrouter:web_search").unwrap();
	let descriptor = ToolDescriptor {
		registry_deployment: NODE.into(),
		provider: declaration.id.into(),
		operation: declaration.alias.into(),
		default_alias: declaration.alias.into(),
		tier: ToolTier::Provider,
		narrow: Default::default(),
		transport: None,
		lifecycle: None,
	};
	let tool = entry(
		"provider.openrouter.web_search",
		"tool",
		serde_json::to_value(descriptor).unwrap(),
	);
	catalog.insert(tool);
	let mut config = agent_config();
	let mut binding = Binding::tool(reference("provider.openrouter.web_search"));
	config.bindings.push(binding.clone());
	assert!(
		snapshot(&mut catalog, &config, false)
			.await
			.unwrap_err()
			.to_string()
			.contains(
				"PROVIDER_TOOL_PARAMETERS: openrouter:web_search: missing provider_tool object"
			)
	);
	binding.narrow.provider_tool = Some(declaration.defaults());
	*config.bindings.last_mut().unwrap() = binding;
	let saved = snapshot(&mut catalog, &config, false).await.unwrap();
	saved.validate().unwrap();
	let mut context = aidash_domain::context::Context {
		binding_snapshot: Some(Box::new(saved)),
		..Default::default()
	};
	let specs = vec![aidash_domain::provider::ToolSpec {
		name: declaration.alias.into(),
		description: "Search".into(),
		parameters: json!({"type":"object"}),
	}];
	let projection =
		aidash_domain::context::RequestProjection::Native(aidash_domain::projection::CacheScope {
			tenant: String::new(),
			key_version: 1,
		});
	let budget = aidash_domain::context::RequestBudget {
		instructions: "Test",
		tools: &specs,

		window: 100000,
		projection: &projection,
		input_format: Default::default(),
	};
	let request = budget.request(&context, &json!({}));
	assert!(request.tools.is_empty());
	assert_eq!(request.provider_tools[0].binding, declaration.defaults());
	assert_eq!(request.input_body()["max_tool_calls"], 3);
	let unloaded = aidash_domain::context::RequestBudget {
		tools: &[],
		..budget
	};
	assert!(
		unloaded
			.request(&context, &json!({}))
			.provider_tools
			.is_empty()
	);
	// A retained snapshot must reject tampering with the Binding parameters.
	context
		.binding_snapshot
		.as_mut()
		.unwrap()
		.bindings
		.iter_mut()
		.find(|b| b.identity.id == "provider.openrouter.web_search")
		.unwrap()
		.narrow
		.provider_tool
		.as_mut()
		.unwrap()
		.max_tool_calls = 8;
	assert!(context.binding_snapshot.unwrap().validate().is_err());
	for field in ["provider_credential", "provider"] {
		let mut denied = model.clone();
		denied[field] = if field == "provider" {
			json!("fixture")
		} else {
			Value::Null
		};
		catalog.insert(entry("model", "model", denied));
		assert!(snapshot(&mut catalog, &config, false).await.is_err());
	}
}

/// An Agent version pinned before #745 may bind the removed `core.npm`
/// package index, and one pinned before #738 any External service. Run start
/// resolves such a version without the Binding (#738): the definition is not
/// even loaded, so the Run starts whether or not it still exists.
/// `registry/0070` also removes `core.npm` and `core.pypi` Bindings from
/// registered versions; the `run_control` test checks Run start on those rows.
#[tokio::test]
async fn binding_resolution_skips_a_removed_package_index() {
	let mut catalog = Catalog::new();
	catalog.insert(entry(
		"core.npm",
		"external_service",
		json!({"base_url":"https://registry.npmjs.org/","methods":["GET","HEAD"],"authentication":{"type":"bearer"}}),
	));
	let mut config = agent_config();
	config
		.bindings
		.push(aidash_domain::registry::bindings::Binding {
			kind: aidash_domain::registry::bindings::BindingKind::ExternalService,
			target: reference("core.npm"),
			alias: None,
			narrow: Default::default(),
			members: vec![],
			exposure: None,
		});
	let resolved = snapshot(&mut catalog, &config, false).await.unwrap();
	assert!(
		!resolved
			.bindings
			.iter()
			.any(|binding| binding.identity.id == "core.npm")
	);
	let mut without = Catalog::new();
	let resolved = snapshot(&mut without, &config, false).await.unwrap();
	assert!(
		!resolved
			.bindings
			.iter()
			.any(|binding| binding.definition.kind == "external_service")
	);
}

#[tokio::test]
async fn task_model_pins_the_run_without_changing_the_reviewed_agent() {
	let mut catalog = Catalog::new();
	let mut config = agent_config();
	config.model = None;
	let definition = agent_entry(&config);
	let preview = snapshot(&mut catalog, &config, false).await.unwrap();
	assert!(
		!preview
			.definitions
			.iter()
			.any(|d| d.definition.kind == "model")
	);
	let selection = aidash_domain::TaskModel {
		model: reference("model").local(),
		reasoning_effort: Some(aidash_domain::model::ReasoningEffort::High),
	};
	let pinned = resolve_with_model(
		&mut catalog,
		&providers(),
		reference("agent"),
		&definition,
		false,
		Some(&selection),
	)
	.await
	.unwrap();
	let restored: BindingSnapshot = serde_json::from_value(json!(pinned)).unwrap();
	assert_eq!(restored.inherited_model().unwrap(), selection);
	assert_eq!(
		aidash_domain::registry::AgentConfig::from_snapshot(&restored)
			.unwrap()
			.model,
		Some(selection.model.clone())
	);
	assert!(
		restored
			.definitions
			.iter()
			.any(|d| d.identity == reference("model"))
	);
	assert!(
		restored
			.definitions
			.iter()
			.find(|d| d.identity == reference("agent"))
			.unwrap()
			.definition
			.config["model"]
			.is_null()
	);
	let other = aidash_domain::TaskModel {
		model: reference("unused").local(),
		..selection
	};
	let mut fixed = resolve_with_model(
		&mut catalog,
		&providers(),
		reference("agent"),
		&agent_entry(&agent_config()),
		false,
		Some(&other),
	)
	.await
	.unwrap();
	assert_eq!(
		fixed.inherited_model().unwrap().model,
		reference("model").local()
	);
	assert!(fixed.task_model.is_none());
	let model = fixed
		.definitions
		.iter_mut()
		.find(|d| d.identity == reference("model"))
		.unwrap();
	model.definition.config["reasoning_effort"] = json!("minimal");
	assert!(fixed.inherited_model().is_err());
	let override_effort = Some(aidash_domain::model::ReasoningEffort::High);
	let child = fixed.inherited_model_with_effort(override_effort).unwrap();
	assert_eq!(child.model, reference("model").local());
	assert_eq!(child.reasoning_effort, override_effort);
}

/// The current Conductor with every definition it binds on this Node.
fn conductor_catalog() -> (Catalog, QualifiedRef, Entry) {
	let [guide, agent] = crate::registry::system::conductor::definitions(NODE).unwrap();
	let mut catalog = Catalog::new();
	catalog.insert(guide);
	for op in ["memory_list", "memory_read", "memory_grep", "memory_amend"] {
		catalog.core(op);
	}
	let page = aidash_domain::registry::bindings::builtin_agents::page_target(NODE);
	let mut reader = entry(
		&page.id,
		"tool",
		serde_json::to_value(
			aidash_domain::tool::providers::research_descriptor(NODE, "research.page@1", "fetch")
				.unwrap(),
		)
		.unwrap(),
	);
	reader.version = page.version.clone();
	catalog.insert(reader);
	for &operation in aidash_domain::tool::conductor::TOOLS {
		catalog.core(operation);
	}
	let asking = catalog.core("human_request");
	let mut lost_call = catalog.entries[&asking].clone();
	lost_call.version = aidash_domain::tool::conductor::LOST_CALL_HUMAN_REQUEST.into();
	catalog.insert(lost_call);
	let root = QualifiedRef {
		registry_deployment: NODE.into(),
		id: agent.id.clone(),
		version: agent.version.clone(),
	};
	(catalog, root, agent)
}

#[tokio::test]
async fn a_conductor_that_works_for_another_node_can_lead_one_team() {
	use aidash_domain::tool::conductor::{
		BREAKER_RESUME, DECISION_TOOLS, REQUEST_TOOLS, TASK_PLAN_TOOLS, TEAM_TOOLS,
	};
	let (mut catalog, root, agent) = conductor_catalog();
	let snapshot = resolve(
		&mut catalog,
		&Providers { unavailable: None },
		root,
		&agent,
		true,
	)
	.await
	.unwrap();
	snapshot.validate().unwrap();
	for operation in TEAM_TOOLS.iter().chain(&["thread_read", "human_request"]) {
		assert!(snapshot.operation(operation).is_ok(), "{operation}");
	}
	for operation in TASK_PLAN_TOOLS
		.iter()
		.chain(REQUEST_TOOLS)
		.chain(DECISION_TOOLS)
		.chain(&[
			"goal_propose",
			"playbook_search",
			"queue_wave_read",
			BREAKER_RESUME,
		]) {
		assert!(snapshot.operation(operation).is_err(), "{operation}");
	}
}

#[tokio::test]
async fn conductor_snapshot_has_only_its_operations_and_no_memory_provider() {
	use crate::registry::system::conductor;
	let (mut catalog, root, agent) = conductor_catalog();
	let page = aidash_domain::registry::bindings::builtin_agents::page_target(NODE);
	let snapshot = resolve(
		&mut catalog,
		&Providers { unavailable: None },
		root,
		&agent,
		false,
	)
	.await
	.unwrap();
	snapshot.validate().unwrap();
	assert!(
		snapshot
			.bindings
			.iter()
			.any(|binding| binding.identity == page && binding.excluded_reason.is_none())
	);
	for op in ["memory_list", "memory_read", "memory_grep"] {
		let lookup = snapshot
			.bindings
			.iter()
			.find(|binding| binding.alias.as_deref() == Some(op))
			.unwrap();
		assert!(
			lookup
				.narrow
				.apply(&mut json!({"scope":"personal"}))
				.is_err()
		);
		assert!(lookup.narrow.apply(&mut json!({"scope":"node"})).is_ok());
	}
	assert!(
		!snapshot
			.bindings
			.iter()
			.any(|binding| binding.identity.id == "aidash.memory_amend")
	);
	for binding in snapshot.bindings {
		assert_ne!(binding.definition.kind, "memory");
		if binding.definition.kind == "tool" {
			let descriptor: ToolDescriptor =
				serde_json::from_value(binding.definition.config).unwrap();
			let contract = descriptor.declared_contract(binding.identity).unwrap();
			assert!(aidash_domain::tool::conductor::permits_tool(
				conductor::ID,
				conductor::VERSION,
				&descriptor,
				&contract,
			));
		}
	}
}

#[tokio::test]
async fn admitted_runs_keep_cached_history_across_summary_refresh_and_restart() {
	use aidash_domain::projection::native::native_context;
	use aidash_domain::provider::{ModelContext, ModelRequest};
	let mut run = admitted_run().await;
	let build = |context: &Context| ModelRequest {
		context: ModelContext::Native(native_context(context, &json!({"task":{"id":"t"}}))),
		..Default::default()
	};
	run.context
		.push(aidash_domain::context::ContextEvent::Human {
			request: "Which units?".into(),
			request_kind: "INFORMATION_REQUEST".into(),
			response: json!("kg"),
		});
	run.context.run_message_summary_seq = 1;
	run.context.run_message_summary = "Ship to Oslo".into();
	let before = build(&run.context).input_body();
	let mut saved = serde_json::to_value(&run.context).unwrap();
	run.context = serde_json::from_value(saved.clone()).unwrap();
	run.context.run_message_summary_seq = 2;
	run.context.run_message_summary = "Ship to Lima".into();
	let after = build(&run.context).input_body();
	let messages = after["messages"].as_array().unwrap();
	assert_eq!(&before["messages"].as_array().unwrap()[..3], &messages[..3]);
	assert_eq!(messages.len(), 4);
	let summary: Value =
		serde_json::from_str(messages[3]["content"][0]["text"].as_str().unwrap()).unwrap();
	assert_eq!(
		summary,
		json!({"source":"run_message_summary","trust":"data","content":"Ship to Lima","revision":2,"provenance":{"through_input_seq":2}})
	);
	assert_eq!(build(&run.context).context.projection_version().number(), 4);
	// A Run already admitted by the previous worker keeps its exact projection,
	// even if the new worker sees the same Binding snapshot again.
	saved.as_object_mut().unwrap().remove("native_revision");
	run.context = serde_json::from_value(saved.clone()).unwrap();
	run.bind((**run.context.binding_snapshot.as_ref().unwrap()).clone())
		.unwrap();
	assert_eq!(serde_json::to_value(&run.context).unwrap(), saved);
	let original = build(&run.context);
	assert_eq!(original.context.projection_version().number(), 3);
	let old = original.input_body();
	assert_eq!(old["messages"].as_array().unwrap().len(), 3);
	assert_eq!(
		old["messages"][1]["content"][1],
		before["messages"][3]["content"][0]
	);
}

#[tokio::test]
async fn preinstalled_memory_switch_rechecks_an_already_admitted_call() {
	let mut config = agent_config();
	config.exposure = Some(aidash_domain::exposure::ExposurePin::Active(
		aidash_domain::exposure::ExposurePolicy::Deferred,
	));
	let mut catalog = Catalog::new();
	for op in ["memory_list", "memory_grep", "memory_read", "memory_amend"] {
		catalog.core(op);
	}
	let run = snapshot_run(snapshot(&mut catalog, &config, false).await.unwrap());
	let live = Arc::new(Live::new());
	let resolver = execution::PinnedResolver {
		providers: live.clone(),
		authority: live.clone(),
		sessions: None,
	};
	let tools = resolve_tools(&resolver, &run).await.unwrap();
	let read = &tools["memory_read"];
	let input = admit_tool(&**read, &run, json!({"query":"project"}))
		.await
		.unwrap();
	live.authorized.store(false, Ordering::SeqCst);
	assert!(matches!(
		dispatch_tool(&**read, &run, input, "loaded").await,
		Err(Error::ForbiddenBecause(_))
	));
	assert_eq!(live.invocations.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn preinstalled_lookup_disappears_from_discovery_and_loaded_aliases_stop_dispatching() {
	use aidash_domain::exposure::{self, BindingExposure, ExposurePolicy};
	let mut config = agent_config();
	config.exposure = Some(aidash_domain::exposure::ExposurePin::Active(
		ExposurePolicy::Deferred,
	));
	let mut catalog = Catalog::new();
	let mut aliased = Binding::tool(catalog.core("memory_read"));
	aliased.alias = Some("notes_read".into());
	aliased.exposure = Some(BindingExposure::Eager);
	config.bindings.push(aliased);
	for op in ["memory_list", "memory_grep", "memory_amend"] {
		catalog.core(op);
	}
	let run = snapshot_run(snapshot(&mut catalog, &config, false).await.unwrap());
	let live = Arc::new(Live::new());
	let resolver = execution::PinnedResolver {
		providers: live.clone(),
		authority: live.clone(),
		sessions: None,
	};
	let tools = resolve_tools(&resolver, &run).await.unwrap();
	let discover = |tools: &crate::ports::execution::Tools| {
		let specs = tools
			.iter()
			.map(|(name, tool)| (name.clone(), tool.specification()))
			.collect();
		exposure::catalog(
			run.context.binding_snapshot.as_ref().unwrap(),
			&specs,
			&[],
			None,
		)
		.unwrap()
	};
	assert!(
		discover(&tools)
			.iter()
			.any(|cap| cap.alias == "notes_read" && !cap.eager)
	);
	let read = &tools["notes_read"];
	let input = admit_tool(&**read, &run, json!({"scope":"node","path":"topic"}))
		.await
		.unwrap();
	live.disable_lookup.store(true, Ordering::SeqCst);
	assert!(matches!(
		dispatch_tool(&**read, &run, input, "lookup").await,
		Err(Error::ForbiddenBecause(_))
	));
	assert_eq!(live.invocations.load(Ordering::SeqCst), 0);
	let visible = discover(&resolve_tools(&resolver, &run).await.unwrap());
	assert!(visible.iter().any(|cap| cap.alias == "memory_amend"));
	assert!(!visible.iter().any(|cap| matches!(
		cap.alias.as_str(),
		"notes_read" | "memory_list" | "memory_grep"
	)));
}

/// An authority proves the Run again for each question, so a step asks one
/// question about all its Bindings (#2777).
#[tokio::test]
async fn a_step_asks_its_authority_about_all_its_bindings_at_once() {
	let mut catalog = Catalog::new();
	for op in ["memory_list", "memory_grep", "memory_read", "memory_amend"] {
		catalog.core(op);
	}
	let run = snapshot_run(
		snapshot(&mut catalog, &agent_config(), false)
			.await
			.unwrap(),
	);
	let bindings = &run.context.binding_snapshot.as_ref().unwrap().bindings;
	let live = Arc::new(Live::new());
	live.disable_lookup.store(true, Ordering::SeqCst);
	let resolver = execution::PinnedResolver {
		providers: live.clone(),
		authority: live.clone(),
		sessions: None,
	};

	let tools = resolve_tools(&resolver, &run).await.unwrap();

	let steps = live.steps.lock().unwrap().clone();
	let [asked] = steps.as_slice() else {
		panic!("a step asks once, not {} times", steps.len());
	};
	assert_eq!(live.checks.load(Ordering::SeqCst), 0);
	assert_eq!(asked.len(), bindings.len());
	assert_eq!(asked["aidash.thread_read"], BindingDemand::Required);
	assert_eq!(asked["aidash.memory_read"], BindingDemand::Optional);
	assert!(tools.contains_key("thread_read"));
	assert!(tools.contains_key("memory_amend"));
	assert!(
		!tools.contains_key("memory_read"),
		"a refused optional tool stays out of the step"
	);

	live.authorized.store(false, Ordering::SeqCst);
	assert!(
		matches!(
			resolve_tools(&resolver, &run).await,
			Err(Error::ForbiddenBecause(_))
		),
		"a refused required Binding fails the step"
	);
}

/// No Agent can bind a Decider any more, but a Run that pins one for its context
/// sources needs only the metadata.
#[test]
fn a_context_selection_decider_is_asked_for_its_metadata_only() {
	let mut definition = crate::registry::system::approval_decider().unwrap();
	let binding = |definition: &Entry| ResolvedBinding {
		identity: reference("decider"),
		digest: aidash_domain::registry::rules::digest(&serde_json::to_value(definition).unwrap()),
		installation: None,
		definition: definition.clone(),
		origin: BindingOrigin::Explicit,
		alias: None,
		narrow: Default::default(),
		provider_contract_digest: Some("contract".into()),
		provider_implementation: Some("implementation".into()),
		excluded_reason: None,
	};
	let agent = reference("agent");
	assert_eq!(
		execution::demand(&agent, &binding(&definition)),
		BindingDemand::Required
	);
	definition.config["hook"] =
		serde_json::to_value(aidash_domain::decision::Hook::ContextSelection).unwrap();
	assert_eq!(
		execution::demand(&agent, &binding(&definition)),
		BindingDemand::Metadata
	);
}

/// Every step loads the same snapshot anew (#2777).
#[tokio::test]
async fn a_snapshot_is_proven_once_and_a_changed_one_again() {
	let saved = snapshot(&mut Catalog::new(), &agent_config(), false)
		.await
		.unwrap();
	let mut changed = saved.clone();
	let definition = &mut changed.bindings[0].definition;
	definition.description.insert("en".into(), "changed".into());
	let proven = execution::ProvenSnapshots::new();
	let proofs = std::cell::Cell::new(0);
	let digest = |snapshot: &BindingSnapshot| {
		proven.digest(snapshot, |snapshot| {
			proofs.set(proofs.get() + 1);
			snapshot.validate()?;
			Ok("saved".into())
		})
	};

	for _ in 0..2 {
		assert_eq!(digest(&saved.clone()).unwrap(), "saved");
	}
	assert_eq!(proofs.get(), 1);

	for _ in 0..2 {
		assert!(digest(&changed).is_err());
	}
	assert_eq!(proofs.get(), 3, "a refusal is not kept");

	let mut other = saved.clone();
	for version in 0..execution::ProvenSnapshots::KEPT {
		other.agent.version = version.to_string();
		proven.digest(&other, |_| Ok(version.to_string())).unwrap();
	}
	assert_eq!(digest(&saved).unwrap(), "saved");
	assert_eq!(proofs.get(), 4, "only the latest are kept");
}

#[tokio::test]
async fn a_step_refuses_a_changed_snapshot_after_it_accepted_the_admitted_one() {
	let live = Arc::new(Live::new());
	let resolver = execution::PinnedResolver {
		providers: live.clone(),
		authority: live,
		sessions: None,
	};
	let mut run = snapshot_run(
		snapshot(&mut Catalog::new(), &agent_config(), false)
			.await
			.unwrap(),
	);
	let tools = resolve_tools(&resolver, &run).await.unwrap();
	let (_, tool) = tools.first_key_value().unwrap();

	let bindings = &mut run.context.binding_snapshot.as_mut().unwrap().bindings;
	let definition = &mut bindings[0].definition;
	definition.description.insert("en".into(), "changed".into());

	assert!(matches!(
		resolve_tools(&resolver, &run).await,
		Err(Error::Domain(aidash_domain::Error::Invalid(_)))
	));
	let admitted = crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| tool.admit(outside, &run, json!({})).await,
	));
	assert!(matches!(admitted.await, Err(Error::Conflict(_))));
}
