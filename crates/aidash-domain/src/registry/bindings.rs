//! Immutable capability references, supported restrictions and Run resolution records.
use super::{EntityRef, Entry, Projection};
use crate::{
	Error, Result,
	exposure::{BindingExposure, ExposurePin, ExposurePolicy},
	nodes::DeploymentId,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

pub const BINDING_SCHEMA: u8 = 1;
pub mod builtin_agents;
pub mod builtin_skills;
pub mod memory_defaults;
mod snapshot;
pub mod source_defaults;
pub mod sources;
pub const MAX_BINDINGS: usize = 128;
/// Default Tool sets an Agent version may have been normalized with: today's
/// (0) and seven historical ones (see `AgentBindings::normalize_mode`).
const HISTORICAL_DEFAULT_SETS: u8 = 8;
/// Default file tools whose builtin moved to 1.0.1 with the Execution Pod
/// (#745). Every historical default set bound them at 1.0.0.
const POD_FILE_TOOLS: &[&str] = &["file_read", "file_search", "attachment_copy"];
/// Maximum Tool Parallelism for a Run.
pub const MAX_TOOL_PARALLELISM: u8 = 64;
pub const REQUIRED_TOOLS: &[&str] = &["thread_read", "human_request", "task_outcome"];
pub const DEFAULT_TOOLS: &[&str] = &[
	"connection_request",
	"thread_observe",
	"thread_search",
	"task_wait",
	"file_search",
	"drive_search",
	"drive_copy",
	"file_read",
	"task_create",
	"task_delegate",
	"agent_discover",
	"deliverable_note",
	"thread_message",
	"attachment_copy",
	"duty_create",
	"duty_list",
	"duty_update",
	"duty_delete",
	"skill_asset_read",
];
/// The core capability `schedules` (#557): on by default, so its tools are
/// default tools an Agent definition removes with `remove_default`.
pub const SCHEDULE_TOOLS: &[&str] = &["duty_create", "duty_list", "duty_update", "duty_delete"];
/// Whether a resolved definition is a memory provider. A native conversation
/// or semantic memory source (a definition with `schema_version`) is a
/// `memory` Binding without one: it only feeds automatic context. This is
/// the rule behind `AgentConfig::memory`, so memory tools are offered exactly
/// when `AgentFlag::MemoryRead`/`MemoryWrite` can permit them.
pub fn memory_provider(kind: &str, config: &serde_json::Value) -> bool {
	kind == "memory" && config.get("schema_version").is_none()
}
pub const SKILL_TOOLS: &[&str] = &["skill_list", "skill_load", "skill_read"];
/// Required under `deferred@1` only, with canonical aliases.
pub const EXPOSURE_TOOLS: &[&str] = &[
	"capability_search",
	"capability_describe",
	"capability_load",
];
/// Replaces `SKILL_TOOLS` in the `deferred@1` default set.
pub const SKILL_ASSET_READ: &str = "skill_asset_read";

/// Typed exact edges used by admission and durable snapshot validation. Foreign
/// qualifiers are retained, including delegation targets; no local ID guessing.
pub fn definition_references(
	identity: &QualifiedRef,
	entry: &Entry,
) -> Result<Vec<(QualifiedRef, String)>> {
	definition_references_with(identity, entry, |_| {
		entry.normalized_bindings(&identity.registry_deployment)
	})
}

fn definition_references_with(
	identity: &QualifiedRef,
	entry: &Entry,
	normalize: impl FnOnce(&AgentBindings) -> Result<Vec<NormalizedBinding>>,
) -> Result<Vec<(QualifiedRef, String)>> {
	let mut result = vec![];
	let local = |reference: &EntityRef| QualifiedRef {
		registry_deployment: identity.registry_deployment.clone(),
		id: reference.id.clone(),
		version: reference.version.clone(),
	};
	match entry.kind.as_str() {
		"agent" => {
			let config: AgentBindings = AgentBindings::from_stored(entry.config.clone())?;
			config.validate()?;
			result.extend(
				config
					.model
					.iter()
					.map(|model| (local(model), "model".into())),
			);
			if let Some(embedding) = &config.reference_embedding {
				result.push((local(embedding), "embedding".into()));
			}
			for normalized in normalize(&config)? {
				let kind = match normalized.binding.kind {
					BindingKind::Tool => "tool",
					BindingKind::Bundle => "bundle",
					BindingKind::Skill => "skill",
					BindingKind::Memory => "memory",
					BindingKind::Source => "source",
					BindingKind::Decider => "decider",
					// An Agent no longer binds an External service (#738): an
					// older version's Binding is no edge of its closure.
					BindingKind::ExternalService => continue,
				};
				result.push((normalized.binding.target, kind.into()));
			}
		}
		"bundle" => {
			let config: BundleConfig = serde_json::from_value(entry.config.clone())?;
			config.validate()?;
			result.extend(
				config
					.members
					.into_iter()
					.map(|r| (r, "tool_or_bundle".into())),
			);
		}
		"tool" => {
			let descriptor: crate::tool::providers::ToolDescriptor =
				serde_json::from_value(entry.config.clone())?;
			if descriptor.registry_deployment != identity.registry_deployment {
				return Err(Error::Invalid(
					"descriptor origin differs from its qualified identity".into(),
				));
			}
			if let Some(lifecycle) = descriptor.lifecycle {
				result.extend(
					[lifecycle.poll, lifecycle.cancel]
						.into_iter()
						.map(|r| (r, "tool".into())),
				);
			}
			if let Some(crate::tool::ToolConfig::Agent { node_id, agent }) = descriptor.transport {
				result.push((
					QualifiedRef {
						registry_deployment: node_id,
						id: agent.id,
						version: agent.version,
					},
					"agent".into(),
				));
			}
		}
		"memory" | "source" if entry.config.get("schema_version").is_some() => {
			if let Some(native) = sources::validate_definition(entry)?
				&& let Some(declaration) = native.context_source
			{
				result.extend(declaration.references());
			}
		}
		"memory" => {
			let provider: crate::memory::ProviderConfig =
				serde_json::from_value(entry.config.clone())?;
			if let Some(declaration) = provider.context_source {
				if !memory_defaults::is_builtin_memory(entry) {
					declaration.validate()?;
				}
				result.extend(declaration.references());
			}
			for role in [
				provider.policy.extraction,
				provider.policy.derivation,
				provider.policy.reflection,
			] {
				if let crate::memory::RoleModel::Entry(reference) = role {
					result.push((local(&reference), "model".into()));
				}
			}
			if let Some(reference) = provider.policy.embedding {
				result.push((local(&reference), "embedding".into()));
			}
			// The built-in provider's fixed local algorithms are implementation
			// details, rather than independent user-selected Registry dependencies.
			if !memory_defaults::is_builtin_memory(entry) {
				result.push((local(&provider.policy.reranker), "reranker".into()));
				result.push((local(&provider.policy.tokenizer), "tokenizer".into()));
			}
		}
		"source" => {
			let source: crate::memory::SourceConfig = serde_json::from_value(entry.config.clone())?;
			result.push((local(&source.memory), "memory".into()));
			if let Some(declaration) = source.context_source {
				result.extend(declaration.references());
			}
		}
		"reranker" => {
			if let crate::memory::RerankerConfig::Model { model } =
				serde_json::from_value(entry.config.clone())?
			{
				result.push((local(&model), "model".into()));
			}
		}
		_ => {}
	}
	for (reference, _) in &result {
		reference.validate()?;
	}
	Ok(result)
}
pub fn reference_kind_matches(expected: &str, actual: &str) -> bool {
	expected == actual || expected == "tool_or_bundle" && matches!(actual, "tool" | "bundle")
}

/// Writable Agent schema. Normalization is a separate trusted registration result.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AgentBindings {
	pub model: Option<EntityRef>,
	/// Exact immutable embedding definition for private reference images.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub reference_embedding: Option<EntityRef>,
	#[serde(default)]
	pub instructions: String,
	#[serde(default)]
	pub bindings: Vec<Binding>,
	#[serde(default)]
	pub remove_default: Vec<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	#[schemars(with = "Option<ExposurePolicy>")]
	pub exposure: Option<ExposurePin>,
	/// Projection family for this Agent version's Runs (ADR 0015).
	/// Omitted means Native and is not serialized, so existing definitions,
	/// their digests and Binding snapshots stay byte-identical.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	#[schemars(with = "Option<crate::projection::ProjectionFamily>")]
	pub projection_version: Option<crate::projection::ProjectionPin>,
	/// Harness Contract this Agent version's Runs render with (#531). Omitted
	/// means `structured@4` and is not serialized, like `projection_version`.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	#[schemars(with = "Option<crate::harness_contract::HarnessContract>")]
	pub harness_contract: Option<crate::harness_contract::HarnessContractPin>,
	/// Prompt-caching choice pinned by every Run of this Agent. Omitted means
	/// enabled wherever the Run's model supports it, and is not serialized, like
	/// `projection_version`. New definitions may only write `off` (ADR 0115).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub prompt_cache: Option<crate::projection::PromptCache>,
	/// Explicit prompt-cache TTL preference for this Agent's Runs (ADR 0267).
	/// Omitted means `auto` and is not serialized, so existing definitions,
	/// their digests and Binding snapshots stay byte-identical.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub prompt_cache_ttl: Option<crate::projection::PromptCacheTtl>,
	/// The Agent Plugin copies this Agent version takes in (ADR 0072). Omitted when empty, so
	/// definitions without plugins keep their bytes and digests.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub agent_plugins: Vec<crate::agent_plugin::AgentPluginRef>,
	/// What this Agent version decides about the servers of those plugins. Omitted when empty,
	/// so definitions without settings keep their bytes and digests.
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	pub agent_plugin_settings: crate::agent_plugin::PluginSettings,
}
impl AgentBindings {
	/// Decode an already-stored or snapshotted Agent configuration, ignoring
	/// only the deferred exposure byte-cap keys retired in ADR 0272 while still
	/// rejecting any other unknown field. New Agent registrations must use
	/// strict `serde_json::from_value::<AgentBindings>`.
	pub fn from_stored(mut value: Value) -> Result<Self> {
		if let Some(exposure) = value.get_mut("exposure").and_then(Value::as_object_mut)
			&& exposure.get("version").and_then(Value::as_str) == Some("deferred@1")
		{
			for retired in ["metadata_bytes", "schema_bytes", "skill_bytes"] {
				exposure.remove(retired);
			}
		}
		Ok(serde_json::from_value(value)?)
	}

	/// Lookup is the common prerequisite for navigation and semantic search. The
	/// legacy recall tools follow it for every Agent; document reads and L0 use
	/// [`Self::excludes_document_lookup`].
	pub fn memory_lookup_disabled(&self, tenant: &[String]) -> bool {
		crate::tool::preinstalled::MemoryGroup::Lookup.disabled(tenant, &self.remove_default)
	}

	pub fn memory_edit_disabled(&self, tenant: &[String]) -> bool {
		crate::tool::preinstalled::MemoryGroup::Edit.disabled(tenant, &self.remove_default)
	}

	/// Evaluate removals by the declared operation, including aliased calls
	/// and the legacy paths into the same data.
	pub fn excludes_memory_tool(&self, agent: &QualifiedRef, id: &str) -> bool {
		use crate::tool::{conductor, preinstalled::MemoryGroup};
		let Some(operation) = id.strip_prefix("aidash.") else {
			return false;
		};
		let Some(group) = MemoryGroup::switch(operation) else {
			return false;
		};
		if agent.id == conductor::ID && MemoryGroup::operation(operation).is_some() {
			return group != MemoryGroup::Lookup || self.excludes_document_lookup(agent);
		}
		group.disabled(&[], &self.remove_default)
	}

	/// Whether this Agent gives up document lookup, and the L0 index with it.
	/// The Conductor removed the old recall tools to forbid Personal access, and
	/// still reads the shared scopes. Only the current names switch it off there.
	pub fn excludes_document_lookup(&self, agent: &QualifiedRef) -> bool {
		use crate::tool::{conductor, preinstalled::MemoryGroup};
		if agent.id != conductor::ID {
			return self.memory_lookup_disabled(&[]);
		}
		!conductor::is_intake_version(&agent.version)
			|| self
				.remove_default
				.iter()
				.any(|name| MemoryGroup::switch(name) == Some(MemoryGroup::Lookup))
	}

	/// Additional defaults are resolved against installed providers, outside
	/// saved normalization, just like release Skills. The Conductor removed the
	/// old Hindsight defaults to forbid Personal access, and gets scoped reads.
	pub fn internal_memory_defaults(&self, agent: &QualifiedRef) -> Vec<NormalizedBinding> {
		self.internal_memory_targets(agent)
			.into_iter()
			.filter(|target| !self.bindings.iter().any(|item| &item.target == target))
			.map(|target| NormalizedBinding {
				binding: Binding::tool(target),
				origin: BindingOrigin::Default,
			})
			.collect()
	}

	fn internal_memory_targets(&self, agent: &QualifiedRef) -> Vec<QualifiedRef> {
		use crate::tool::preinstalled::MemoryGroup;
		if self.exposure_policy().is_err() {
			return vec![];
		}
		MemoryGroup::ALL
			.into_iter()
			.flat_map(MemoryGroup::operations)
			.map(|operation| QualifiedRef::builtin(&agent.registry_deployment, operation))
			.filter(|target| !self.excludes_memory_tool(agent, &target.id))
			.collect()
	}

	/// A Home mapping covers all Lookup operations on both banks. It cannot
	/// carry per-operation restrictions or the Conductor's shared-only access.
	pub fn participant_lookups(
		&self,
		agent: &QualifiedRef,
		disabled: &[String],
	) -> Vec<QualifiedRef> {
		use crate::tool::{conductor, preinstalled::MEMORY_LOOKUP};
		if agent.id == conductor::ID || self.memory_lookup_disabled(disabled) {
			return vec![];
		}
		let targets = self.internal_memory_targets(agent);
		let mut lookups = Vec::new();
		for operation in MEMORY_LOOKUP {
			let target = QualifiedRef::builtin(&agent.registry_deployment, operation);
			if !targets.contains(&target)
				|| self.bindings.iter().any(|binding| {
					binding.target == target
						&& (binding.kind != BindingKind::Tool
							|| !binding.narrow.scope.is_empty()
							|| !binding.narrow.limits.is_empty())
				}) {
				return vec![];
			}
			lookups.push(target);
		}
		lookups
	}

	/// Whether some Agent Plugin carries a Skill, which makes it a Skill context like a Skill
	/// Source.
	pub fn has_plugin_skills(&self) -> bool {
		self.agent_plugins
			.iter()
			.any(|plugin| !plugin.skills.is_empty())
	}
	/// The resolved Exposure policy; retired or omitted policies fail.
	pub fn exposure_policy(&self) -> Result<ExposurePolicy> {
		crate::registry::execution_exposure(self.exposure).map_err(Error::ExposureRetired)
	}
	pub fn validate(&self) -> Result<()> {
		let policy = self.exposure_policy()?;
		policy.validate()?;
		let defaults = policy.default_tools();
		if self.bindings.len() > MAX_BINDINGS {
			return Err(Error::Invalid(format!(
				"Agent bindings accepts at most {MAX_BINDINGS} entries"
			)));
		}
		if self.instructions.trim().is_empty()
			&& !self
				.bindings
				.iter()
				.any(|b| b.kind == BindingKind::Skill && b.exposure == Some(BindingExposure::Eager))
		{
			return Err(Error::Invalid(
				"Provide nonempty Agent instructions or an eager Skill Binding".into(),
			));
		}
		// Saved definitions name the Workspace tools the Thread tools replace.
		if self.remove_default.iter().any(|name| {
			!defaults.contains(&crate::tool::thread_tools::current(name))
				&& !builtin_skills::IDS.contains(&name.as_str())
				&& crate::tool::preinstalled::MemoryGroup::switch(name).is_none()
		}) || self.remove_default.iter().collect::<BTreeSet<_>>().len()
			!= self.remove_default.len()
		{
			return Err(Error::Invalid(format!(
				"remove_default accepts unique built-in Skill IDs or Tool names from the exposure policy defaults: {}",
				defaults.join(", ")
			)));
		}
		let mut targets = BTreeSet::new();
		for binding in &self.bindings {
			binding.validate()?;
			if matches!(binding.kind, BindingKind::Memory | BindingKind::Decider) {
				return Err(Error::Invalid(
					"memory and approval judging are built in".into(),
				));
			}
			if binding.exposure.is_some()
				&& !matches!(
					binding.kind,
					BindingKind::Tool | BindingKind::Bundle | BindingKind::Skill
				) {
				return Err(Error::Invalid(
					"Binding exposure requires a Tool, bundle or Skill".into(),
				));
			}
			if !targets.insert(&binding.target) {
				return Err(Error::Invalid(format!(
					"duplicate Binding target {}@{} on {}; keep one Binding per target",
					binding.target.id, binding.target.version, binding.target.registry_deployment
				)));
			}
		}
		if self.bindings.iter().any(|b| b.kind == BindingKind::Skill)
			&& self
				.remove_default
				.iter()
				.any(|name| policy.skill_support_tools().contains(&name.as_str()))
		{
			return Err(Error::Invalid(
				"bound Skills require Skill support tools".into(),
			));
		}
		self.validate_agent_plugins()?;
		Ok(())
	}
	fn validate_agent_plugins(&self) -> Result<()> {
		let mut names = BTreeSet::new();
		let mut digests = BTreeSet::new();
		for plugin in &self.agent_plugins {
			plugin.validate()?;
			if !names.insert(&plugin.name) || !digests.insert(&plugin.digest) {
				return Err(Error::Invalid(
					"AGENT_PLUGIN_DUPLICATE: plugin names and digests are unique".into(),
				));
			}
		}
		crate::agent_plugin::validate_settings(
			&self.agent_plugin_settings,
			&self.agent_plugins,
			true,
		)
	}
	pub fn normalize(&self, node: &str) -> Result<Vec<NormalizedBinding>> {
		self.normalize_mode(node, 0, false)
	}
	/// `mode % HISTORICAL_DEFAULT_SETS` picks the default Tool set an Agent
	/// version was normalized with (0 today, 1–7 historical, where 5 is
	/// today's set before the Schedule tools of #557, which sets 1–5 lack, 6
	/// is today's set before the file tools moved to 1.0.1 with #745, which
	/// sets 1–6 predate, and 7 is today's set before the Thread tools of
	/// #1008 replaced the Workspace tools, which every historical set binds);
	/// `mode >= HISTORICAL_DEFAULT_SETS` also binds `subnode_task` at the 1.0.0
	/// it had before it moved to 1.1.0.
	/// `previous_scratch_tools` checks snapshots with the old file declarations.
	fn normalize_mode(
		&self,
		node: &str,
		mode: u8,
		previous_scratch_tools: bool,
	) -> Result<Vec<NormalizedBinding>> {
		self.validate()?;
		let previous_task_models = mode >= 2 * HISTORICAL_DEFAULT_SETS;
		let previous_builtin_versions = (mode / HISTORICAL_DEFAULT_SETS) % 2 == 1;
		let mode = mode % HISTORICAL_DEFAULT_SETS;
		let workspace_tools = mode != 0;
		let previous_file_tools = mode != 0 && mode != 7;
		// Sets 6 and 7 are today's set in every other way.
		let mode = if matches!(mode, 6 | 7) { 0 } else { mode };
		if mode != 0
			&& self.remove_default.iter().any(|name| {
				(mode == 1 && matches!(name.as_str(), "attachment_copy" | "workspace_search"))
					|| (mode == 2 && name == "workspace_search")
					|| (mode == 3 && name == "attachment_copy")
					|| SCHEDULE_TOOLS.contains(&name.as_str())
			}) {
			return Err(Error::Invalid("unknown historical default".into()));
		}
		crate::nodes::DeploymentId::parse(node)?;
		let mut result = Vec::new();
		let has_skills = self.bindings.iter().any(|b| b.kind == BindingKind::Skill);
		let policy = self.exposure_policy()?;
		let required_tools = policy.required_tools();
		let support = policy.skill_support_tools();
		for operation in required_tools.iter().chain(&policy.default_tools()) {
			// A historical set binds the Workspace tool a Thread tool replaces.
			let current = *operation;
			let operation = &if workspace_tools {
				crate::tool::thread_tools::former(current).unwrap_or(current)
			} else {
				current
			};
			if (mode == 1 && matches!(*operation, "workspace_search" | "attachment_copy"))
				|| (mode == 2 && *operation == "workspace_search")
				|| (mode == 3 && *operation == "attachment_copy")
				|| (mode != 0 && SCHEDULE_TOOLS.contains(operation))
			{
				continue;
			}
			let required = required_tools.contains(&current);
			// A definition may remove a Thread tool under either name.
			if !required
				&& self.remove_default.iter().any(|name| {
					name == operation || crate::tool::thread_tools::current(name) == current
				}) {
				continue;
			}
			let mut target = QualifiedRef::builtin(node, operation);
			if previous_scratch_tools && let Some(version) = pre_scratch_tool_version(operation) {
				target.version = version.into();
			}
			// Mode 2 predates image retrieval and mode 4 predates Thread
			// Attachment images (#622). `workspace_read` keeps the version each
			// pinned; `workspace_message` and `workspace_search` move to 1.1.0,
			// which only adds inputs (see `upgraded`).
			if mode == 1
				|| (mode == 3 && *operation != "workspace_read")
				|| (previous_file_tools && POD_FILE_TOOLS.contains(operation))
			{
				target.version = "1.0.0".into();
			} else if mode == 2 && *operation == "workspace_read" {
				target.version = "1.0.1".into();
			}
			if previous_task_models
				&& matches!(
					*operation,
					"task_create" | "task_delegate" | "duty_create" | "duty_update"
				) {
				target.version = "1.0.0".into();
			}
			let pinned: &[&str] = match *operation {
				"task_create" | "task_delegate" => &["1.0.0", "1.1.0", "1.2.0"],
				"duty_create" | "duty_update" => &["1.0.0", "1.1.0", "1.2.0"],
				"workspace_read" if matches!(mode, 0 | 3 | 4 | 5) => &["1.0.0", "1.0.1", "1.1.0"],
				"workspace_message" if matches!(mode, 0 | 5) => &["1.0.0", "1.0.1", "1.1.0"],
				"workspace_search" if matches!(mode, 0 | 5) => &["1.0.0", "1.1.0"],
				"file_read" => &["1.0.0", "1.0.1", "1.1.0", "1.2.0"],
				"file_search" | "attachment_copy" => &["1.0.0", "1.0.1"],
				"agent_discover" => &["1.0.0", "1.1.0", "1.2.0"],
				"capability_search" | "skill_asset_read" => &["1.0.0"],
				"capability_describe" | "capability_load" => &["1.0.0", "1.1.0"],
				"thread_read" | "thread_search" | "thread_message" => &["1.0.0"],
				"human_request" => &[crate::tool::conductor::LOST_CALL_HUMAN_REQUEST],
				_ => &[],
			};
			if let Some(binding) = self.bindings.iter().find(|b| {
				b.target.id == target.id
					&& b.target.registry_deployment == node
					&& pinned.contains(&b.target.version.as_str())
			}) {
				target = binding.target.clone();
			}

			if previous_builtin_versions && *operation == "subnode_task" {
				target.version = "1.0.0".into();
			}
			let explicit = self
				.bindings
				.iter()
				.find(|binding| binding.target == target);
			if let Some(explicit) = explicit
				&& explicit.kind != BindingKind::Tool
			{
				return Err(Error::Invalid("builtin must be bound as a Tool".into()));
			}
			result.push(NormalizedBinding {
				binding: explicit.cloned().unwrap_or_else(|| Binding::tool(target)),
				origin: if required {
					BindingOrigin::Required
				} else if has_skills && support.contains(&current) {
					BindingOrigin::SkillSupport
				} else if explicit.is_some() {
					BindingOrigin::Explicit
				} else {
					BindingOrigin::Default
				},
			});
		}
		for binding in &self.bindings {
			if !result
				.iter()
				.any(|bound| bound.binding.target == binding.target)
			{
				result.push(NormalizedBinding {
					binding: binding.clone(),
					origin: BindingOrigin::Explicit,
				});
			}
		}
		source_defaults::add_workspace_observation(node, &mut result)?;
		result.push(memory_defaults::binding(node));
		if result.len() > MAX_BINDINGS {
			return Err(Error::Invalid(
				"expanded Bindings exceed 128 entries".into(),
			));
		}
		Ok(result)
	}
}

/// Read-only registration metadata is compiled by the Node before publication.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AgentNormalization {
	pub schema_version: u8,
	pub registry_deployment: String,
	pub bindings: Vec<NormalizedBinding>,
}
impl Entry {
	// Earlier Conductors bound discovery 1.2 through their defaults.
	// Preserve that pin without changing their published config.
	fn pin_discovery(
		&self,
		bindings: &mut [NormalizedBinding],
		saved: Option<&AgentNormalization>,
	) {
		use crate::tool::conductor;
		let discovery = |item: &NormalizedBinding| {
			item.origin == BindingOrigin::Default
				&& item.binding.target.id == "aidash.agent_discover"
		};
		let version = if self.id == conductor::ID {
			(conductor::supports_version(&self.version)
				&& !matches!(
					self.version.as_str(),
					conductor::VERSION
						| conductor::MODULAR_GUIDE_VERSION
						| conductor::REQUESTS_VERSION
						| conductor::DECISIONS_VERSION
						| conductor::BREAKER_HOLD_VERSION
						| conductor::MEDIA_EVIDENCE_VERSION
						| conductor::SETTLEMENT_VERSION
						| conductor::MIGRATION_VERSION
						| conductor::ASK_VERIFICATION_VERSION
						| conductor::WORK_QUEUE_ITEMS_VERSION
						| conductor::DISCOVERY_VERSION
						| conductor::REGISTRY_VERSION
				))
			.then_some("1.2.0")
		} else {
			// Existing Agents retain the published default in their saved
			// normalization. Every other field is compared below.
			saved
				.and_then(|saved| saved.bindings.iter().find(|item| discovery(item)))
				.map(|item| item.binding.target.version.as_str())
				.filter(|version| matches!(*version, "1.0.0" | "1.1.0" | "1.2.0"))
		};
		if let Some(version) = version
			&& let Some(item) = bindings.iter_mut().find(|item| discovery(item))
		{
			item.binding.target.version = version.into();
		}
	}

	// Preserve historical exposure pins (`1.0.0` / `1.1.0`, including retired
	// `capability_unload@1.0.0`) recorded in earlier immutable Agent
	// normalizations so persisted BindingSnapshots remain verifiable across
	// upgrades (ADR 0268, ADR 0272).
	fn pin_historical_exposure<'saved>(
		node: &str,
		bindings: &mut Vec<NormalizedBinding>,
		saved_version: impl Fn(&str) -> Option<&'saved str>,
	) {
		for (id, historical) in [
			("aidash.capability_search", &["1.0.0"][..]),
			("aidash.capability_describe", &["1.0.0", "1.1.0"][..]),
			("aidash.capability_load", &["1.0.0", "1.1.0"][..]),
			("aidash.skill_asset_read", &["1.0.0"][..]),
		] {
			if let Some(version) = saved_version(id).filter(|v| historical.contains(v))
				&& let Some(item) = bindings.iter_mut().find(|item| {
					matches!(
						item.origin,
						BindingOrigin::Required
							| BindingOrigin::SkillSupport
							| BindingOrigin::Default
					) && item.binding.target.registry_deployment == node
						&& item.binding.target.id == id
				}) {
				item.binding.target.version = version.into();
			}
		}
		let unload = QualifiedRef {
			registry_deployment: node.into(),
			id: "aidash.capability_unload".into(),
			version: "1.0.0".into(),
		};
		if saved_version(&unload.id) == Some("1.0.0")
			&& bindings.iter().any(|item| {
				item.origin == BindingOrigin::Required
					&& item.binding.target.registry_deployment == node
					&& item.binding.target.id == "aidash.capability_load"
			}) {
			// If the historical Agent explicitly configured `aidash.capability_unload@1.0.0`,
			// `normalize_mode()` appended it at the tail as `Explicit`; hoist that exact
			// configured binding (preserving alias and narrowing) back into its pre-0138
			// Required slot right after `aidash.capability_load`.
			let explicit = bindings
				.iter()
				.position(|item| {
					item.origin == BindingOrigin::Explicit && item.binding.target == unload
				})
				.map(|pos| bindings.remove(pos).binding);
			if !bindings.iter().any(|item| item.binding.target == unload)
				&& let Some(index) = bindings.iter().position(|item| {
					item.origin == BindingOrigin::Required
						&& item.binding.target.registry_deployment == node
						&& item.binding.target.id == "aidash.capability_load"
				}) {
				bindings.insert(
					index + 1,
					NormalizedBinding {
						binding: explicit.unwrap_or_else(|| Binding::tool(unload)),
						origin: BindingOrigin::Required,
					},
				);
			}
		}
	}

	pub fn normalize_agent(&mut self, node: &str) -> Result<()> {
		if self.kind != "agent" {
			if self.binding_normalization.is_some() {
				return Err(Error::Invalid(
					"normalization is only valid for Agents".into(),
				));
			}
			return Ok(());
		}
		let config: AgentBindings = serde_json::from_value(self.config.clone())?;
		let mut bindings = config.normalize(node)?;
		self.pin_discovery(&mut bindings, None);
		self.binding_normalization = Some(AgentNormalization {
			schema_version: BINDING_SCHEMA,
			registry_deployment: node.into(),
			bindings,
		});
		Ok(())
	}
	pub fn normalized_bindings(&self, node: &str) -> Result<Vec<NormalizedBinding>> {
		let config: AgentBindings = AgentBindings::from_stored(self.config.clone())?;
		let _ = config.exposure_policy()?;
		if let Some(saved) = &self.binding_normalization {
			if saved.schema_version != BINDING_SCHEMA || saved.registry_deployment != node {
				return Err(Error::Invalid(
					"Agent normalization differs from its immutable definition".into(),
				));
			}
			// A saved normalization is compared, and resolved, with the tool
			// versions it would bind today while preserving pinned exposure
			// tool versions (ADR 0268, ADR 0272).
			let saved_bindings = upgraded(node, saved.bindings.clone());
			let matches = |mode: u8| {
				[false, true].into_iter().any(|previous_scratch_tools| {
					config
						.normalize_mode(node, mode, previous_scratch_tools)
						.is_ok_and(|mut expected| {
							self.pin_discovery(&mut expected, Some(saved));
							Self::pin_historical_exposure(node, &mut expected, |id| {
								saved
									.bindings
									.iter()
									.find(|item| {
										matches!(
											item.origin,
											BindingOrigin::Required
												| BindingOrigin::SkillSupport | BindingOrigin::Default
										) && item.binding.target.registry_deployment == node
											&& item.binding.target.id == id
									})
									.map(|item| item.binding.target.version.as_str())
							});
							upgraded(node, expected) == saved_bindings
						})
				})
			};
			if !(0..4 * HISTORICAL_DEFAULT_SETS).any(matches) {
				return Err(Error::Invalid(
					"Agent normalization differs from its immutable definition".into(),
				));
			}
			return Ok(saved_bindings);
		}
		let mut bindings = config.normalize(node)?;
		self.pin_discovery(&mut bindings, None);
		Ok(bindings)
	}

	/// Whether this Agent version pins the builtin Tool that can select Thread Attachments.
	/// This describes its Tools, not its model modalities, routes, or Run authority.
	pub fn supports_thread_attachment_selection(&self, node: &str) -> Result<bool> {
		if self.kind != "agent" {
			return Err(Error::Invalid("expected Agent definition".into()));
		}
		Ok(self.normalized_bindings(node)?.iter().any(|item| {
			item.binding.kind == BindingKind::Tool
				&& attachment_selection_tool(&item.binding.target, &item.binding.narrow, node)
		}))
	}
}

/// Bind `workspace_message` 1.0.1 and `workspace_search` 1.0.0 as 1.1.0, in
/// Agent versions normalized before #622 part 2 too. 1.1.0 only adds inputs
/// (Image Descriptions, and a selected Thread Attachment as an image query),
/// so earlier calls behave the same; without it a pinned 1.0.1 could not post
/// an image, since every posted image needs a description. This is an owner
/// decision (2026-11-13) that departs, for these two tools only, from #640's
/// rule that a pinned tool does not change. `workspace_wait` 1.0.0 binds as
/// 1.1.0 on the same grounds: 1.1.0 only adds the optional `on_trigger` and a
/// longer maximum wait (#1011, lead's call recorded in PR #1014).
/// `human_request` 1.0.0 binds as 1.1.0 for the same reason: 1.1.0 only adds
/// the optional person Participant, so an earlier call behaves the same.
/// `workspace_read` keeps its pins: its versions decide whether an Agent can
/// select a Thread Attachment at all. The Skill tools move to the set that
/// selects a pinned Skill by `skill_id` alone (#1844): every earlier call is
/// still accepted, and only the digests leave the model's results.
fn upgraded(node: &str, mut bindings: Vec<NormalizedBinding>) -> Vec<NormalizedBinding> {
	for item in &mut bindings {
		let target = &mut item.binding.target;
		if target.registry_deployment == node
			&& matches!(
				(target.id.as_str(), target.version.as_str()),
				("aidash.workspace_message", "1.0.1")
					| ("aidash.workspace_search", "1.0.0")
					| ("aidash.workspace_wait", "1.0.0")
					| ("aidash.human_request", "1.0.0")
			) {
			target.version = "1.1.0".into();
		}
		if target.registry_deployment == node
			&& matches!(
				(target.id.as_str(), target.version.as_str()),
				("aidash.task_create" | "aidash.task_delegate", "1.2.0")
					| ("aidash.subnode_task", "1.3.0")
					// The Duty tools' 1.2.0 names the saved Topology kind that
					// Playbooks replaced (#1497), so it resolves to today's (#1518).
					| ("aidash.duty_create" | "aidash.duty_update", "1.2.0")
			) {
			target.version =
				QualifiedRef::builtin(node, target.id.trim_start_matches("aidash.")).version;
		}
	}
	let outcome = QualifiedRef::builtin(node, "task_outcome");
	if !bindings.iter().any(|item| item.binding.target == outcome)
		&& let Some(index) = bindings.iter().position(|item| {
			item.origin == BindingOrigin::Required
				&& item.binding.target.registry_deployment == node
				&& item.binding.target.id == "aidash.human_request"
		}) {
		bindings.insert(
			index + 1,
			NormalizedBinding {
				binding: Binding::tool(outcome),
				origin: BindingOrigin::Required,
			},
		);
	}
	bindings
}

/// The exposure tool that `target` names, at the version that selects a
/// capability by `alias` without requiring a digest (#1856). Used only for
/// new admissions; immutable snapshot validation preserves saved pins.
pub fn current_exposure_tool(node: &str, mut target: QualifiedRef) -> QualifiedRef {
	if target.registry_deployment == node
		&& matches!(
			(target.id.as_str(), target.version.as_str()),
			(
				"aidash.capability_search" | "aidash.skill_asset_read",
				"1.0.0"
			) | (
				"aidash.capability_describe" | "aidash.capability_load",
				"1.0.0" | "1.1.0"
			)
		) {
		target.version =
			QualifiedRef::builtin(node, target.id.trim_start_matches("aidash.")).version;
	}
	target
}

/// Moves the exposure tools an Agent `config` binds on `node` to the versions a
/// new admission accepts, and returns the positions of the bindings it moved.
/// Definitions stored before those versions, such as a published package or a
/// generation template, are otherwise refused each time they are used (#2506).
pub fn repin_exposure_tools(node: &str, config: &mut Value) -> Vec<usize> {
	let mut moved = Vec::new();
	let Some(bindings) = config.get_mut("bindings").and_then(Value::as_array_mut) else {
		return moved;
	};
	for (index, binding) in bindings.iter_mut().enumerate() {
		if binding["kind"] != "tool" {
			continue;
		}
		let Ok(saved) = serde_json::from_value::<QualifiedRef>(binding["target"].clone()) else {
			continue;
		};
		let current = current_exposure_tool(node, saved.clone());
		if current != saved {
			binding["target"]["version"] = Value::String(current.version);
			moved.push(index);
		}
	}
	moved
}

/// Exact canonical Registry `Entry` for every version of the built-in exposure
/// tools: before 0138, under ADR 0272, and since `digest` became optional
/// (#1856). Used to verify exact identities and digests without accepting
/// arbitrary operation-name metadata. A new version of one of these tools needs
/// its entry here, or Remote Grants admitted before it stop continuing (#2506).
pub fn canonical_exposure_entry(node: &str, operation: &str, version: &str) -> Option<Entry> {
	let (description, schema) = match (operation, version) {
		("capability_search", "1.0.0" | "1.1.0") => (
			if version == "1.0.0" {
				"Search this agent's Discoverable capabilities (tools and Skills) by keywords; an empty query lists all. Results give each alias, kind, summary, digest and whether it is loaded. Continue with next_cursor when truncated."
			} else {
				"Search this agent's Discoverable capabilities (tools and Skills) by keywords; an empty query lists all. Results give each alias, kind, summary and whether it is loaded. Continue with next_cursor when truncated."
			},
			serde_json::json!({
				"type": "object",
				"properties": {"query": {"type": "string"}, "cursor": {"type": "string"}},
				"additionalProperties": false
			}),
		),
		("skill_asset_read", "1.0.0" | "1.1.0") => {
			let (description, required) = if version == "1.0.0" {
				(
					"Read a file packaged with a Skill by its capability alias, digest and relative path. Continue from next_offset when present. Binary files return metadata only.",
					serde_json::json!(["alias", "digest", "path"]),
				)
			} else {
				(
					"Read a file packaged with a Skill by its capability alias and relative path. Continue from next_offset when present. Binary files return metadata only.",
					serde_json::json!(["alias", "path"]),
				)
			};
			(
				description,
				serde_json::json!({
					"type": "object",
					"required": required,
					"properties": {
						"alias": {"type": "string"},
						"digest": {"type": "string"},
						"path": {"type": "string"},
						"offset": {"type": "integer", "minimum": 0},
						"max_chars": {"type": "integer", "minimum": 1}
					},
					"additionalProperties": false
				}),
			)
		}
		("capability_describe", "1.0.0") => (
			"Describe one Discoverable capability by alias: its exact identity and digest, the full tool definition or Skill file inventory, and the bytes it uses of its exposure budget.",
			serde_json::json!({
				"type": "object",
				"required": ["alias"],
				"properties": {"alias": {"type": "string"}},
				"additionalProperties": false
			}),
		),
		("capability_describe", "1.1.0") => (
			"Describe one Discoverable capability by alias: its exact identity and digest, the full tool definition or Skill file inventory, and its measured byte size.",
			serde_json::json!({
				"type": "object",
				"required": ["alias"],
				"properties": {"alias": {"type": "string"}},
				"additionalProperties": false
			}),
		),
		("capability_describe", "1.2.0") => (
			"Describe one Discoverable capability by alias: its exact identity, the full tool definition or Skill file inventory, and its measured byte size.",
			serde_json::json!({
				"type": "object",
				"required": ["alias"],
				"properties": {"alias": {"type": "string"}},
				"additionalProperties": false
			}),
		),
		("capability_load", "1.0.0") => (
			"Load a Discoverable capability by alias and digest. A loaded tool can be called and loaded Skill instructions appear from the next request. Loading never evicts anything; when the budget is exceeded, unload a capability first.",
			serde_json::json!({
				"type": "object",
				"required": ["alias", "digest"],
				"properties": {"alias": {"type": "string"}, "digest": {"type": "string"}},
				"additionalProperties": false
			}),
		),
		("capability_load", "1.1.0") => (
			"Load a Discoverable capability by alias and digest. A loaded tool can be called and loaded Skill instructions appear from the next request.",
			serde_json::json!({
				"type": "object",
				"required": ["alias", "digest"],
				"properties": {"alias": {"type": "string"}, "digest": {"type": "string"}},
				"additionalProperties": false
			}),
		),
		("capability_load", "1.2.0") => (
			"Load a Discoverable capability by alias. A loaded tool can be called and loaded Skill instructions appear from the next request.",
			serde_json::json!({
				"type": "object",
				"required": ["alias"],
				"properties": {"alias": {"type": "string"}, "digest": {"type": "string"}},
				"additionalProperties": false
			}),
		),
		("capability_unload", "1.0.0") => (
			"Unload a loaded or eager capability by alias to free its exposure budget from the next request. Mandatory capabilities cannot be unloaded.",
			serde_json::json!({
				"type": "object",
				"required": ["alias"],
				"properties": {"alias": {"type": "string"}},
				"additionalProperties": false
			}),
		),
		_ => return None,
	};
	let descriptor = crate::tool::providers::ToolDescriptor {
		registry_deployment: node.into(),
		provider: if operation == SKILL_ASSET_READ {
			"core.skills@1"
		} else {
			"core.exposure@1"
		}
		.into(),
		operation: operation.into(),
		default_alias: operation.into(),
		tier: crate::tool::providers::ToolTier::Builtin,
		narrow: Narrowing::default(),
		transport: None,
		lifecycle: None,
	};
	Some(Entry {
		binding_normalization: None,
		installation: None,
		id: format!("aidash.{operation}"),
		version: version.into(),
		kind: "tool".into(),
		name: BTreeMap::from([("en".into(), operation.into())]),
		description: BTreeMap::from([("en".into(), description.into())]),
		capabilities: vec![operation.into()],
		tags: vec!["system".into()],
		languages: vec![],
		schema,
		config: serde_json::to_value(descriptor).expect("canonical exposure descriptor serializes"),
	})
}

/// Exact canonical Registry `Entry` for the retired pre-0138 built-in
/// `aidash.capability_unload@1.0.0` tool on `node` (ADR 0272).
pub fn canonical_retired_capability_unload(node: &str) -> Entry {
	canonical_exposure_entry(node, "capability_unload", "1.0.0")
		.expect("canonical capability_unload@1.0.0 entry is defined")
}

/// Exact canonical `ToolContract` digest of the retired pre-0138 built-in
/// `aidash.capability_unload@1.0.0` tool on `node` (ADR 0272), matching
/// `ToolDescriptor::declared_contract()` (which stamps `ToolIdentity::Descriptor`).
pub fn retired_capability_unload_contract_digest(node: &str) -> String {
	// Load and unload shared the same behavior before 0138. A Run pinned
	// the descriptor, including its Deployment and version (not a Builtin ID).
	crate::tool::providers::core_descriptor(node, "capability_load")
		.expect("capability_load descriptor is declared")
		.declared_contract(QualifiedRef {
			registry_deployment: node.into(),
			id: "aidash.capability_unload".into(),
			version: "1.0.0".into(),
		})
		.expect("historical exposure contract")
		.digest()
		.expect("canonical capability_unload contract digest serializes")
}

/// Whether `entry` is the exact canonical retired built-in
/// `aidash.capability_unload@1.0.0` tool (ADR 0272). Historical
/// `BindingSnapshot` records from before migration 0138 may still hold it;
/// closure verification, dispatch, exposure, and authorization skip only this
/// exact trusted builtin, never arbitrary peer operation-name metadata.
pub fn is_retired_capability_unload(entry: &Entry) -> bool {
	if entry.kind != "tool" || entry.id != "aidash.capability_unload" || entry.version != "1.0.0" {
		return false;
	}
	let Some(node) = entry
		.config
		.get("registry_deployment")
		.and_then(Value::as_str)
	else {
		return false;
	};
	crate::nodes::DeploymentId::parse(node).is_ok()
		&& *entry == canonical_retired_capability_unload(node)
}

/// [`is_retired_capability_unload`] plus exact canonical digest verification.
pub fn is_retired_capability_unload_pinned(entry: &Entry, recorded_digest: &str) -> bool {
	is_retired_capability_unload(entry)
		&& serde_json::to_value(entry)
			.is_ok_and(|value| crate::registry::rules::digest(&value) == recorded_digest)
}

/// Canonical view of a serialized Registry `Entry` for idempotency replay and
/// immutability checks across server-owned `binding_normalization` migrations
/// (ADR 0272). Strips only the read-only server-derived `binding_normalization`
/// and fields retired by migration 0138 (deferred budget keys and explicit
/// `aidash.capability_unload` bindings, normalizing an empty `bindings` array)
/// on Agents while preserving every other caller-authored field verbatim.
/// Used only when comparing against an already-stored matching `(tenant,
/// principal, key)` or `(tenant, id, version)` record; new admissions remain
/// strictly validated.
pub fn canonical_registration_value(value: &Value) -> Value {
	let mut canonical = value.clone();
	if let Some(obj) = canonical.as_object_mut()
		&& obj.get("kind").and_then(Value::as_str) == Some("agent")
	{
		obj.remove("binding_normalization");
		if let Some(config) = obj.get_mut("config").and_then(Value::as_object_mut) {
			if let Some(exposure) = config.get_mut("exposure").and_then(Value::as_object_mut)
				&& exposure.get("version").and_then(Value::as_str) == Some("deferred@1")
			{
				for retired in ["metadata_bytes", "schema_bytes", "skill_bytes"] {
					exposure.remove(retired);
				}
			}
			if let Some(bindings) = config.get_mut("bindings").and_then(Value::as_array_mut) {
				bindings.retain(|binding| {
					binding
						.get("target")
						.and_then(|target| target.get("id"))
						.and_then(Value::as_str)
						!= Some("aidash.capability_unload")
				});
				if bindings.is_empty() {
					config.remove("bindings");
				}
			}
		}
	}
	canonical
}

/// Applies the exact JSON rewrite of PostgreSQL migration
/// `registry/0138_retire_exposure_budgets_and_unload` to a serialized Agent
/// `Entry`: strips the three retired deferred budget keys and any explicit
/// `aidash.capability_unload` binding, and clears `binding_normalization` when
/// `config` changed or when the saved normalization still pinned retired
/// `aidash.capability_unload`.
pub(crate) fn retire_exposure_budgets_0138_value(entry: &Value) -> Value {
	let mut rewritten = entry.clone();
	let Some(obj) = rewritten.as_object_mut() else {
		return rewritten;
	};
	if obj.get("kind").and_then(Value::as_str) != Some("agent") {
		return rewritten;
	}
	let Some(config) = obj.get_mut("config").and_then(Value::as_object_mut) else {
		return rewritten;
	};
	if let Some(exposure) = config.get_mut("exposure").and_then(Value::as_object_mut)
		&& exposure.get("version").and_then(Value::as_str) == Some("deferred@1")
	{
		for retired in ["metadata_bytes", "schema_bytes", "skill_bytes"] {
			exposure.remove(retired);
		}
	}
	if let Some(bindings) = config.get_mut("bindings").and_then(Value::as_array_mut) {
		bindings.retain(|binding| {
			binding
				.get("target")
				.and_then(|target| target.get("id"))
				.and_then(Value::as_str)
				!= Some("aidash.capability_unload")
		});
	}
	let has_retired_norm = rewritten
		.get("binding_normalization")
		.and_then(|norm| norm.get("bindings"))
		.and_then(Value::as_array)
		.is_some_and(|bindings| {
			bindings.iter().any(|item| {
				item.get("binding")
					.and_then(|binding| binding.get("target"))
					.and_then(|target| target.get("id"))
					.and_then(Value::as_str)
					== Some("aidash.capability_unload")
			})
		});
	if (rewritten != *entry || has_retired_norm)
		&& let Some(obj) = rewritten.as_object_mut()
	{
		obj.remove("binding_normalization");
	}
	rewritten
}

/// Whether `current` is the exact result of migration 0138 rewriting `saved`
/// (with `binding_normalization` either cleared by 0138 or copied back from
/// `saved` by `authorization::execution::guard::check_binding`). Any other
/// difference in `current` returns `false`, preserving tamper detection.
pub fn is_migrated_0138_agent(current: &Entry, saved: &Entry) -> bool {
	if current.kind != "agent" || saved.kind != "agent" || current == saved {
		return false;
	}
	if current.binding_normalization.is_some()
		&& current.binding_normalization != saved.binding_normalization
	{
		return false;
	}
	let (Ok(saved_val), Ok(mut current_val)) =
		(serde_json::to_value(saved), serde_json::to_value(current))
	else {
		return false;
	};
	let expected = retire_exposure_budgets_0138_value(&saved_val);
	if expected == saved_val {
		return false;
	}
	if let Some(obj) = current_val.as_object_mut() {
		obj.remove("binding_normalization");
	}
	current_val == expected
}

fn attachment_selection_tool(identity: &QualifiedRef, narrow: &Narrowing, node: &str) -> bool {
	identity.registry_deployment == node
		&& (identity.id == "aidash.workspace_read"
			&& matches!(identity.version.as_str(), "1.0.1" | "1.1.0" | "1.2.0")
			|| identity.id == "aidash.thread_read")
		&& [("kind", "attachment"), ("representation", "model_input")]
			.iter()
			.all(|(key, value)| {
				narrow
					.scope
					.get(*key)
					.is_none_or(|values| values.contains(*value))
			})
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct QualifiedRef {
	pub registry_deployment: String,
	pub id: String,
	#[serde(default = "super::latest_version")]
	pub version: String,
}
/// The immutable revisions published before Working Area file access was retired.
pub fn pre_scratch_tool_version(operation: &str) -> Option<&'static str> {
	match operation {
		"workspace_read" | "workspace_search" | "workspace_message" => Some("1.1.0"),
		"file_read" | "file_search" | "attachment_copy" => Some("1.0.1"),
		"thread_read" | "thread_search" | "thread_message" => Some("1.0.0"),
		_ => None,
	}
}

impl QualifiedRef {
	pub fn validate(&self) -> Result<()> {
		DeploymentId::parse(&self.registry_deployment)?;
		if self.id.is_empty()
			|| self.id.len() > 100
			|| !self
				.id
				.bytes()
				.all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
			|| !self
				.id
				.as_bytes()
				.first()
				.is_some_and(u8::is_ascii_alphanumeric)
			|| semver::Version::parse(&self.version).is_err()
		{
			return Err(Error::Invalid(
				"A Binding target requires a qualified registry_deployment, an id of 1 to 100 ASCII letters, digits, dots, underscores or hyphens starting with a letter or digit, and an exact semantic version".into(),
			));
		}
		Ok(())
	}
	pub fn local(&self) -> EntityRef {
		EntityRef {
			id: self.id.clone(),
			version: self.version.clone(),
		}
	}
	pub fn builtin(node: &str, operation: &str) -> Self {
		Self {
			registry_deployment: node.into(),
			id: format!("aidash.{operation}"),
			// Task Goals (#1020) and Task Models (#1155) each changed the task
			// tools; the versions before both are kept as legacy entries.
			// Conductor Requests (ADR 0240) added `resolves` to topology_apply
			// and task_plan_apply and a required reason to task_plan_reject.
			version: match operation {
				// Fold Verification (ADR 0271) and Duty Seats (ADR 0266) add to the schemas
				// embedded by the two plan tools.
				"topology_check" | "task_plan_apply" => "1.6.0",
				"topology_apply" => "1.5.0",
				"subnode_task" => "1.4.0",
				"workspace_read" | "task_create" | "task_delegate" | "file_read"
				| "duty_create" | "duty_update" | "agent_discover" | "goal_propose" => "1.3.0",
				"workspace_search"
				| "workspace_message"
				| "thread_read"
				| "file_search"
				| "work_return"
				| "queue_enqueue"
				| "capability_describe"
				| "capability_load" => "1.2.0",
				"workspace_observe" | "thread_observe" | "thread_search" | "thread_message"
				| "attachment_copy" | "task_assign" | "workspace_wait" | "human_request"
				| "capability_search" | "skill_asset_read" | "work_handoff" | "pass"
				| "playbook_read" | "task_plan_reject" => "1.1.0",
				_ => "1.0.0",
			}
			.into(),
		}
	}
	pub fn resource_id(&self) -> String {
		format!(
			"{}/tools/{}@{}",
			self.registry_deployment, self.id, self.version
		)
	}
}

/// No effect, replay, approval or disclosure field is accepted here. Concurrency
/// safety may only be lowered; a claim above the provider's is rejected.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct Narrowing {
	/// Provider-owned tools take immutable Binding parameters, never model arguments.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub provider_tool: Option<crate::tool::provider_tools::Parameters>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub decision: Option<crate::decision::Restrictions>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub allowed_hosts: Option<BTreeSet<String>>,
	#[serde(skip_serializing_if = "BTreeMap::is_empty")]
	pub scope: BTreeMap<String, BTreeSet<String>>,
	#[serde(skip_serializing_if = "BTreeMap::is_empty")]
	pub limits: BTreeMap<String, u64>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub concurrency: Option<crate::tool::Concurrency>,
}
impl Narrowing {
	pub fn intersect(&self, other: &Self) -> Result<Self> {
		let allowed_hosts = match (&self.allowed_hosts, &other.allowed_hosts) {
			(Some(a), Some(b)) => Some(a.intersection(b).cloned().collect()),
			(Some(a), None) | (None, Some(a)) => Some(a.clone()),
			(None, None) => None,
		};
		let mut scope = self.scope.clone();
		for (field, values) in &other.scope {
			scope
				.entry(field.clone())
				.and_modify(|current| *current = current.intersection(values).cloned().collect())
				.or_insert_with(|| values.clone());
		}
		let mut limits = self.limits.clone();
		for (field, ceiling) in &other.limits {
			limits
				.entry(field.clone())
				.and_modify(|value| *value = (*value).min(*ceiling))
				.or_insert(*ceiling);
		}
		let result = Self {
			provider_tool: match (&self.provider_tool, &other.provider_tool) {
				(Some(a), Some(b)) if a != b => {
					return Err(Error::Invalid(
						"conflicting pinned Provider tool parameters".into(),
					));
				}
				(a, b) => a.clone().or_else(|| b.clone()),
			},
			decision: match (&self.decision, &other.decision) {
				(Some(a), Some(b)) => Some(crate::decision::Restrictions {
					threshold: if a.threshold.value() <= b.threshold.value() {
						a.threshold
					} else {
						b.threshold
					},
					preserve_recent: a.preserve_recent.max(b.preserve_recent),
					forbid_apply: a.forbid_apply || b.forbid_apply,
					max_calls_per_run: match (a.max_calls_per_run, b.max_calls_per_run) {
						(Some(a), Some(b)) => Some(a.min(b)),
						(a, b) => a.or(b),
					},
				}),
				(Some(a), None) | (None, Some(a)) => Some(a.clone()),
				(None, None) => None,
			},
			allowed_hosts,
			scope,
			limits,
			concurrency: match (self.concurrency, other.concurrency) {
				(Some(a), Some(b)) => Some(a.min(b)),
				(a, b) => a.or(b),
			},
		};
		if result
			.allowed_hosts
			.as_ref()
			.is_some_and(BTreeSet::is_empty)
			|| result.scope.values().any(BTreeSet::is_empty)
			|| result.limits.values().any(|limit| *limit == 0)
		{
			return Err(Error::Invalid(
				"capability restrictions have an empty intersection".into(),
			));
		}
		Ok(result)
	}
	pub fn apply(&self, input: &mut Value) -> Result<()> {
		if !input.is_object() {
			return Err(Error::Invalid("tool input must be an object".into()));
		}
		if let Some(hosts) = &self.allowed_hosts {
			let url = input
				.get("url")
				.and_then(Value::as_str)
				.and_then(|url| url::Url::parse(url).ok())
				.ok_or_else(|| Error::Invalid("restricted tool requires a URL".into()))?;
			if !url.host_str().is_some_and(|host| hosts.contains(host)) {
				return Err(Error::Invalid(
					"tool URL exceeds Binding host restrictions".into(),
				));
			}
		}
		for (field, permitted) in &self.scope {
			let value = if field.starts_with('/') {
				input.pointer(field)
			} else {
				input.get(field)
			};
			if !value
				.and_then(Value::as_str)
				.is_some_and(|value| permitted.contains(value))
			{
				return Err(Error::Invalid(format!(
					"tool argument {field} exceeds Binding scope"
				)));
			}
		}
		let object = input.as_object_mut().expect("validated object");
		for (field, ceiling) in &self.limits {
			match object.get(field) {
				Some(value) if value.as_u64().is_some_and(|value| value <= *ceiling) => {}
				None => {
					object.insert(field.clone(), Value::from(*ceiling));
				}
				_ => {
					return Err(Error::Invalid(format!(
						"tool argument {field} exceeds Binding limit"
					)));
				}
			}
		}
		Ok(())
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum BindingKind {
	Tool,
	Bundle,
	Skill,
	Memory,
	Source,
	Decider,
	ExternalService,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Binding {
	pub kind: BindingKind,
	pub target: QualifiedRef,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub alias: Option<String>,
	#[serde(default)]
	pub narrow: Narrowing,
	/// An empty member list binds the entire bundle. IDs are unique within a bundle.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub members: Vec<String>,
	/// Only valid for Tools, bundles and Skills under the `deferred@1` policy.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub exposure: Option<BindingExposure>,
}
impl Binding {
	pub fn tool(target: QualifiedRef) -> Self {
		Self {
			kind: BindingKind::Tool,
			target,
			alias: None,
			narrow: Narrowing::default(),
			members: vec![],
			exposure: None,
		}
	}
	pub fn validate(&self) -> Result<()> {
		self.target.validate()?;
		if self.narrow.provider_tool.is_some()
			&& !matches!(self.kind, BindingKind::Tool | BindingKind::Bundle)
		{
			return Err(Error::Invalid(
				"Provider tool parameters require a Tool or Bundle Binding".into(),
			));
		}
		if self.kind == BindingKind::Decider {
			if self.narrow.allowed_hosts.is_some()
				|| !self.narrow.scope.is_empty()
				|| !self.narrow.limits.is_empty()
				|| self
					.narrow
					.decision
					.as_ref()
					.is_some_and(|r| r.threshold.value() > 0.5 || r.preserve_recent < 6)
			{
				return Err(Error::Invalid(
					"invalid Decider Binding restrictions".into(),
				));
			}
		} else if self.narrow.decision.is_some() {
			return Err(Error::Invalid(
				"decision restrictions require a Decider Binding".into(),
			));
		}
		// Only Tool and Bundle Bindings bind Tools whose concurrency can be lowered.
		if self.narrow.concurrency.is_some()
			&& !matches!(self.kind, BindingKind::Tool | BindingKind::Bundle)
		{
			return Err(Error::Invalid(
				"concurrency restrictions require a Tool or Bundle Binding".into(),
			));
		}
		if let Some(alias) = &self.alias {
			validate_alias(alias)?;
		}
		if self.kind != BindingKind::Tool && self.alias.is_some()
			|| self.kind != BindingKind::Bundle && !self.members.is_empty()
			|| self.members.len() > MAX_BINDINGS
			|| self.members.iter().collect::<BTreeSet<_>>().len() != self.members.len()
		{
			return Err(Error::Invalid(format!(
				"Only Tool Bindings accept an alias. Only Bundle Bindings accept members, with at most {MAX_BINDINGS} unique names"
			)));
		}
		self.narrow.intersect(&Narrowing::default())?;
		Ok(())
	}
}
pub fn validate_alias(alias: &str) -> Result<()> {
	if alias.is_empty()
		|| alias.len() > 64
		|| !alias
			.bytes()
			.all(|c| c.is_ascii_alphanumeric() || b"_-".contains(&c))
	{
		return Err(Error::Invalid(
			"tool alias must contain 1..64 ASCII letters, digits, '_' or '-'".into(),
		));
	}
	Ok(())
}

/// Only the registration resolver creates provenance; it is absent from writable Bindings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum BindingOrigin {
	Required,
	Default,
	Explicit,
	SkillSupport,
	Companion,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NormalizedBinding {
	pub binding: Binding,
	pub origin: BindingOrigin,
}
impl NormalizedBinding {
	/// Tools whose own Binding sets an `exposure`. Such a Binding is the documented
	/// per-member override of a bundle, so bundle expansion skips that member instead
	/// of producing a second, conflicting Binding for the same exact capability.
	pub fn member_overrides(bindings: &[Self]) -> BTreeSet<QualifiedRef> {
		bindings
			.iter()
			.filter(|n| n.binding.kind == BindingKind::Tool && n.binding.exposure.is_some())
			.map(|n| n.binding.target.clone())
			.collect()
	}
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BundleConfig {
	pub members: Vec<QualifiedRef>,
}
impl BundleConfig {
	pub fn validate(&self) -> Result<()> {
		if self.members.is_empty()
			|| self.members.len() > MAX_BINDINGS
			|| self
				.members
				.iter()
				.map(|member| &member.id)
				.collect::<BTreeSet<_>>()
				.len() != self.members.len()
		{
			return Err(Error::Invalid(
				"bundle requires 1..128 members with unique IDs".into(),
			));
		}
		for member in &self.members {
			member.validate()?;
		}
		Ok(())
	}
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ResolvedBinding {
	pub identity: QualifiedRef,
	pub definition: Entry,
	pub digest: String,
	pub origin: BindingOrigin,
	pub alias: Option<String>,
	pub narrow: Narrowing,
	pub installation: Option<Projection>,
	pub provider_contract_digest: Option<String>,
	pub provider_implementation: Option<String>,
	pub excluded_reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BindingSnapshot {
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub task_model: Option<crate::TaskModel>,
	pub schema_version: u8,
	pub agent: QualifiedRef,
	/// Admission placement determines which implicit defaults must remain excluded.
	pub remote: bool,
	pub bindings: Vec<ResolvedBinding>,
	pub definitions: Vec<ResolvedDefinition>,
	/// The Skills of each Agent Plugin copy the Agent definition takes in, in its order.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub agent_plugins: Vec<crate::agent_plugin::PinnedAgentPlugin>,
}

/// Why a Workbench test does not offer a Schedule tool (#557).
pub const WORKBENCH_SCHEDULE_EXCLUSION: &str = "Schedules are not offered in Workbench tests";

impl BindingSnapshot {
	/// The model a child Task inherits, including the configured effort of a fixed model.
	pub fn inherited_model(&self) -> Result<crate::TaskModel> {
		self.inherited_model_with_effort(None)
	}

	/// Apply a child's explicit effort before checking which levels a Task permits.
	pub fn inherited_model_with_effort(
		&self,
		effort: Option<crate::model::ReasoningEffort>,
	) -> Result<crate::TaskModel> {
		let mut selection = match &self.task_model {
			Some(selection) => selection.clone(),
			None => {
				let definition = self
					.model_definition()
					.ok_or_else(|| Error::Invalid("snapshot lacks model".into()))?;
				crate::TaskModel {
					model: definition.identity.local(),
					reasoning_effort: serde_json::from_value(
						definition.definition.config["reasoning_effort"].clone(),
					)?,
				}
			}
		};
		selection.reasoning_effort = effort.or(selection.reasoning_effort);
		selection.validate()?;
		Ok(selection)
	}

	fn model_definition(&self) -> Option<&ResolvedDefinition> {
		let agent = self.definitions.iter().find(|d| d.identity == self.agent)?;
		let model = match &self.task_model {
			Some(selected) => selected.model.clone(),
			None => serde_json::from_value(agent.definition.config.get("model")?.clone()).ok()?,
		};
		self.definitions.iter().find(|d| {
			d.definition.kind == "model"
				&& d.identity.registry_deployment == self.agent.registry_deployment
				&& d.identity.local() == model
		})
	}

	/// The Bindings a Workbench test offers. A sandboxed test cannot register a
	/// real Schedule, and the four Schedule tools would take about a quarter of
	/// the default test token limit, so the test excludes them (#557). Both the
	/// admission and each step apply this, so their snapshots stay equal.
	pub fn for_workbench_test(mut self) -> Self {
		for binding in &mut self.bindings {
			if binding.excluded_reason.is_none()
				&& binding.definition.kind == "tool"
				&& binding
					.definition
					.config
					.get("provider")
					.and_then(Value::as_str)
					== Some("core.duties@1")
			{
				binding.excluded_reason = Some(WORKBENCH_SCHEDULE_EXCLUSION.into());
				// An excluded tool carries no Provider implementation.
				binding.provider_implementation = None;
			}
		}
		self
	}

	/// Whether the admitted, pinned Tools can select a Thread Attachment for model input.
	pub fn supports_thread_attachment_selection(&self) -> bool {
		self.bindings.iter().any(|binding| {
			binding.excluded_reason.is_none()
				&& binding.definition.kind == "tool"
				&& attachment_selection_tool(
					&binding.identity,
					&binding.narrow,
					&self.agent.registry_deployment,
				)
		})
	}
	/// Whether the Agent's pinned model can be given a page image now (ADR
	/// 0053): it declares image input and holds a current media route for the
	/// PNG a viewed page is delivered as.
	pub fn model_reads_page_images(&self) -> bool {
		self.model().is_some_and(|model| {
			model.modalities.iter().any(|modality| modality == "image")
				&& model.has_current_media_route(["image/png"])
		})
	}
	/// The Run's model, as the snapshot admitted it: its Task Model when one
	/// was selected, else the Agent's pinned model.
	pub fn model(&self) -> Option<crate::model::ModelConfig> {
		self.model_definition().and_then(|model| {
			crate::model::ModelConfig::from_stored(model.definition.config.clone()).ok()
		})
	}
	/// The most bytes one `file_read` call or search page of this Run returns
	/// (#1168 decision 9), from its pinned model's window.
	pub fn read_bytes(&self) -> usize {
		crate::capabilities::files::window_read_bytes(
			self.model().map(|model| model.context_window),
		)
	}
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ResolvedDefinition {
	pub identity: QualifiedRef,
	pub definition: Entry,
	pub digest: String,
}
impl ResolvedDefinition {
	pub fn new(identity: QualifiedRef, definition: Entry) -> Result<Self> {
		let digest = super::rules::digest(&serde_json::to_value(&definition)?);
		let result = Self {
			identity,
			definition,
			digest,
		};
		result.validate()?;
		Ok(result)
	}
	pub fn validate(&self) -> Result<()> {
		self.identity.validate()?;
		if self.identity.id != self.definition.id
			|| self.identity.version != self.definition.version
			|| self.digest != super::rules::digest(&serde_json::to_value(&self.definition)?)
		{
			return Err(Error::Invalid(
				"pinned definition identity or digest changed".into(),
			));
		}
		Ok(())
	}
}
impl BindingSnapshot {
	/// Reconstruct an exact Decider from the retained admission closure.
	pub fn decider(&self, hook: crate::decision::Hook) -> Result<crate::decision::BoundDecider> {
		self.bound_decider(hook)?
			.map(|(bound, _)| bound)
			.ok_or_else(|| Error::Invalid("Run has no Decider for this hook".into()))
	}
	/// The Decider bound for `hook` with its pinned definition, or `None` when
	/// the Run has none for it.
	pub fn bound_decider(
		&self,
		hook: crate::decision::Hook,
	) -> Result<Option<(crate::decision::BoundDecider, super::Entry)>> {
		self.validate()?;
		let mut found = None;
		for binding in self
			.bindings
			.iter()
			.filter(|b| b.definition.kind == "decider")
		{
			let config: crate::decision::DeciderConfig =
				serde_json::from_value(binding.definition.config.clone())?;
			if config.hook != hook {
				continue;
			}
			let pin = crate::decision::DeciderPin {
				identity: binding.identity.clone(),
				definition_digest: binding.digest.clone(),
				configuration_digest: config.digest()?,
				provider_implementation: binding.provider_implementation.clone().ok_or_else(
					|| {
						Error::Invalid(
							"Decider snapshot lacks a Node Provider implementation".into(),
						)
					},
				)?,
			};
			pin.check(&binding.definition)?;
			let bound = crate::decision::BoundDecider {
				pin,
				config,
				restrictions: binding.narrow.decision.clone().unwrap_or_default(),
			};
			if found.replace((bound, binding.definition.clone())).is_some() {
				return Err(Error::Invalid("duplicate retained Decider hook".into()));
			}
		}
		Ok(found)
	}
	pub fn validate(&self) -> Result<()> {
		self.agent.validate()?;
		if self.schema_version != BINDING_SCHEMA
			|| self.bindings.len() > MAX_BINDINGS
			|| self.definitions.len() > MAX_BINDINGS
			|| serde_json::to_vec(self)?.len() > 3_000_000
		{
			return Err(Error::Invalid(
				"invalid or oversized Run Binding snapshot".into(),
			));
		}
		let mut definitions = BTreeMap::new();
		for definition in &self.definitions {
			definition.validate()?;
			if definitions
				.insert(&definition.identity, definition)
				.is_some()
			{
				return Err(Error::Invalid(
					"duplicate qualified snapshot definition".into(),
				));
			}
		}
		for definition in &self.definitions {
			for (reference, kind) in self.references(definition)? {
				// An unavailable optional tool has no snapshot
				// definition or dispatch. All retained edges must match their type.
				if definition.identity == self.agent
					&& builtin_agents::optional_tool(&self.agent, &reference)
					&& !definitions.contains_key(&reference)
				{
					continue;
				}
				if definitions
					.get(&reference)
					.is_none_or(|target| !reference_kind_matches(&kind, &target.definition.kind))
				{
					return Err(Error::Invalid(
						"snapshot lacks a typed exact dependency".into(),
					));
				}
			}
		}
		let agent_definition = definitions
			.get(&self.agent)
			.ok_or_else(|| Error::Invalid("snapshot lacks its Agent definition".into()))?;
		if agent_definition.definition.kind != "agent" {
			return Err(Error::Invalid("snapshot root is not an Agent".into()));
		}
		let config: AgentBindings =
			AgentBindings::from_stored(agent_definition.definition.config.clone())?;
		config.validate()?;
		self.validate_closure(&config, &definitions)?;
		// An Agent cannot bind an Agent on another Node; work for one is handed
		// over with a Remote Grant instead.
		for definition in &self.definitions {
			if self
				.references(definition)?
				.into_iter()
				.any(|(reference, kind)| {
					kind == "agent"
						&& reference.registry_deployment != definition.identity.registry_deployment
				}) {
				return Err(Error::Invalid(
					"snapshot binds an Agent on another Node".into(),
				));
			}
		}
		if config.instructions.trim().is_empty()
			&& !config
				.bindings
				.iter()
				.any(|b| b.kind == BindingKind::Skill && b.exposure == Some(BindingExposure::Eager))
		{
			return Err(Error::Invalid(
				"Agent requires instructions or an eager Skill Binding".into(),
			));
		}
		let policy = config.exposure_policy()?;
		if let Some(task_model) = &self.task_model {
			task_model.validate()?;
			if config.model.is_some() {
				return Err(Error::Invalid(
					"fixed-model snapshot contains a Task Model".into(),
				));
			}
		}
		let model = config
			.model
			.as_ref()
			.or_else(|| self.task_model.as_ref().map(|selection| &selection.model))
			.map(|reference| QualifiedRef {
				registry_deployment: self.agent.registry_deployment.clone(),
				id: reference.id.clone(),
				version: reference.version.clone(),
			});
		if let Some(model) = &model
			&& definitions
				.get(model)
				.is_none_or(|entry| entry.definition.kind != "model")
		{
			return Err(Error::Invalid(
				"snapshot lacks its exact model definition".into(),
			));
		}
		let mut aliases = BTreeSet::new();
		for binding in &self.bindings {
			binding.identity.validate()?;
			if binding.identity.id != binding.definition.id
				|| binding.identity.version != binding.definition.version
				|| binding.digest
					!= super::rules::digest(&serde_json::to_value(&binding.definition)?)
				|| binding.installation != binding.definition.installation
				|| definitions.get(&binding.identity).is_none_or(|definition| {
					definition.definition != binding.definition
						|| definition.digest != binding.digest
				}) {
				return Err(Error::Invalid(
					"Run Binding definition identity or digest changed".into(),
				));
			}
			if binding.definition.kind == "tool" {
				if let Some(tool) = binding.definition.config["provider"]
					.as_str()
					.and_then(crate::tool::provider_tools::declaration)
				{
					tool.validate(binding.narrow.provider_tool.as_ref().ok_or_else(|| {
						Error::Invalid("Provider tool snapshot lacks pinned parameters".into())
					})?)?;
					if let Some(model) = &model {
						let model_config: crate::model::ModelConfig =
							crate::model::ModelConfig::from_stored(
								definitions[model].definition.config.clone(),
							)?;
						tool.eligible(&model_config)?;
					}
				} else if binding.narrow.provider_tool.is_some() {
					return Err(Error::Invalid(
						"Provider tool parameters require a Provider tool".into(),
					));
				}
				if binding.alias.is_none()
					|| binding
						.provider_contract_digest
						.as_deref()
						.is_none_or(str::is_empty)
					|| binding.excluded_reason.is_none()
						&& binding
							.provider_implementation
							.as_deref()
							.is_none_or(str::is_empty)
				{
					return Err(Error::Invalid(
						"Tool snapshot lacks alias or Provider evidence".into(),
					));
				}
			} else if binding.definition.kind == "decider" {
				if binding.alias.is_some()
					|| binding.excluded_reason.is_some()
					|| binding.provider_contract_digest.is_none()
					|| binding.provider_implementation.is_none()
				{
					return Err(Error::Invalid(
						"Decider snapshot lacks exact Provider evidence".into(),
					));
				}
			} else if binding.alias.is_some()
				|| binding.provider_contract_digest.is_some()
				|| binding.provider_implementation.is_some()
				|| binding.excluded_reason.is_some()
			{
				return Err(Error::Invalid(
					"context Bindings cannot declare Tool dispatch fields".into(),
				));
			}
			let receiving_conductor_tool = self.remote
				&& self.agent.id == crate::tool::conductor::ID
				&& binding
					.identity
					.id
					.strip_prefix("aidash.")
					.and_then(crate::tool::conductor::remote_exclusion)
					.is_some();
			if binding.excluded_reason.is_some()
				&& binding.origin != BindingOrigin::Default
				&& !receiving_conductor_tool
			{
				return Err(Error::Invalid(
					"only implicit defaults may be excluded".into(),
				));
			}
			if let Some(alias) = &binding.alias {
				validate_alias(alias)?;
				if binding.excluded_reason.is_none() && !aliases.insert(alias) {
					return Err(Error::Invalid(format!(
						"duplicate resolved tool alias: {alias}"
					)));
				}
			}
		}
		for operation in policy.required_tools() {
			// An Agent normalized before #1008 binds the Workspace tool the
			// Thread tool replaces.
			let names = std::iter::once(operation)
				.chain(crate::tool::thread_tools::former(operation))
				.collect::<Vec<_>>();
			if !self.bindings.iter().any(|binding| {
				names.iter().any(|name| {
					let identity = QualifiedRef::builtin(&self.agent.registry_deployment, name);
					(binding.identity == identity
						|| (matches!(*name, "workspace_read" | "thread_read")
							&& binding.identity.registry_deployment
								== identity.registry_deployment
							&& binding.identity.id == identity.id
							&& matches!(
								binding.identity.version.as_str(),
								"1.0.0" | "1.0.1" | "1.1.0"
							)) || (matches!(*name, "capability_describe" | "capability_load")
						&& binding.identity.registry_deployment == identity.registry_deployment
						&& binding.identity.id == identity.id
						&& matches!(binding.identity.version.as_str(), "1.0.0" | "1.1.0"))
						|| (*name == "capability_search"
							&& binding.identity.registry_deployment
								== identity.registry_deployment
							&& binding.identity.id == identity.id
							&& binding.identity.version == "1.0.0")
						|| (*name == "human_request"
							&& binding.identity
								== QualifiedRef {
									version: crate::tool::conductor::LOST_CALL_HUMAN_REQUEST.into(),
									..identity
								})) && binding.alias.as_deref() == Some(*name)
				}) && binding.origin == BindingOrigin::Required
					&& binding.excluded_reason.is_none()
			}) {
				return Err(Error::Invalid(format!(
					"snapshot lacks required operation: {operation}"
				)));
			}
		}
		Ok(())
	}
}

#[cfg(test)]
pub(crate) mod tests;
