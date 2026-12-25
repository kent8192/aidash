//! Script tool contracts, validation, and unified Declared Effects checks (#1657).
use crate::{
	Error, Result,
	app_api::{
		DeclaredEffect, DeclaredEffects,
		flows::{DeclaredFlow, validate_declared_flows},
	},
	registry::EntityRef,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

/// Supported implementation languages for Script tools (#1657 d2, d31).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ScriptLanguage {
	Python,
	Shell,
	#[serde(rename = "typescript")]
	TypeScript,
}

impl ScriptLanguage {
	pub const fn as_str(self) -> &'static str {
		match self {
			Self::Python => "python",
			Self::Shell => "shell",
			Self::TypeScript => "typescript",
		}
	}

	pub fn parse(value: &str) -> Result<Self> {
		match value {
			"python" => Ok(Self::Python),
			"shell" => Ok(Self::Shell),
			"typescript" => Ok(Self::TypeScript),
			other => Err(Error::Invalid(format!("unknown script language {other}"))),
		}
	}
}

/// Replay safety declared for a Script tool version (ADR 0106, #1657 d1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ScriptReplay {
	ReadOnly,
	Idempotent,
	Unsafe,
}

impl ScriptReplay {
	pub const fn as_str(self) -> &'static str {
		match self {
			Self::ReadOnly => "read_only",
			Self::Idempotent => "idempotent",
			Self::Unsafe => "unsafe",
		}
	}

	pub const fn is_read_only(self) -> bool {
		matches!(self, Self::ReadOnly)
	}
}

/// One pinned dependency fetched and stored at Script tool registration time (#1657 d5, d31).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ScriptDependency {
	pub ecosystem: String,
	pub name: String,
	pub version: String,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub sha256: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub integrity: Option<String>,
}

impl ScriptDependency {
	pub fn validate(&self) -> Result<()> {
		for (field, value) in [
			("ecosystem", self.ecosystem.as_str()),
			("name", self.name.as_str()),
			("version", self.version.as_str()),
		] {
			if value.is_empty() || value.chars().any(|c| c.is_control() || c.is_whitespace()) {
				return Err(Error::Invalid(format!(
					"script dependency {field} must be non-empty without whitespace or control characters"
				)));
			}
		}
		if let Some(sha256) = &self.sha256 {
			let hex = sha256.strip_prefix("sha256:").unwrap_or(sha256);
			if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
				return Err(Error::Invalid(format!(
					"script dependency '{}' sha256 must be 64 hex digits (optionally prefixed with sha256:)",
					self.name
				)));
			}
		}
		if let Some(integrity) = &self.integrity
			&& (integrity.is_empty()
				|| integrity
					.chars()
					.any(|c| c.is_control() || c.is_whitespace()))
		{
			return Err(Error::Invalid(format!(
				"script dependency '{}' integrity must be non-empty without whitespace or control characters",
				self.name
			)));
		}
		Ok(())
	}
}

/// Keeps an explicit `null` apart from a missing field.
fn present<'de, D: serde::Deserializer<'de>>(
	deserializer: D,
) -> std::result::Result<Option<Value>, D::Error> {
	Value::deserialize(deserializer).map(Some)
}

/// One deterministic example test verified before a Script tool version registers (#1657 d1, d24).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ScriptExampleTest {
	pub name: String,
	pub input: Value,
	/// JSON `null` is an expected value of its own, not a missing one.
	#[serde(
		default,
		deserialize_with = "present",
		skip_serializing_if = "Option::is_none"
	)]
	pub expected_output: Option<Value>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub expected_error: Option<String>,
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	pub mock_models: BTreeMap<String, Vec<Value>>,
}

impl ScriptExampleTest {
	pub fn validate(&self) -> Result<()> {
		if self.name.trim().is_empty() || self.name.contains('\0') {
			return Err(Error::Invalid(
				"script example test requires a non-empty name without NUL".into(),
			));
		}
		match (&self.expected_output, &self.expected_error) {
			(Some(_), None) => {}
			(None, Some(expected_error)) => {
				if expected_error.trim().is_empty() || expected_error.contains('\0') {
					return Err(Error::Invalid(format!(
						"script example test '{}' expected_error must be non-empty without NUL",
						self.name
					)));
				}
			}
			_ => {
				return Err(Error::Invalid(format!(
					"script example test '{}' must declare exactly one of expected_output or expected_error",
					self.name
				)));
			}
		}
		for model in self.mock_models.keys() {
			if model.trim().is_empty() || model.chars().any(char::is_control) {
				return Err(Error::Invalid(format!(
					"script example test '{}' has an invalid mock_models key",
					self.name
				)));
			}
		}
		Ok(())
	}
}

/// Reusable configuration payload describing a Script tool transport.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ScriptToolConfig {
	pub language: ScriptLanguage,
	pub source: String,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub dependencies: Vec<ScriptDependency>,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub declared_effects: Vec<String>,
	/// What it may send past its Node once approved (#1657 d7).
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub data_flows: Vec<DeclaredFlow>,
	pub replay: ScriptReplay,
	pub input_schema: Value,
	pub output_schema: Value,
	pub examples: Vec<ScriptExampleTest>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub bundled_app: Option<EntityRef>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub image: Option<String>,
}

impl ScriptToolConfig {
	/// The Script tool a registered `tool` definition describes. `None` for a
	/// tool with another transport.
	pub fn from_tool(config: &Value) -> Result<Option<Self>> {
		let descriptor: super::providers::ToolDescriptor =
			serde_json::from_value(config.clone())
				.map_err(|error| Error::Invalid(error.to_string()))?;
		let Some(super::ToolConfig::Script {
			language,
			source,
			dependencies,
			declared_effects,
			data_flows,
			replay,
			input_schema,
			output_schema,
			examples,
			bundled_app,
			image,
		}) = descriptor.transport
		else {
			return Ok(None);
		};
		Ok(Some(Self {
			language,
			source,
			dependencies,
			declared_effects,
			data_flows,
			replay,
			input_schema,
			output_schema,
			examples,
			bundled_app,
			image,
		}))
	}

	/// Whether a built-in app bundles it. Only a release registers one: the
	/// Registry refuses `bundled_app` from an owner, and a Marketplace app
	/// cannot carry the reserved prefix.
	pub fn of_builtin_app(&self) -> bool {
		self.bundled_app
			.as_ref()
			.is_some_and(|app| app.id.starts_with(crate::apps::BUILTIN_APP_PREFIX))
	}

	pub fn effects(&self) -> Result<DeclaredEffects> {
		parse_declared_effects(&self.declared_effects)
	}

	pub fn validate(&self) -> Result<DeclaredEffects> {
		let effects = validate_script_config(
			self.language,
			&self.source,
			&self.dependencies,
			&self.declared_effects,
			self.replay,
			&self.input_schema,
			&self.output_schema,
			&self.examples,
			self.bundled_app.as_ref(),
		)?;
		validate_declared_flows(&self.data_flows, &effects)?;
		Ok(effects)
	}
}

/// Parse serialized Declared Effects strings into the unified `DeclaredEffects` set,
/// rejecting unknown or duplicate entries.
pub fn parse_declared_effects(raw: &[String]) -> Result<DeclaredEffects> {
	let mut set = BTreeSet::new();
	for entry in raw {
		let parsed = DeclaredEffect::parse(entry)?;
		if !set.insert(parsed) {
			return Err(Error::Invalid(format!(
				"duplicate declared effect '{entry}'"
			)));
		}
	}
	Ok(DeclaredEffects(set))
}

/// Enforce #1657 d32: app-bundled Script tools may not declare Tenant-specific
/// `external:<service>` or `agent:<name|policy>` effects.
pub fn validate_bundled_effects(effects: &DeclaredEffects) -> Result<()> {
	for effect in effects.iter() {
		match effect {
			DeclaredEffect::ExternalService(service) => {
				return Err(Error::Invalid(format!(
					"app-bundled Script tool cannot declare external:{service}"
				)));
			}
			DeclaredEffect::Agent(agent) => {
				return Err(Error::Invalid(format!(
					"app-bundled Script tool cannot declare agent:{agent}"
				)));
			}
			DeclaredEffect::RecordsRead
			| DeclaredEffect::RecordsWrite
			| DeclaredEffect::Aidash(_)
			| DeclaredEffect::Notify
			| DeclaredEffect::EventsEmit
			| DeclaredEffect::Model(_) => {}
		}
	}
	Ok(())
}

/// Refuse `read_only` beside an effect that changes something. A read-only tool
/// is replayed without asking and needs no approval of its calls (ADR 0106), so
/// the declaration must not hide a write.
pub fn validate_replay(replay: ScriptReplay, effects: &DeclaredEffects) -> Result<()> {
	if !replay.is_read_only() {
		return Ok(());
	}
	let writes = effects.iter().find(|effect| match effect {
		DeclaredEffect::RecordsWrite
		| DeclaredEffect::Notify
		| DeclaredEffect::EventsEmit
		| DeclaredEffect::Agent(_) => true,
		// A model call changes nothing, and what a service does is the
		// author's own claim, as for HTTP and MCP tools.
		DeclaredEffect::RecordsRead
		| DeclaredEffect::Aidash(_)
		| DeclaredEffect::ExternalService(_)
		| DeclaredEffect::Model(_) => false,
	});
	match writes {
		Some(effect) => Err(Error::Invalid(format!(
			"a read_only Script tool cannot declare {effect}; declare replay idempotent or unsafe"
		))),
		None => Ok(()),
	}
}

/// Validate a Script tool transport definition without executing its code (#1657).
#[allow(clippy::too_many_arguments)]
pub fn validate_script_config(
	language: ScriptLanguage,
	source: &str,
	dependencies: &[ScriptDependency],
	declared_effects: &[String],
	replay: ScriptReplay,
	input_schema: &Value,
	output_schema: &Value,
	examples: &[ScriptExampleTest],
	bundled_app: Option<&EntityRef>,
) -> Result<DeclaredEffects> {
	if source.trim().is_empty() || source.contains('\0') {
		return Err(Error::Invalid(
			"script tool requires non-empty source code without NUL".into(),
		));
	}
	if let Some(app_ref) = bundled_app {
		if language == ScriptLanguage::Shell {
			return Err(Error::Invalid(
				"app-bundled Script tools must use Python or TypeScript (Deno), not shell".into(),
			));
		}
		if app_ref.id.trim().is_empty() || semver::Version::parse(&app_ref.version).is_err() {
			return Err(Error::Invalid(
				"bundled_app requires a valid app id and semantic version".into(),
			));
		}
	}
	for dependency in dependencies {
		dependency.validate()?;
	}
	let effects = parse_declared_effects(declared_effects)?;
	if bundled_app.is_some() {
		validate_bundled_effects(&effects)?;
	}
	validate_replay(replay, &effects)?;
	if !input_schema.is_object() {
		return Err(Error::Invalid(
			"script tool input_schema must be a JSON object".into(),
		));
	}
	if !output_schema.is_object() {
		return Err(Error::Invalid(
			"script tool output_schema must be a JSON object".into(),
		));
	}
	let input_validator = jsonschema::validator_for(input_schema)
		.map_err(|error| Error::Invalid(format!("invalid script tool input_schema: {error}")))?;
	let output_validator = jsonschema::validator_for(output_schema)
		.map_err(|error| Error::Invalid(format!("invalid script tool output_schema: {error}")))?;
	if examples.is_empty() {
		return Err(Error::Invalid(
			"script tool requires at least one example test".into(),
		));
	}
	for example in examples {
		example.validate()?;
		if let Some(expected_output) = &example.expected_output {
			if !input_validator.is_valid(&example.input) {
				return Err(Error::Invalid(format!(
					"script example test '{}' input does not match input_schema",
					example.name
				)));
			}
			if !output_validator.is_valid(expected_output) {
				return Err(Error::Invalid(format!(
					"script example test '{}' expected_output does not match output_schema",
					example.name
				)));
			}
		}
	}
	Ok(effects)
}

#[cfg(test)]
mod tests;
