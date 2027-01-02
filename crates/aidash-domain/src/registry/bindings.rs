//! Immutable capability references, supported restrictions and Run resolution records.
use super::{EntityRef, Entry, Projection};
use crate::{
	Error, Result,
	exposure::{BindingExposure, ExposurePin, ExposurePolicy},
	ids::WorkspaceId,
	tool::BuiltinTool,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

pub const BINDING_SCHEMA: u8 = 1;
pub mod builtin_agents;
pub mod builtin_skills;
mod snapshot;
pub const MAX_BINDINGS: usize = 128;
/// Maximum Tool Parallelism for a Run.
pub const MAX_TOOL_PARALLELISM: u8 = 64;
/// Every participant can read and contribute, request help from a person,
/// submit a candidate, and retire. Dispatch still checks the Run kind.
pub const REQUIRED_TOOLS: &[&str] = &[
	BuiltinTool::MessageRead.name(),
	BuiltinTool::MessagePost.name(),
	BuiltinTool::ParticipantList.name(),
	BuiltinTool::PeerWait.name(),
	BuiltinTool::HumanRequest.name(),
	BuiltinTool::Retire.name(),
	BuiltinTool::CandidateSubmit.name(),
	BuiltinTool::RecoveryDetails.name(),
];
pub const DEFAULT_TOOLS: &[&str] = &[
	BuiltinTool::MessageSearch.name(),
	BuiltinTool::TaskWait.name(),
	BuiltinTool::WorkClaim.name(),
	BuiltinTool::WorkClaimRenew.name(),
	BuiltinTool::WorkClaimRelease.name(),
	BuiltinTool::HelpRequest.name(),
	BuiltinTool::AgentDiscover.name(),
	BuiltinTool::SpecialistCreate.name(),
	BuiltinTool::ArtifactPublish.name(),
	BuiltinTool::GoalPropose.name(),
	BuiltinTool::ConnectionRequest.name(),
	BuiltinTool::MemoryLookup.name(),
	BuiltinTool::PluginCheck.name(),
	BuiltinTool::DutyCreate.name(),
	BuiltinTool::DutyList.name(),
	BuiltinTool::DutyUpdate.name(),
	BuiltinTool::FileSearch.name(),
	BuiltinTool::FileImport.name(),
	BuiltinTool::FileRead.name(),
	BuiltinTool::SkillAssetRead.name(),
];
pub const SKILL_TOOLS: &[&str] = &["skill_list", "skill_load", "skill_read"];
/// Required under `deferred@1` only, with canonical aliases.
pub const EXPOSURE_TOOLS: &[&str] = &[
	BuiltinTool::CapabilitySearch.name(),
	BuiltinTool::CapabilityDescribe.name(),
	BuiltinTool::CapabilityLoad.name(),
];
/// Replaces `SKILL_TOOLS` in the `deferred@1` default set.
pub const SKILL_ASSET_READ: &str = BuiltinTool::SkillAssetRead.name();

/// References resolve only inside the Workspace that owns the definition.
pub fn definition_references(entry: &Entry) -> Result<Vec<(QualifiedRef, String)>> {
	let mut result = vec![];
	match entry.kind.as_str() {
		"agent" => {
			let config = AgentBindings::from_stored(entry.config.clone())?;
			for item in entry.checked_bindings(&config)? {
				result.push((item.binding.target, item.binding.kind.as_str().into()));
			}
			if let Some(model) = config.model {
				result.push((QualifiedRef::from(model), "model".into()));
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
			if let Some(lifecycle) = descriptor.lifecycle {
				result.extend(
					[lifecycle.poll, lifecycle.cancel]
						.into_iter()
						.map(|r| (r, "tool".into())),
				);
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
	/// means `structured@5` and is not serialized, like `projection_version`.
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
	pub fn from_stored(value: Value) -> Result<Self> {
		Ok(serde_json::from_value(value)?)
	}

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
		if self.remove_default.iter().any(|name| {
			!defaults.contains(&name.as_str()) && !builtin_skills::IDS.contains(&name.as_str())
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
			if !targets.insert(&binding.target) {
				return Err(Error::Invalid(format!(
					"duplicate Binding target {}@{}",
					binding.target.id, binding.target.version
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
	pub fn normalize(&self) -> Result<Vec<NormalizedBinding>> {
		self.validate()?;
		let mut result = Vec::new();
		let has_skills = self.bindings.iter().any(|b| b.kind == BindingKind::Skill);
		let policy = self.exposure_policy()?;
		let required_tools = policy.required_tools();
		let support = policy.skill_support_tools();
		for operation in required_tools.iter().chain(&policy.default_tools()) {
			let required = required_tools.contains(operation);
			if !required && self.remove_default.iter().any(|name| name == *operation) {
				continue;
			}
			let target = QualifiedRef::builtin(operation);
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
				} else if has_skills && support.contains(operation) {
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
		if result.len() > MAX_BINDINGS {
			return Err(Error::Invalid(
				"expanded Bindings exceed 128 entries".into(),
			));
		}
		Ok(result)
	}
}

/// The exact dependencies computed at registration, checked again on recovery.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AgentNormalization {
	pub schema_version: u8,
	pub bindings: Vec<NormalizedBinding>,
}

impl Entry {
	pub fn normalize_agent(&mut self) -> Result<()> {
		if self.kind != "agent" {
			if self.binding_normalization.is_some() {
				return Err(Error::Invalid(
					"normalization is only valid for Agents".into(),
				));
			}
			return Ok(());
		}
		let config: AgentBindings = serde_json::from_value(self.config.clone())?;
		self.binding_normalization = Some(AgentNormalization {
			schema_version: BINDING_SCHEMA,
			bindings: config.normalize()?,
		});
		Ok(())
	}
	pub fn normalized_bindings(&self) -> Result<Vec<NormalizedBinding>> {
		self.checked_bindings(&AgentBindings::from_stored(self.config.clone())?)
	}

	fn checked_bindings(&self, config: &AgentBindings) -> Result<Vec<NormalizedBinding>> {
		if self.kind != "agent" {
			return Err(Error::Invalid("expected an Agent definition".into()));
		}
		let bindings = config.normalize()?;
		if let Some(saved) = &self.binding_normalization
			&& (saved.schema_version != BINDING_SCHEMA || saved.bindings != bindings)
		{
			return Err(Error::Invalid(
				"Agent normalization differs from its immutable definition".into(),
			));
		}
		Ok(bindings)
	}
}

/// An exact dependency in the enclosing Workspace. Unlike a selection,
/// the version is mandatory and cannot float to the latest release.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct QualifiedRef {
	pub id: String,
	pub version: String,
}

impl From<EntityRef> for QualifiedRef {
	fn from(reference: EntityRef) -> Self {
		Self {
			id: reference.id,
			version: reference.version,
		}
	}
}

impl QualifiedRef {
	pub fn validate(&self) -> Result<()> {
		if !super::rules::valid_identifier(&self.id)
			|| semver::Version::parse(&self.version).is_err()
		{
			return Err(Error::Invalid(
				"A Binding target needs a valid Registry id and an exact semantic version".into(),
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
	pub fn builtin(operation: &str) -> Self {
		Self {
			id: format!("aidash.{operation}"),
			version: match operation {
				"file_read" | "agent_discover" | "goal_propose" | "duty_create" | "duty_update" => {
					"1.3.0"
				}
				"file_search" | "capability_describe" | "capability_load" => "1.2.0",
				"shell" | "code_interpreter" | "apply_patch" | "human_request"
				| "capability_search" | "skill_asset_read" => "1.1.0",
				_ => "1.0.0",
			}
			.into(),
		}
	}
}

/// A binding can narrow inputs and lower concurrency. The provider owns
/// the effect and disclosure rules.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct Narrowing {
	/// Provider-owned tools take immutable Binding parameters, never model arguments.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub provider_tool: Option<crate::tool::provider_tools::Parameters>,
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
}

impl BindingKind {
	pub const fn as_str(self) -> &'static str {
		match self {
			Self::Tool => "tool",
			Self::Bundle => "bundle",
			Self::Skill => "skill",
		}
	}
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
	pub workspace_id: WorkspaceId,
	pub schema_version: u8,
	pub agent: QualifiedRef,
	pub bindings: Vec<ResolvedBinding>,
	pub definitions: Vec<ResolvedDefinition>,
	/// The Skills of each Agent Plugin copy the Agent definition takes in, in its order.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub agent_plugins: Vec<crate::agent_plugin::PinnedAgentPlugin>,
}

impl BindingSnapshot {
	fn model_definition(&self) -> Option<&ResolvedDefinition> {
		let agent = self.definitions.iter().find(|d| d.identity == self.agent)?;
		let model: EntityRef =
			serde_json::from_value(agent.definition.config.get("model")?.clone()).ok()?;
		self.definitions
			.iter()
			.find(|d| d.definition.kind == "model" && d.identity.local() == model)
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
	/// The model admitted with this Agent version.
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
			if !super::rules::registry_kind(&definition.definition.kind)
				|| definition
					.definition
					.installation
					.as_ref()
					.is_some_and(|installation| installation.workspace_id != self.workspace_id)
			{
				return Err(Error::Invalid(
					"unsupported or foreign Workspace definition".into(),
				));
			}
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
			for (reference, kind) in definition_references(&definition.definition)? {
				// An unavailable optional tool has no snapshot
				// definition or dispatch. All retained edges must match their type.
				if definition.identity == self.agent
					&& kind == "tool"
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
		let policy = config.exposure_policy()?;
		let model = config.model.map(QualifiedRef::from);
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
			} else if binding.alias.is_some()
				|| binding.provider_contract_digest.is_some()
				|| binding.provider_implementation.is_some()
				|| binding.excluded_reason.is_some()
			{
				return Err(Error::Invalid(
					"Skill Bindings cannot declare Tool dispatch fields".into(),
				));
			}
			if binding.excluded_reason.is_some() && binding.origin != BindingOrigin::Default {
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
			let identity = QualifiedRef::builtin(operation);
			if !self.bindings.iter().any(|binding| {
				binding.identity == identity
					&& binding.alias.as_deref() == Some(operation)
					&& binding.origin == BindingOrigin::Required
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
