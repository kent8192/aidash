//! Deferred capability exposure: the Exposure policy, the catalog of
//! Discoverable capabilities, per-request selection with a deterministic
//! three-tier 16 KiB unloaded index, and the durable Load state. Everything
//! here is pure and deterministic; ties are broken by alias.
use crate::tool::KnowledgeRefusal;
use crate::{
	Error, Result,
	agent_plugin::{PluginName, PluginTools, ServerName},
	capabilities::skills::SkillMetadata,
	context::estimated_tokens,
	provider::ToolSpec,
	registry::{
		Entry, Localized, SkillFile,
		bindings::{
			AgentBindings, BindingKind, BindingSnapshot, BundleConfig, DEFAULT_TOOLS,
			EXPOSURE_TOOLS, QualifiedRef, REQUIRED_TOOLS, SKILL_ASSET_READ, SKILL_TOOLS,
		},
		rules,
	},
	tool::providers::ToolDescriptor,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

/// Maximum JSON-escaped UTF-8 bytes for the unloaded capability index (ADR 0272).
pub const INDEX_BYTES: usize = 16_384;
/// Results returned by one `capability_search` page.
pub const SEARCH_PAGE_SIZE: usize = 16;
const SUMMARY_CHARS: usize = 160;
const SKILL_STEM_CHARS: usize = 40;
const INDEX_HEADER: &str = "Discoverable capabilities that are not loaded. Use capability_search to find capabilities and capability_load to load one before use:\n";

/// Versioned policy for deferred capability exposure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "version", deny_unknown_fields, from = "PolicyFields")]
pub enum ExposurePolicy {
	#[serde(rename = "deferred@1")]
	Deferred,
}
/// Serde accepts any field beside the tag of an internally tagged unit
/// variant; an empty struct variant rejects them.
#[derive(Deserialize, JsonSchema)]
#[schemars(rename = "ExposurePolicy")]
#[serde(tag = "version", deny_unknown_fields)]
enum PolicyFields {
	#[serde(rename = "deferred@1")]
	Deferred {},
}
impl From<PolicyFields> for ExposurePolicy {
	fn from(fields: PolicyFields) -> Self {
		match fields {
			PolicyFields::Deferred {} => Self::Deferred,
		}
	}
}

/// Stored definitions may still carry a retired `legacy@1` pin in their JSON.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ExposurePin {
	Active(ExposurePolicy),
	Retired(RetiredExposure),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "version", deny_unknown_fields)]
pub enum RetiredExposure {
	#[serde(rename = "legacy@1")]
	Legacy {},
}

impl std::fmt::Display for RetiredExposure {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str("legacy@1")
	}
}

impl ExposurePolicy {
	pub const fn latest() -> Self {
		Self::Deferred
	}

	/// The exposure policy of the exact Agent definition admitted with a Run.
	pub fn of_snapshot(snapshot: &BindingSnapshot) -> Result<Self> {
		let agent = snapshot
			.definitions
			.iter()
			.find(|definition| definition.identity == snapshot.agent)
			.ok_or_else(|| Error::Invalid("snapshot lacks its Agent definition".into()))?;
		AgentBindings::from_stored(agent.definition.config.clone())?.exposure_policy()
	}

	pub fn validate(&self) -> Result<()> {
		Ok(())
	}
	pub fn is_deferred(&self) -> bool {
		matches!(self, Self::Deferred)
	}
	/// Canonical, non-removable operations normalized with origin `Required`.
	pub fn required_tools(&self) -> Vec<&'static str> {
		let mut tools = REQUIRED_TOOLS.to_vec();
		tools.extend_from_slice(EXPOSURE_TOOLS);
		tools
	}
	/// Implicit defaults that `remove_default` may name.
	pub fn default_tools(&self) -> Vec<&'static str> {
		DEFAULT_TOOLS.to_vec()
	}

	/// Defaults that bound Skills require and that receive origin `SkillSupport`.
	pub fn skill_support_tools(&self) -> &'static [&'static str] {
		&[SKILL_ASSET_READ]
	}
	/// Builtins bound under this policy must work under it. `deferred@1` makes
	/// Skill instructions resident only through the Exposure set and reads
	/// packaged files with `skill_asset_read`; the retired Skill readers return
	/// instructions directly, bypassing load state.
	pub fn admit_tool(&self, descriptor: &ToolDescriptor) -> Result<()> {
		if descriptor.transport.is_some() {
			return Ok(());
		}
		let operation = descriptor.operation.as_str();
		if SKILL_TOOLS.contains(&operation) {
			return Err(Error::Invalid(format!(
				"{operation} cannot be bound under deferred@1; Skills load with capability_load and read files with skill_asset_read"
			)));
		}
		Ok(())
	}
}

/// Per-Binding exposure under `deferred@1`. Absent means Deferred.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum BindingExposure {
	Eager,
	Deferred,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityKind {
	Tool,
	Skill,
}
impl CapabilityKind {
	pub fn as_str(self) -> &'static str {
		match self {
			Self::Tool => "tool",
			Self::Skill => "skill",
		}
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SkillOriginKind {
	Registry,
	Attachment,
	Root,
}
impl SkillOriginKind {
	pub fn as_str(self) -> &'static str {
		match self {
			Self::Registry => "registry",
			Self::Attachment => "attachment",
			Self::Root => "root",
		}
	}
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum CapabilityIdentity {
	Registry(QualifiedRef),
	DirectSkill {
		skill_id: Uuid,
		origin: String,
	},
	/// A tool of a remote MCP server that the Run pinned from an Agent Plugin.
	AgentPluginTool {
		plugin: PluginName,
		server: ServerName,
		tool: String,
	},
}
impl std::fmt::Display for CapabilityIdentity {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		match self {
			Self::Registry(reference) => write!(
				f,
				"{}/{}@{}",
				reference.registry_deployment, reference.id, reference.version
			),
			Self::DirectSkill { skill_id, origin } => write!(f, "{origin}#{skill_id}"),
			Self::AgentPluginTool {
				plugin,
				server,
				tool,
			} => write!(f, "agent-plugin:{plugin}/{server}/{tool}"),
		}
	}
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Capability {
	pub alias: String,
	pub kind: CapabilityKind,
	pub identity: CapabilityIdentity,
	pub digest: String,
	pub name: String,
	pub description: String,
	pub bundle: Option<String>,
	/// Lifecycle companions (shell_poll/cancel…), exposed with the parent.
	pub companions: Vec<String>,
	/// Request bytes of each companion, parallel to `companions`. Companions
	/// shared by several parents are charged once per request.
	pub companion_bytes: Vec<usize>,
	/// Tool: request bytes of its definition (+companions), as sent inside the
	/// provider's function wrapper; Skill: escaped resident block length.
	pub definition_bytes: usize,
	/// Tool: the exact ToolSpec; Skill: {name, description, origin, license, files}.
	pub detail: Value,
	pub mandatory: bool,
	pub eager: bool,
}

/// A Skill mounted directly (attachment or root) rather than bound from the Registry.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DirectSkill {
	pub metadata: SkillMetadata,
	pub origin: SkillOriginKind,
	/// JSON-escaped byte length (without quotes) of the SKILL.md body, the
	/// text that becomes resident inside the request instructions.
	pub body_bytes: usize,
	/// `{path, digest, size}` per packaged file.
	pub files: Vec<Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Loaded {
	pub alias: String,
	pub kind: CapabilityKind,
	pub identity: CapabilityIdentity,
	pub digest: String,
	pub step: i32,
}

/// Durable Exposure set changes of one Run, in load order.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct ExposureState {
	pub loaded: Vec<Loaded>,
	/// Load results of the current model response, in call order. Every call of
	/// a response is checked against the Exposure set its request advertised;
	/// these take effect with the next inference.
	#[serde(skip_serializing_if = "Vec::is_empty")]
	pub pending: Vec<ExposureUpdate>,
	/// How this Run delivers Loads to the model, fixed once when the Run first
	/// builds a request (ADR 0188). Absent means head rebuild.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub delivery: Option<ExposureDelivery>,
	/// The Request Head's exposure content of an in-history Run: what the
	/// instructions and the top-level tools carry until the next rewrite.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub head: Option<HeadSnapshot>,
	/// Capabilities whose definition became visible in an Exposure Entry since
	/// the last head rewrite.
	#[serde(skip_serializing_if = "Vec::is_empty")]
	pub appended: Vec<Appended>,
	/// Counts head rewrites. An Exposure Entry belongs to one head and leaves
	/// the Context Projection when the head changes.
	#[serde(skip_serializing_if = "is_zero")]
	pub head_generation: u32,
	/// The provider refused Exposure Entries, so the Run rebuilds its head
	/// for the rest of its life (ADR 0188).
	#[serde(skip_serializing_if = "std::ops::Not::not")]
	pub fallback: bool,
}
#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct ExposureStateCompat {
	loaded: Vec<Loaded>,
	/// Retired in ADR 0272; tolerated on decode of pre-0138 persisted Runs.
	unloaded_eager: BTreeSet<String>,
	pending: Vec<PendingUpdateCompat>,
	delivery: Option<ExposureDelivery>,
	head: Option<HeadSnapshot>,
	appended: Vec<Appended>,
	head_generation: u32,
	fallback: bool,
}
#[derive(Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum PendingUpdateCompat {
	Load(Loaded),
	/// Retired in ADR 0272; dropped when resuming a pre-0138 persisted Run.
	Unload {
		#[allow(dead_code)]
		alias: String,
	},
}
impl<'de> Deserialize<'de> for ExposureState {
	fn deserialize<D: serde::Deserializer<'de>>(
		deserializer: D,
	) -> std::result::Result<Self, D::Error> {
		let compat = ExposureStateCompat::deserialize(deserializer)?;
		let had_unloaded_eager = !compat.unloaded_eager.is_empty();
		let mut state = Self {
			loaded: compat.loaded,
			pending: compat
				.pending
				.into_iter()
				.filter_map(|update| match update {
					PendingUpdateCompat::Load(loaded) => Some(ExposureUpdate::Load(loaded)),
					PendingUpdateCompat::Unload { .. } => None,
				})
				.collect(),
			delivery: compat.delivery,
			head: compat.head,
			appended: compat.appended,
			head_generation: compat.head_generation,
			fallback: compat.fallback,
		};
		// When a pre-0138 Run had withdrawn an Eager binding, dropping
		// `unloaded_eager` restores it; rewrite the head once on in-history
		// routes so the model receives the restored binding cleanly.
		if had_unloaded_eager && state.in_history() && state.head.is_some() {
			state.rewrite_head();
		}
		Ok(state)
	}
}
fn is_zero(value: &u32) -> bool {
	*value == 0
}
impl ExposureState {
	pub fn is_empty(&self) -> bool {
		self.loaded.is_empty()
			&& self.pending.is_empty()
			&& self.delivery.is_none()
			&& self.head.is_none()
			&& self.appended.is_empty()
			&& self.head_generation == 0
			&& !self.fallback
	}
	/// Idempotent: loading a present alias with the same digest is a no-op.
	pub fn apply(&mut self, update: &ExposureUpdate) {
		match update {
			ExposureUpdate::Load(loaded) => {
				if let Some(index) = self.loaded.iter().position(|l| l.alias == loaded.alias) {
					let present = &self.loaded[index];
					if present.digest == loaded.digest && present.identity == loaded.identity {
						return;
					}
					// A changed capability replaces its stale load record.
					self.loaded.remove(index);
				}
				self.loaded.push(loaded.clone());
				// An in-history Run shows a loaded definition once: where it
				// was not already visible, the next Exposure Entry carries it.
				if self.in_history()
					&& self.head.is_some()
					&& !self.is_visible(&loaded.alias, &loaded.digest)
				{
					self.appended.push(Appended {
						alias: loaded.alias.clone(),
						kind: loaded.kind,
						digest: loaded.digest.clone(),
					});
				}
			}
		}
	}
	/// Evict up to `count` oldest dynamically loaded capabilities (FIFO) during
	/// emergency overflow recovery, keeping Mandatory and Eager bindings intact
	/// (ADR 0272). Rewrites the head on in-history routes and advances
	/// `head_generation` on head-rebuild routes too so cache probes record an
	/// authorized HeadRebase rather than a prefix violation.
	pub fn evict_loaded(&mut self, count: usize) -> usize {
		let dropped = count.min(self.loaded.len());
		if dropped == 0 {
			return 0;
		}
		self.loaded.drain(..dropped);
		if self.in_history() {
			self.rewrite_head();
		} else {
			self.head_generation = self.head_generation.saturating_add(1);
		}
		dropped
	}
	/// Apply a persisted `"exposure_update"` value from a saved session or
	/// conversation, tolerating retired pre-0138 `{"unload":{"alias":...}}`
	/// receipts (ADR 0272) while still rejecting unknown variants or malformed data.
	pub fn apply_stored_update(&mut self, value: serde_json::Value) -> Result<()> {
		match serde_json::from_value::<PendingUpdateCompat>(value)? {
			PendingUpdateCompat::Load(loaded) => self.apply(&ExposureUpdate::Load(loaded)),
			PendingUpdateCompat::Unload { alias } => {
				self.loaded.retain(|item| item.alias != alias);
			}
		}
		Ok(())
	}
	/// Record a Load result of the current response for the next request.
	pub fn stage(&mut self, update: ExposureUpdate) {
		self.pending.push(update);
	}
	/// Apply staged updates in call order: the Exposure set of the next request.
	pub fn activate(&mut self) {
		for update in std::mem::take(&mut self.pending) {
			self.apply(&update);
		}
	}
	/// The state the next request will advertise, including staged updates.
	/// Discovery and Load decide against it, so calls later in a response
	/// observe earlier Load results without exposing them.
	pub fn effective(&self) -> Self {
		let mut next = self.clone();
		next.activate();
		next
	}
}

/// Serialized into tool output `"exposure_update"`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum ExposureUpdate {
	Load(Loaded),
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ExposureUsage {
	pub metadata_bytes: usize,
	pub schema_bytes: usize,
	pub skill_bytes: usize,
	/// `(alias, digest)` of every exposed capability, by alias.
	pub exposed: Vec<(String, String)>,
	/// How the Run delivered Loads; absent for head rebuild.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub delivery: Option<ExposureDelivery>,
	/// The Run fell back from Exposure Entries to head rebuild (ADR 0188).
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub fallback: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Selection {
	/// Exposed tool aliases, including lifecycle companions.
	pub tools: BTreeSet<String>,
	/// Resident Skill aliases: eager first, then loaded in load order.
	pub skills: Vec<String>,
	pub index: String,
	pub index_omitted: usize,
	pub usage: ExposureUsage,
}
impl Selection {
	/// Narrow the selection to the tool definitions a request actually sent,
	/// such as a run-message catch-up request; its usage then measures those.
	pub fn restrict_tools(&mut self, sent: &[ToolSpec]) -> Result<()> {
		let names = sent
			.iter()
			.map(|spec| spec.name.as_str())
			.collect::<BTreeSet<_>>();
		self.tools.retain(|alias| names.contains(alias.as_str()));
		self.usage.schema_bytes = sent.iter().map(tool_bytes).sum::<Result<usize>>()?;
		let skills = &self.skills;
		self.usage
			.exposed
			.retain(|(alias, _)| names.contains(alias.as_str()) || skills.contains(alias));
		Ok(())
	}
}

/// Every Discoverable capability of a Run, sorted by alias. `specs` are the
/// tool specifications exactly as dispatch advertises them, keyed by alias.
/// `plugin_tools` is what the Run pinned from its Agent Plugins; admission-time
/// callers have no Run yet and pass `None`.
pub fn catalog(
	snapshot: &BindingSnapshot,
	specs: &BTreeMap<String, ToolSpec>,
	direct: &[DirectSkill],
	plugin_tools: Option<&PluginTools>,
) -> Result<Vec<Capability>> {
	let agent = snapshot
		.definitions
		.iter()
		.find(|definition| definition.identity == snapshot.agent)
		.ok_or_else(|| Error::Invalid("snapshot lacks its Agent definition".into()))?;
	let config: AgentBindings = AgentBindings::from_stored(agent.definition.config.clone())?;
	let definitions = snapshot
		.definitions
		.iter()
		.map(|definition| (&definition.identity, &definition.definition))
		.collect::<BTreeMap<_, _>>();
	// Bundle provenance and eagerness of every Tool reached through a bundle.
	let mut bundled = BTreeMap::<QualifiedRef, (String, bool)>::new();
	let mut explicit = BTreeMap::<&QualifiedRef, BindingExposure>::new();
	for binding in &config.bindings {
		let eager = binding.exposure == Some(BindingExposure::Eager);
		match binding.kind {
			BindingKind::Bundle => {
				let mut members = Vec::new();
				expand_bundle(
					&definitions,
					&binding.target,
					&binding.members,
					&mut BTreeSet::new(),
					&mut members,
				)?;
				for member in members {
					bundled
						.entry(member)
						.or_insert_with(|| (binding.target.id.clone(), false))
						.1 |= eager;
				}
			}
			BindingKind::Tool | BindingKind::Skill => {
				if let Some(exposure) = binding.exposure {
					explicit.insert(&binding.target, exposure);
				}
			}
			_ => {}
		}
	}
	let tools = snapshot
		.bindings
		.iter()
		.filter(|binding| {
			binding.excluded_reason.is_none()
				&& binding.definition.kind == "tool"
				&& !crate::registry::bindings::is_retired_capability_unload(&binding.definition)
				&& !config.excludes_memory_tool(&snapshot.agent, &binding.identity.id)
		})
		.filter_map(|binding| {
			let alias = binding.alias.as_ref()?;
			specs.contains_key(alias).then_some((binding, alias))
		})
		.collect::<Vec<_>>();
	let aliases = tools
		.iter()
		.map(|(binding, alias)| (&binding.identity, *alias))
		.collect::<BTreeMap<_, _>>();
	let mut companions = BTreeMap::<&String, Vec<String>>::new();
	let mut folded = BTreeSet::new();
	// Mandatory support is identified by the bound operation, not its alias:
	// `skill_asset_read` may be explicitly bound under a custom alias.
	let mandatory_operations = REQUIRED_TOOLS
		.iter()
		.chain(EXPOSURE_TOOLS)
		.chain(&[SKILL_ASSET_READ])
		.copied()
		.collect::<BTreeSet<_>>();
	let eager_memory_lookup = crate::memory::l0::uses_builtin_memory_l0(snapshot);
	let mut mandatory = BTreeSet::new();
	let mut preinstalled = BTreeSet::new();
	for (binding, alias) in &tools {
		let descriptor: ToolDescriptor = serde_json::from_value(binding.definition.config.clone())?;
		if descriptor.is_preinstalled() {
			preinstalled.insert(*alias);
		}
		if mandatory_operations.contains(descriptor.operation.as_str()) {
			mandatory.insert(*alias);
		} else if eager_memory_lookup
			&& crate::tool::preinstalled::MemoryGroup::operation(&descriptor.operation)
				== Some(crate::tool::preinstalled::MemoryGroup::Lookup)
		{
			// Under deferred@1, expose Memory Lookup as Mandatory whenever L0 is enabled (ADR 0241).
			mandatory.insert(*alias);
		}
		if let Some(lifecycle) = descriptor.lifecycle {
			let mut found = [lifecycle.poll, lifecycle.cancel]
				.iter()
				.filter_map(|companion| aliases.get(companion).map(|alias| (*alias).clone()))
				.collect::<Vec<_>>();
			found.sort();
			folded.extend(found.iter().cloned());
			companions.insert(*alias, found);
		}
	}
	let mut result = Vec::new();
	for (binding, alias) in &tools {
		if folded.contains(*alias) && !companions.contains_key(alias) {
			continue;
		}
		let spec = &specs[*alias];
		let companions = companions.remove(alias).unwrap_or_default();
		let companion_bytes = companions
			.iter()
			.map(|companion| tool_bytes(&specs[companion]))
			.collect::<Result<Vec<_>>>()?;
		let definition_bytes = tool_bytes(spec)? + companion_bytes.iter().sum::<usize>();
		let bundle = bundled.get(&binding.identity);
		result.push(Capability {
			alias: (*alias).clone(),
			kind: CapabilityKind::Tool,
			identity: CapabilityIdentity::Registry(binding.identity.clone()),
			digest: binding.digest.clone(),
			name: localized(&binding.definition.name, &binding.identity.id),
			description: spec.description.clone(),
			bundle: bundle.map(|(id, _)| id.clone()),
			companions,
			companion_bytes,
			definition_bytes,
			detail: serde_json::to_value(spec)?,
			mandatory: mandatory.contains(alias),
			eager: !preinstalled.contains(alias)
				&& match explicit.get(&binding.identity) {
					Some(exposure) => *exposure == BindingExposure::Eager,
					None => bundle.is_some_and(|(_, eager)| *eager),
				},
		});
	}
	for server in plugin_tools.iter().flat_map(|pinned| &pinned.servers) {
		for tool in &server.tools {
			let Some(spec) = specs.get(&tool.alias) else {
				continue;
			};
			result.push(Capability {
				alias: tool.alias.clone(),
				kind: CapabilityKind::Tool,
				identity: CapabilityIdentity::AgentPluginTool {
					plugin: server.plugin.clone(),
					server: server.server.clone(),
					tool: tool.name.clone(),
				},
				digest: tool.schema_digest.clone(),
				name: tool.name.clone(),
				description: spec.description.clone(),
				bundle: None,
				companions: vec![],
				companion_bytes: vec![],
				definition_bytes: tool_bytes(spec)?,
				detail: serde_json::to_value(spec)?,
				mandatory: false,
				eager: tool.eager,
			});
		}
	}
	for binding in snapshot
		.bindings
		.iter()
		.filter(|binding| binding.excluded_reason.is_none() && binding.definition.kind == "skill")
	{
		let identity = CapabilityIdentity::Registry(binding.identity.clone());
		let alias = skill_alias(&binding.identity.id, &identity);
		let body = registry_body(snapshot, &binding.definition, &alias)?;
		let files = rules::skill_files(&binding.definition)?
			.iter()
			.map(file_detail)
			.collect::<Result<Vec<_>>>()?;
		let name = localized(&binding.definition.name, &binding.identity.id);
		let description = localized(&binding.definition.description, "");
		let mut capability = Capability {
			alias,
			kind: CapabilityKind::Skill,
			identity,
			digest: binding.digest.clone(),
			detail: json!({
				"name": name,
				"description": description,
				"origin": SkillOriginKind::Registry,
				"license": binding.definition.config.get("license").cloned().unwrap_or(Value::Null),
				"files": files,
			}),
			name,
			description,
			bundle: None,
			companions: vec![],
			companion_bytes: vec![],
			definition_bytes: 0,
			mandatory: false,
			eager: explicit.get(&binding.identity) == Some(&BindingExposure::Eager),
		};
		capability.definition_bytes = escaped_len(&resident_block(&capability, &body));
		result.push(capability);
	}
	for skill in direct {
		let metadata = &skill.metadata;
		let identity = CapabilityIdentity::DirectSkill {
			skill_id: metadata.skill_id,
			origin: metadata.origin.clone(),
		};
		let mut capability = Capability {
			alias: skill_alias(&metadata.name, &identity),
			kind: CapabilityKind::Skill,
			identity,
			digest: metadata.digest.clone(),
			name: metadata.name.clone(),
			description: metadata.description.clone(),
			bundle: None,
			companions: vec![],
			companion_bytes: vec![],
			definition_bytes: 0,
			detail: json!({
				"name": metadata.name,
				"description": metadata.description,
				"origin": skill.origin,
				"license": metadata.license,
				"files": skill.files,
			}),
			mandatory: false,
			eager: false,
		};
		// JSON escaping is per character, so the block length is additive.
		capability.definition_bytes =
			escaped_len(&resident_block(&capability, "")) + skill.body_bytes;
		result.push(capability);
	}
	result.sort_by(|a, b| a.alias.cmp(&b.alias));
	if let Some(pair) = result
		.windows(2)
		.find(|pair| pair[0].alias == pair[1].alias)
	{
		return Err(Error::Conflict(format!(
			"duplicate capability alias: {}",
			pair[0].alias
		)));
	}
	Ok(result)
}

/// Add trusted intrinsic specifications to a Run's catalog: Subnode and
/// Topology coordination tools and Journal retrieval tools. Callers establish
/// membership or offloading, and tool identity, before supplying these specs.
pub fn include_subnode_intrinsics(
	snapshot: &BindingSnapshot,
	catalog: &mut Vec<Capability>,
	intrinsic: &BTreeMap<String, ToolSpec>,
) -> Result<()> {
	for (name, spec) in intrinsic {
		if !is_intrinsic(name) {
			return Err(Error::Invalid(format!(
				"not an intrinsic coordination or Journal tool: {name}"
			)));
		}
		let detail = serde_json::to_value(spec)?;
		let digest = rules::digest(&detail);
		let definition_bytes = tool_bytes(spec)?;
		if let Some(item) = catalog.iter_mut().find(|item| item.alias == *name) {
			item.mandatory = true;
			item.description = spec.description.clone();
			item.definition_bytes = definition_bytes;
			item.detail = detail;
			item.digest = digest;
			continue;
		}
		catalog.push(Capability {
			alias: name.clone(),
			kind: CapabilityKind::Tool,
			identity: CapabilityIdentity::Registry(QualifiedRef::builtin(
				&snapshot.agent.registry_deployment,
				name,
			)),
			digest,
			name: name.clone(),
			description: spec.description.clone(),
			bundle: None,
			companions: vec![],
			companion_bytes: vec![],
			definition_bytes,
			detail,
			mandatory: true,
			eager: false,
		});
	}
	catalog.sort_by(|a, b| a.alias.cmp(&b.alias));
	Ok(())
}

/// Whether `name` is an intrinsic tool a Run may receive outside its Bindings.
pub fn is_intrinsic(name: &str) -> bool {
	crate::subnodes::COORDINATION_TOOLS.contains(&name)
		|| crate::topology::team::TOOLS.contains(&name)
		|| crate::subnodes::CONDUCTED_TOOLS.contains(&name)
		|| crate::context::journal_query::TOOLS.contains(&name)
}

/// The resident instruction block of a Skill whose body is in the request.
pub fn resident_block(capability: &Capability, body: &str) -> String {
	format!(
		"\nSkill {} ({}; origin {}):\n{body}\n",
		capability.alias,
		capability.identity,
		capability.detail["origin"].as_str().unwrap_or_default(),
	)
}

/// The resident body of a Registry Skill capability, from the pinned snapshot.
pub fn registry_skill_body(snapshot: &BindingSnapshot, capability: &Capability) -> Result<String> {
	let CapabilityIdentity::Registry(reference) = &capability.identity else {
		return Err(Error::Invalid(format!(
			"{} is not a Registry Skill",
			capability.alias
		)));
	};
	let binding = snapshot
		.bindings
		.iter()
		.find(|binding| &binding.identity == reference && binding.definition.kind == "skill")
		.ok_or_else(|| Error::Invalid(format!("snapshot lacks Skill {}", capability.alias)))?;
	registry_body(snapshot, &binding.definition, &capability.alias)
}

/// Skill instructions plus guidance to read packaged files through the bound
/// `skill_asset_read` tool under this capability's alias.
fn registry_body(snapshot: &BindingSnapshot, definition: &Entry, alias: &str) -> Result<String> {
	let mut body = rules::skill_body(definition)?.to_owned();
	let files = rules::skill_files(definition)?;
	if !files.is_empty() {
		let tool = snapshot
			.operation(SKILL_ASSET_READ)
			.ok()
			.and_then(|binding| binding.alias.as_deref())
			.unwrap_or(SKILL_ASSET_READ);
		body.push_str(&format!(
			"\n\nSkill files are available through {tool} with alias {alias}. Read a listed path only when needed:\n"
		));
		for file in files {
			if file.encoding.as_deref() == Some("base64") {
				body.push_str(&format!("- {} (binary; metadata only)\n", file.path));
			} else {
				body.push_str(&format!("- {}\n", file.path));
			}
		}
	}
	Ok(body)
}

/// Tool names, resident Skills and their bytes, counted once each.
#[derive(Debug, Default)]
pub struct ExposureSet {
	pub tools: BTreeSet<String>,
	pub skills: Vec<String>,
	pub schema_bytes: usize,
	pub skill_bytes: usize,
}
impl ExposureSet {
	pub fn add(&mut self, capability: &Capability) {
		match capability.kind {
			CapabilityKind::Tool => {
				if self.tools.insert(capability.alias.clone()) {
					self.schema_bytes += capability.definition_bytes
						- capability.companion_bytes.iter().sum::<usize>();
					for (companion, bytes) in capability
						.companions
						.iter()
						.zip(&capability.companion_bytes)
					{
						if self.tools.insert(companion.clone()) {
							self.schema_bytes += bytes;
						}
					}
				}
			}
			CapabilityKind::Skill => {
				if !self.skills.contains(&capability.alias) {
					self.skills.push(capability.alias.clone());
					self.skill_bytes += capability.definition_bytes;
				}
			}
		}
	}
}

/// The Exposure set and deterministic three-tier index of one request (ADR 0272).
pub fn select(catalog: &[Capability], state: &ExposureState) -> Selection {
	select_with_index_limit(catalog, state, INDEX_BYTES)
}

fn select_with_index_limit(
	catalog: &[Capability],
	state: &ExposureState,
	index_limit: usize,
) -> Selection {
	let mut set = ExposureSet::default();
	for capability in catalog.iter().filter(|c| c.mandatory || c.eager) {
		set.add(capability);
	}
	for loaded in &state.loaded {
		if let Some(capability) = find(catalog, &loaded.alias).filter(|c| current(c, loaded)) {
			set.add(capability);
		}
	}
	let ExposureSet {
		tools,
		skills,
		schema_bytes,
		skill_bytes,
	} = set;
	let mut usage = ExposureUsage {
		schema_bytes,
		skill_bytes,
		..ExposureUsage::default()
	};
	let exposed = |capability: &&Capability| match capability.kind {
		CapabilityKind::Tool => tools.contains(&capability.alias),
		CapabilityKind::Skill => skills.contains(&capability.alias),
	};
	usage.exposed = catalog
		.iter()
		.filter(exposed)
		.map(|c| (c.alias.clone(), c.digest.clone()))
		.collect();
	let hidden = catalog.iter().filter(|c| !exposed(c)).collect::<Vec<_>>();
	let (index, index_omitted) = format_index(&hidden, index_limit);
	usage.metadata_bytes = escaped_len(&index);
	Selection {
		tools,
		skills,
		index,
		index_omitted,
		usage,
	}
}

fn format_index(hidden: &[&Capability], limit: usize) -> (String, usize) {
	if hidden.is_empty() {
		return (String::new(), 0);
	}
	let header_bytes = escaped_len(INDEX_HEADER);
	// Tier 1: full one-line summaries for every hidden tool and Skill.
	let tier1 = hidden
		.iter()
		.map(|capability| {
			format!(
				"{} [{}]: {}\n",
				capability.alias,
				capability.kind.as_str(),
				summary(&capability.description)
			)
		})
		.collect::<Vec<_>>();
	if header_bytes + tier1.iter().map(|line| escaped_len(line)).sum::<usize>() <= limit {
		let mut index = String::from(INDEX_HEADER);
		for line in tier1 {
			index.push_str(&line);
		}
		return (index, 0);
	}
	// Tier 2: preserve Skill trigger descriptions while dropping Tool descriptions.
	let tier2 = hidden
		.iter()
		.map(|capability| match capability.kind {
			CapabilityKind::Skill => format!(
				"{} [skill]: {}\n",
				capability.alias,
				summary(&capability.description)
			),
			CapabilityKind::Tool => format!("{} [tool]\n", capability.alias),
		})
		.collect::<Vec<_>>();
	if header_bytes + tier2.iter().map(|line| escaped_len(line)).sum::<usize>() <= limit {
		let mut index = String::from(INDEX_HEADER);
		for line in tier2 {
			index.push_str(&line);
		}
		return (index, 0);
	}
	// Tier 3: alias-only for all hidden capabilities; truncate only above `limit`.
	let tier3 = hidden
		.iter()
		.map(|capability| format!("{} [{}]\n", capability.alias, capability.kind.as_str()))
		.collect::<Vec<_>>();
	if header_bytes + tier3.iter().map(|line| escaped_len(line)).sum::<usize>() <= limit {
		let mut index = String::from(INDEX_HEADER);
		for line in tier3 {
			index.push_str(&line);
		}
		return (index, 0);
	}
	let mut index = String::from(INDEX_HEADER);
	let mut used = header_bytes;
	for (position, line) in tier3.iter().enumerate() {
		let line_bytes = escaped_len(line);
		let remaining_after = tier3.len() - position - 1;
		let footer_bytes = if remaining_after > 0 {
			escaped_len(&footer(remaining_after))
		} else {
			0
		};
		if used + line_bytes + footer_bytes > limit {
			let omitted = tier3.len() - position;
			index.push_str(&footer(omitted));
			return (index, omitted);
		}
		used += line_bytes;
		index.push_str(line);
	}
	(index, 0)
}

/// Whether the Run's pinned exposure tools require or promise `digest` in
/// responses for `operation` (`capability_search` or `capability_describe`).
/// Snapshots admitted before #1856 pin `capability_load@1.0.0`/`1.1.0` or
/// `skill_asset_read@1.0.0` (which require `digest` in their input schema) or
/// `capability_search@1.0.0` / `capability_describe@1.0.0`/`1.1.0` (whose
/// descriptions promise `digest`).
pub fn snapshot_includes_digest(snapshot: &BindingSnapshot, operation: &str) -> bool {
	let node = snapshot.agent.registry_deployment.as_str();
	let pins = |id: &str, versions: &[&str]| {
		snapshot.bindings.iter().any(|binding| {
			binding.identity.registry_deployment == node
				&& binding.identity.id == id
				&& binding.excluded_reason.is_none()
				&& versions.contains(&binding.identity.version.as_str())
		})
	};
	let loader_needs_digest = pins("aidash.capability_load", &["1.0.0", "1.1.0"])
		|| pins("aidash.skill_asset_read", &["1.0.0"]);
	loader_needs_digest
		|| match operation {
			"capability_search" => pins("aidash.capability_search", &["1.0.0"]),
			"capability_describe" => pins("aidash.capability_describe", &["1.0.0", "1.1.0"]),
			_ => false,
		}
}

/// Scored, paged discovery over the catalog.
pub fn search(
	catalog: &[Capability],
	state: &ExposureState,
	query: &str,
	cursor: Option<&str>,
) -> Result<Value> {
	search_with_digest(catalog, state, query, cursor, false)
}

/// Scored, paged discovery over the catalog, optionally including `digest` for
/// snapshots whose pinned exposure tools still require or describe it.
pub fn search_with_digest(
	catalog: &[Capability],
	state: &ExposureState,
	query: &str,
	cursor: Option<&str>,
	include_digest: bool,
) -> Result<Value> {
	let tokens = query
		.split(|c: char| !c.is_alphanumeric())
		.filter(|token| !token.is_empty())
		.map(str::to_lowercase)
		.collect::<Vec<_>>();
	let mut scored = catalog
		.iter()
		.map(|capability| {
			let fields = [
				(capability.alias.to_lowercase(), 2),
				(capability.name.to_lowercase(), 2),
				(capability.description.to_lowercase(), 1),
				(
					capability
						.bundle
						.as_deref()
						.unwrap_or_default()
						.to_lowercase(),
					1,
				),
			];
			let score = tokens
				.iter()
				.map(|token| {
					fields
						.iter()
						.filter(|(field, _)| field.contains(token.as_str()))
						.map(|(_, weight)| weight)
						.sum::<usize>()
				})
				.sum::<usize>();
			(score, capability)
		})
		.filter(|(score, _)| tokens.is_empty() || *score > 0)
		.collect::<Vec<_>>();
	scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.alias.cmp(&b.1.alias)));
	// Strict model outputs fill an omitted cursor with "": that is the first page.
	let offset = match cursor.filter(|cursor| !cursor.trim().is_empty()) {
		None => 0,
		Some(cursor) => cursor
			.parse::<usize>()
			.ok()
			.filter(|offset| *offset <= scored.len())
			.ok_or_else(|| {
				Error::ToolRefused(KnowledgeRefusal::CapabilitySearchCursorInvalid.boxed())
			})?,
	};
	let end = scored.len().min(offset + SEARCH_PAGE_SIZE);
	let truncated = end < scored.len();
	let results = scored[offset..end]
		.iter()
		.map(|(_, capability)| {
			let mut entry = json!({
				"alias": capability.alias,
				"kind": capability.kind,
				"name": capability.name,
				"description": summary(&capability.description),
				"loaded": is_exposed(capability, state),
			});
			if include_digest {
				entry["digest"] = json!(capability.digest);
			}
			entry
		})
		.collect::<Vec<_>>();
	Ok(json!({
		"results": results,
		"next_cursor": truncated.then(|| end.to_string()),
		"truncated": truncated,
	}))
}

/// Full detail of one capability, including its measured byte size.
pub fn describe(catalog: &[Capability], alias: &str) -> Result<Value> {
	describe_with_digest(catalog, alias, false)
}

/// Full detail of one capability, optionally including `digest` for snapshots
/// whose pinned exposure tools still require or describe it.
pub fn describe_with_digest(
	catalog: &[Capability],
	alias: &str,
	include_digest: bool,
) -> Result<Value> {
	let capability = known(catalog, alias)?;
	let mut response = json!({
		"alias": capability.alias,
		"kind": capability.kind,
		"identity": capability.identity,
		"detail": capability.detail,
		"bytes": capability.definition_bytes,
	});
	if include_digest {
		response["digest"] = json!(capability.digest);
	}
	Ok(response)
}

/// Load a capability into the Exposure set without evicting anything.
pub fn load(
	catalog: &[Capability],
	state: &ExposureState,
	alias: &str,
	expected_digest: Option<&str>,
	step: i32,
) -> Result<Value> {
	let capability = known(catalog, alias)?;
	if expected_digest.is_some_and(|digest| capability.digest != digest) {
		return Err(Error::ToolRefused(
			KnowledgeRefusal::CapabilityChanged.boxed(),
		));
	}
	if is_exposed(capability, state) {
		return Ok(json!({
			"status": "already_loaded",
			"identity": capability.identity,
		}));
	}
	let update = ExposureUpdate::Load(Loaded {
		alias: capability.alias.clone(),
		kind: capability.kind,
		identity: capability.identity.clone(),
		digest: capability.digest.clone(),
		step,
	});
	Ok(json!({
		"status": "loaded",
		"alias": capability.alias,
		"identity": capability.identity,
		"bytes": capability.definition_bytes,
		"exposure_update": update,
	}))
}

fn find<'a>(catalog: &'a [Capability], alias: &str) -> Option<&'a Capability> {
	catalog.iter().find(|capability| capability.alias == alias)
}
fn known<'a>(catalog: &'a [Capability], alias: &str) -> Result<&'a Capability> {
	find(catalog, alias)
		.ok_or_else(|| Error::ToolRefused(KnowledgeRefusal::CapabilityUnknown.boxed()))
}
fn current(capability: &Capability, loaded: &Loaded) -> bool {
	capability.kind == loaded.kind
		&& capability.identity == loaded.identity
		&& capability.digest == loaded.digest
}
fn is_exposed(capability: &Capability, state: &ExposureState) -> bool {
	capability.mandatory
		|| capability.eager
		|| state
			.loaded
			.iter()
			.any(|loaded| loaded.alias == capability.alias && current(capability, loaded))
}

fn expand_bundle(
	definitions: &BTreeMap<&QualifiedRef, &Entry>,
	target: &QualifiedRef,
	selected: &[String],
	ancestry: &mut BTreeSet<QualifiedRef>,
	members: &mut Vec<QualifiedRef>,
) -> Result<()> {
	if !ancestry.insert(target.clone()) {
		return Err(Error::Invalid("recursive snapshot bundle expansion".into()));
	}
	let entry = definitions
		.get(target)
		.ok_or_else(|| Error::Invalid("snapshot lacks a bound definition".into()))?;
	let bundle: BundleConfig = serde_json::from_value(entry.config.clone())?;
	for member in bundle
		.members
		.into_iter()
		.filter(|member| selected.is_empty() || selected.contains(&member.id))
	{
		if definitions
			.get(&member)
			.is_some_and(|entry| entry.kind == "bundle")
		{
			expand_bundle(definitions, &member, &[], ancestry, members)?;
		} else {
			members.push(member);
		}
	}
	ancestry.remove(target);
	Ok(())
}

/// Request bytes of one tool definition as `ModelRequest::input_body` sends
/// it: inside the provider function wrapper, plus its array delimiter.
pub fn tool_bytes(spec: &ToolSpec) -> Result<usize> {
	let wrapped = json!({"type": "function", "function": {
		"name": spec.name,
		"description": spec.description,
		"parameters": spec.parameters,
	}});
	Ok(estimated_tokens(&serde_json::to_string(&wrapped)?) + 1)
}

fn localized(values: &Localized, fallback: &str) -> String {
	values
		.get("en")
		.or_else(|| values.values().next())
		.cloned()
		.unwrap_or_else(|| fallback.into())
}

fn summary(description: &str) -> String {
	description
		.lines()
		.next()
		.unwrap_or_default()
		.trim()
		.chars()
		.take(SUMMARY_CHARS)
		.collect()
}

fn footer(omitted: usize) -> String {
	format!("{omitted} more — use capability_search\n")
}

pub fn skill_alias(name: &str, identity: &CapabilityIdentity) -> String {
	let stem = name
		.chars()
		.map(|c| match c.to_ascii_lowercase() {
			c @ ('a'..='z' | '0'..='9' | '_') => c,
			_ => '_',
		})
		.take(SKILL_STEM_CHARS)
		.collect::<String>();
	let hash = format!("{:x}", Sha256::digest(identity.to_string().as_bytes()));
	format!("skill_{stem}_{}", &hash[..8])
}

fn file_detail(file: &SkillFile) -> Result<Value> {
	let bytes = match file.encoding.as_deref() {
		Some("base64") => {
			use base64::Engine;
			base64::engine::general_purpose::STANDARD
				.decode(&file.content)
				.map_err(|_| Error::Invalid(format!("{} has invalid base64 content", file.path)))?
		}
		_ => file.content.as_bytes().to_vec(),
	};
	Ok(json!({
		"path": file.path,
		"size": bytes.len(),
	}))
}

/// Byte length of `text` inside a JSON string, excluding the quotes.
fn escaped_len(text: &str) -> usize {
	text.chars()
		.map(|c| match c {
			'"' | '\\' | '\n' | '\r' | '\t' | '\u{8}' | '\u{c}' => 2,
			c if (c as u32) < 0x20 => 6,
			c => c.len_utf8(),
		})
		.sum()
}

mod in_history;
pub use in_history::*;

#[cfg(test)]
mod tests;
