//! Script tools: what a version declares, and what is checked before it is saved (#1657).
//!
//! A Script reads product data and never writes it. It reaches nothing that it did not declare, so
//! one without effects gets no network at all.
use super::Replay;
use crate::text::text_enum;
use crate::{Error, Result};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeSet;
use std::fmt;
use std::str::FromStr;

text_enum! {
	/// What a Script tool is written in (#1657 d2, d31).
	pub enum ScriptLanguage {
		Python => "python",
		TypeScript => "typescript",
		Shell => "shell",
	}

	/// Product data of the Workspace that a Script can read.
	pub enum ProductData {
		Tasks => "tasks",
		Files => "files",
		Members => "members",
		Agents => "agents",
		Duties => "duties",
		Usage => "usage",
	}
}

/// Something a Script reaches beyond its input.
#[derive(
	Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(try_from = "String", into = "String")]
#[schemars(with = "String")]
pub enum DeclaredEffect {
	RecordsRead,
	RecordsWrite,
	Aidash(ProductData),
	/// Other Script tools, each under its own declared effects.
	ScriptsInvoke,
	/// An outside service, by the name of the Workspace Connection that reaches it.
	ExternalService(String),
}

impl FromStr for DeclaredEffect {
	type Err = Error;

	fn from_str(text: &str) -> Result<Self> {
		match text {
			"records:read" => return Ok(Self::RecordsRead),
			"records:write" => return Ok(Self::RecordsWrite),
			"scripts:invoke" => return Ok(Self::ScriptsInvoke),
			_ => {}
		}
		if let Some(kind) = text.strip_prefix("aidash:") {
			return Ok(Self::Aidash(kind.parse()?));
		}
		if let Some(service) = text.strip_prefix("external:")
			&& !service.is_empty()
			&& service.len() <= 256
			&& !service.chars().any(|c| c.is_control() || c.is_whitespace())
		{
			return Ok(Self::ExternalService(service.to_owned()));
		}
		Err(Error::Invalid(format!("unknown declared effect '{text}'")))
	}
}

impl fmt::Display for DeclaredEffect {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::RecordsRead => f.write_str("records:read"),
			Self::RecordsWrite => f.write_str("records:write"),
			Self::Aidash(kind) => write!(f, "aidash:{kind}"),
			Self::ScriptsInvoke => f.write_str("scripts:invoke"),
			Self::ExternalService(service) => write!(f, "external:{service}"),
		}
	}
}

impl TryFrom<String> for DeclaredEffect {
	type Error = Error;

	fn try_from(text: String) -> Result<Self> {
		text.parse()
	}
}

impl From<DeclaredEffect> for String {
	fn from(effect: DeclaredEffect) -> Self {
		effect.to_string()
	}
}

impl DeclaredEffect {
	/// Whether a Script that declares this may change something. What an outside service does with
	/// a call is the word of the person who saves the version, as for an HTTP or MCP tool.
	const fn changes_the_workspace(&self) -> bool {
		match self {
			Self::RecordsWrite | Self::ScriptsInvoke => true,
			Self::RecordsRead | Self::Aidash(_) | Self::ExternalService(_) => false,
		}
	}
}

/// One pinned dependency, fetched once when the version is saved (#1657 d5, d31).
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

/// One deterministic example, run before a version is saved (#1657 d1, d24).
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
}

impl ScriptExampleTest {
	pub fn validate(&self) -> Result<()> {
		if self.name.trim().is_empty() || self.name.contains('\0') {
			return Err(Error::Invalid(
				"script example test requires a non-empty name without NUL".into(),
			));
		}
		match (&self.expected_output, &self.expected_error) {
			(Some(_), None) => Ok(()),
			(None, Some(error)) if !error.trim().is_empty() && !error.contains('\0') => Ok(()),
			(None, Some(_)) => Err(Error::Invalid(format!(
				"script example test '{}' expected_error must be non-empty without NUL",
				self.name
			))),
			(Some(_), Some(_)) | (None, None) => Err(Error::Invalid(format!(
				"script example test '{}' must declare exactly one of expected_output or expected_error",
				self.name
			))),
		}
	}
}

/// One version of a Script tool. Every caller names the exact version it runs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ScriptToolConfig {
	pub language: ScriptLanguage,
	pub source: String,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub dependencies: Vec<ScriptDependency>,
	#[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
	pub declared_effects: BTreeSet<DeclaredEffect>,
	pub replay: Replay,
	pub input_schema: Value,
	pub output_schema: Value,
	pub examples: Vec<ScriptExampleTest>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub image: Option<String>,
}

impl ScriptToolConfig {
	/// The Script tool a registered `tool` definition describes. `None` for a tool with another
	/// transport.
	pub fn from_tool(config: &Value) -> Result<Option<Self>> {
		let descriptor: super::providers::ToolDescriptor = serde_json::from_value(config.clone())?;
		Ok(match descriptor.transport {
			Some(super::ToolConfig::Script(script)) => Some(script),
			_ => None,
		})
	}

	/// Whether the version reaches an outside service.
	pub fn is_external(&self) -> bool {
		self.declared_effects
			.iter()
			.any(|effect| matches!(effect, DeclaredEffect::ExternalService(_)))
	}

	/// Checked before a version is saved, without running its code.
	pub fn validate(&self) -> Result<()> {
		if self.source.trim().is_empty() || self.source.contains('\0') {
			return Err(Error::Invalid(
				"script tool requires non-empty source code without NUL".into(),
			));
		}
		for dependency in &self.dependencies {
			dependency.validate()?;
		}
		// A read-only call is repeated without asking, so the word must not hide a write
		// (ADR 0106).
		if self.replay.is_read_only()
			&& let Some(effect) = self
				.declared_effects
				.iter()
				.find(|effect| effect.changes_the_workspace())
		{
			return Err(Error::Invalid(format!(
				"a read_only Script tool cannot declare {effect}; declare replay idempotent or unsafe"
			)));
		}
		let schema = |name: &str, schema: &Value| {
			if !schema.is_object() {
				return Err(Error::Invalid(format!(
					"script tool {name} must be a JSON object"
				)));
			}
			jsonschema::validator_for(schema)
				.map_err(|error| Error::Invalid(format!("invalid script tool {name}: {error}")))
		};
		let input = schema("input_schema", &self.input_schema)?;
		let output = schema("output_schema", &self.output_schema)?;
		if self.examples.is_empty() {
			return Err(Error::Invalid(
				"script tool requires at least one example test".into(),
			));
		}
		for example in &self.examples {
			example.validate()?;
			if let Some(expected_output) = &example.expected_output {
				if !input.is_valid(&example.input) {
					return Err(Error::Invalid(format!(
						"script example test '{}' input does not match input_schema",
						example.name
					)));
				}
				if !output.is_valid(expected_output) {
					return Err(Error::Invalid(format!(
						"script example test '{}' expected_output does not match output_schema",
						example.name
					)));
				}
			}
		}
		Ok(())
	}
}

#[cfg(test)]
pub(crate) mod fixtures {
	use super::*;
	use serde_json::json;

	/// A valid version that uppercases one value.
	pub(crate) fn script(replay: Replay, effects: &[&str]) -> ScriptToolConfig {
		let schema = json!({
			"type": "object",
			"required": ["value"],
			"properties": {"value": {"type": "string"}},
			"additionalProperties": false
		});
		ScriptToolConfig {
			language: ScriptLanguage::Python,
			source: "print('{}')".into(),
			dependencies: vec![],
			declared_effects: effects.iter().map(|text| text.parse().unwrap()).collect(),
			replay,
			input_schema: schema.clone(),
			output_schema: schema,
			examples: vec![ScriptExampleTest {
				name: "normalizes".into(),
				input: json!({"value": "inv-1"}),
				expected_output: Some(json!({"value": "INV-1"})),
				expected_error: None,
			}],
			image: None,
		}
	}
}

#[cfg(test)]
mod tests;
