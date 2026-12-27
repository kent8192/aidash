//! Portable catalog definitions and immutable installation provenance.
use crate::entities::empty_object;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
pub type Localized = std::collections::BTreeMap<String, String>;
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "MarketplaceProjection")]
#[serde(deny_unknown_fields)]
pub struct Projection {
	pub contract: u8,
	pub tenant: String,
	pub installation: String,
	pub revision: i64,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, JsonSchema)]
#[schemars(rename = "Entry")]
#[serde(deny_unknown_fields)]
pub struct Entry {
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub binding_normalization: Option<bindings::AgentNormalization>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub installation: Option<Projection>,
	pub id: String,
	pub version: String,
	pub kind: String,
	pub name: Localized,
	pub description: Localized,
	#[serde(default)]
	pub capabilities: Vec<String>,
	#[serde(default)]
	pub tags: Vec<String>,
	#[serde(default)]
	pub languages: Vec<String>,
	#[serde(default = "empty_object")]
	pub schema: Value,
	#[serde(default = "empty_object")]
	#[schemars(with = "std::collections::BTreeMap<String, Value>")]
	pub config: Value,
}

impl Entry {
	/// Whether this Agent still says `prompt_cache: explicit`, which stored
	/// definitions may but new ones may not (ADR 0115).
	pub fn says_explicit_prompt_cache(&self) -> bool {
		self.kind == "agent" && self.config["prompt_cache"] == "explicit"
	}

	/// Omits a copied `prompt_cache: explicit`, which means the same, so that a
	/// new Agent derived from a stored one can be registered.
	pub fn omit_explicit_prompt_cache(&mut self) {
		if self.says_explicit_prompt_cache()
			&& let Some(config) = self.config.as_object_mut()
		{
			config.remove("prompt_cache");
		}
	}
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
pub struct EntityRef {
	pub id: String,
	/// Omit to select the newest stable version usable at the admission boundary.
	#[serde(default = "latest_version")]
	pub version: String,
}

pub const LATEST: &str = "latest";

pub(crate) fn latest_version() -> String {
	LATEST.into()
}

impl EntityRef {
	pub fn is_latest(&self) -> bool {
		self.version == LATEST
	}

	/// The short form used in a Topology: `id`, `id@latest`, or `id@version`.
	pub fn parse_short(text: &str) -> Option<Self> {
		let (id, version) = text.split_once('@').unwrap_or((text, LATEST));
		(!id.is_empty() && (version == LATEST || semver::Version::parse(version).is_ok())).then(
			|| Self {
				id: id.into(),
				version: version.into(),
			},
		)
	}
}

impl From<&Entry> for EntityRef {
	fn from(entry: &Entry) -> Self {
		Self {
			id: entry.id.clone(),
			version: entry.version.clone(),
		}
	}
}

/// SemVer precedence for implicit selection. For equal precedence, use the
/// complete version as a deterministic tie-breaker for build metadata.
pub fn newest_stable<'a>(versions: impl IntoIterator<Item = &'a str>) -> Vec<&'a str> {
	let mut stable = versions
		.into_iter()
		.filter_map(|version| {
			let parsed = semver::Version::parse(version).ok()?;
			parsed.pre.is_empty().then_some((parsed, version))
		})
		.collect::<Vec<_>>();
	stable.sort_unstable_by(|(left, _), (right, _)| {
		right.cmp_precedence(left).then_with(|| right.cmp(left))
	});
	stable.into_iter().map(|(_, version)| version).collect()
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SkillFile {
	pub path: String,
	pub content: String,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub encoding: Option<String>,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Search {
	pub kind: Option<String>,
	pub query: Option<String>,
	pub capability: Option<String>,
	pub language: Option<String>,
	pub tag: Option<String>,
	pub model: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub skill: Option<String>,
}

impl SkillFile {
	pub fn byte_len(&self) -> crate::Result<usize> {
		if self.content.len() > 350_000 {
			return Err(crate::Error::Invalid(format!(
				"{} exceeds the file size limit",
				self.path
			)));
		}
		match self.encoding.as_deref() {
			None | Some("utf8") => Ok(self.content.len()),
			Some("base64") => {
				use base64::Engine;
				base64::engine::general_purpose::STANDARD
					.decode(&self.content)
					.map(|bytes| bytes.len())
					.map_err(|_| {
						crate::Error::Invalid(format!("{} has invalid base64 content", self.path))
					})
			}
			_ => Err(crate::Error::Invalid(format!(
				"{} has an unsupported encoding",
				self.path
			))),
		}
	}
}

fn playbook_description_matches(value: &Value, query: &str) -> bool {
	value
		.get("description")
		.and_then(Value::as_str)
		.is_some_and(|description| description.to_lowercase().contains(query))
}

impl Search {
	pub fn matches(&self, e: &Entry) -> bool {
		self.kind.as_ref().is_none_or(|s| &e.kind == s)
			&& self
				.capability
				.as_ref()
				.is_none_or(|s| e.capabilities.contains(s))
			&& self
				.language
				.as_ref()
				.is_none_or(|s| e.languages.iter().any(|l| l.eq_ignore_ascii_case(s)))
			&& self.tag.as_ref().is_none_or(|s| e.tags.contains(s))
			&& self
				.model
				.as_ref()
				.is_none_or(|s| e.config.pointer("/model/id").and_then(Value::as_str) == Some(s))
			&& self.skill.as_ref().is_none_or(|skill| {
				e.config["bindings"].as_array().is_some_and(|bindings| {
					bindings.iter().any(|binding| {
						binding["kind"] == "skill"
							&& binding["target"]["id"].as_str() == Some(skill.as_str())
					})
				})
			}) && self.query.as_ref().is_none_or(|s| {
			let s = s.to_lowercase();
			e.id.to_lowercase().contains(&s)
				|| (e.kind == "playbook" && playbook_description_matches(&e.config, &s))
				|| e.name
					.values()
					.chain(e.description.values())
					.any(|v| v.to_lowercase().contains(&s))
		})
	}
}

/// Runtime settings derived exclusively from a Binding definition or its admitted
/// snapshot. Capability booleans are internal adapter inputs, never writable API
/// fields, and never select the model-visible tool set.
#[derive(Debug, Clone)]
pub struct AgentConfig {
	pub memory: Option<EntityRef>,
	pub sources: Vec<EntityRef>,
	pub conversation_memory: bool,
	pub semantic_memory: bool,
	pub thread_context: bool,
	/// Every source of optional Thread semantic context opted into
	/// `on_unavailable: degrade` (ADR 0059).
	pub thread_degrades: bool,
	pub bindings: Vec<bindings::Binding>,
	pub remove_default: Vec<String>,
	pub model: Option<EntityRef>,
	pub reference_embedding: Option<EntityRef>,
	pub instructions: String,
	/// As written in the definition; `None` or `"legacy@1"` is retired.
	pub exposure: Option<crate::exposure::ExposurePin>,
	/// As written in the definition; `None` renders as Native.
	pub projection_version: Option<crate::projection::ProjectionPin>,
	/// As written in the definition; `None` means `structured@4`.
	pub harness_contract: Option<crate::harness_contract::HarnessContractPin>,
	/// As written in the definition; `None` means enabled (ADR 0115).
	pub prompt_cache: Option<crate::projection::PromptCache>,
	/// As written in the definition; `None` means `auto` (ADR 0267).
	pub prompt_cache_ttl: Option<crate::projection::PromptCacheTtl>,
	pub agent_plugins: Vec<crate::agent_plugin::AgentPluginRef>,
	pub agent_plugin_settings: crate::agent_plugin::PluginSettings,
	pub core_capabilities: crate::capabilities::CoreCapabilities,
	pub skill_attachments: Vec<crate::capabilities::SkillAttachment>,
	pub skill_roots: Vec<String>,
	pub reference_attachments: Vec<crate::capabilities::ReferenceAttachment>,
	pub knowledge_digest: Option<String>,
	pub tools: Vec<EntityRef>,
	/// Builtin operations admitted by the Binding snapshot.
	pub operations: std::collections::BTreeSet<String>,
	pub skills: Vec<EntityRef>,
}
impl AgentConfig {
	/// Decode an already-stored or snapshotted Agent configuration, ignoring
	/// only the deferred exposure byte-cap keys retired in ADR 0272 while still
	/// validating the rest of the definition. New registrations must use strict
	/// `serde_json::from_value::<AgentConfig>`.
	pub fn from_stored(value: Value) -> crate::Result<Self> {
		let input = bindings::AgentBindings::from_stored(value)?;
		input.validate()?;
		Ok(Self::from_definition(input))
	}
}
impl<'de> Deserialize<'de> for AgentConfig {
	fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
		let input = bindings::AgentBindings::deserialize(deserializer)?;
		input.validate().map_err(serde::de::Error::custom)?;
		Ok(Self::from_definition(input))
	}
}
impl Serialize for AgentConfig {
	fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
		self.definition().serialize(serializer)
	}
}
impl JsonSchema for AgentConfig {
	fn schema_name() -> std::borrow::Cow<'static, str> {
		"AgentConfig".into()
	}
	fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
		<bindings::AgentBindings as JsonSchema>::json_schema(generator)
	}
}
mod agent_settings;

#[derive(Serialize, Deserialize, JsonSchema)]
pub struct AgentPage {
	pub entries: Vec<Entry>,
	pub next_offset: Option<u64>,
}

mod contracts;
pub mod fields;
pub mod rules;
pub use contracts::*;

pub mod knowledge;

pub mod skill_import;

pub mod workbench;

pub mod bindings;

/// Resolve the effective Exposure policy while keeping historical pins readable.
/// Registration, admission and dispatch reject retired or omitted exposure.
pub fn execution_exposure(
	exposure: Option<crate::exposure::ExposurePin>,
) -> std::result::Result<crate::exposure::ExposurePolicy, String> {
	use crate::exposure::ExposurePin;

	match exposure {
		Some(ExposurePin::Active(policy)) => Ok(policy),
		Some(ExposurePin::Retired(version)) => Err(format!(
			"Exposure policy {version} has been retired. Use deferred@1."
		)),
		None => Err(
			"Exposure policy legacy@1 (omitted exposure) has been retired. Use deferred@1.".into(),
		),
	}
}

/// Resolve the effective contract while keeping historical pins readable.
/// Admission and dispatch reject all retired pins.
pub fn execution_contract(
	projection: Option<crate::projection::ProjectionPin>,
	contract: Option<crate::harness_contract::HarnessContractPin>,
) -> std::result::Result<crate::harness_contract::HarnessContract, String> {
	use crate::harness_contract::HarnessContractPin;

	if let Some(crate::projection::ProjectionPin::Retired(version)) = projection {
		return Err(format!(
			"Projection Version {version} has been retired. Use native."
		));
	}
	match contract {
		Some(HarnessContractPin::Active(contract)) => Ok(contract),
		Some(HarnessContractPin::Retired(contract)) => Err(format!(
			"Harness Contract {contract} has been retired. Use structured@4."
		)),
		None => Ok(crate::harness_contract::HarnessContract::from_omitted()),
	}
}
