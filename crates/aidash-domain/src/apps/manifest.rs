//! Tenant App manifest schema matching built-in and Marketplace `app.json` packages (#1658).
use super::cdn::CdnDependency;
use crate::{
	Result,
	app_api::{DeclaredEffect, DeclaredEffects},
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Current supported `app.json` manifest schema version.
pub const MANIFEST_SCHEMA_VERSION: u32 = 1;

fn default_static_dir() -> String {
	"static".to_owned()
}

fn default_object_schema() -> Value {
	json!({ "type": "object" })
}

/// Origin of a Tenant App package (#1658 d25).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AppSource {
	Builtin,
	Marketplace,
}

/// Execution runtime of a bundled Script tool inside an App Pod (#1658 d36).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum BundledToolRuntime {
	Python,
	Deno,
}

/// A Script tool bundled with an app version and registered under `<app>.<tool>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BundledToolManifest {
	pub name: String,
	#[serde(default)]
	pub description: String,
	pub runtime: BundledToolRuntime,
	pub entry: String,
	#[serde(default)]
	pub declared_effects: Vec<String>,
	#[serde(default = "default_object_schema")]
	pub input_schema: Value,
}

impl BundledToolManifest {
	/// Parse all declared effect entries using the unified App API vocabulary.
	pub fn parse_declared_effects(&self) -> Result<DeclaredEffects> {
		let mut parsed = Vec::with_capacity(self.declared_effects.len());
		for raw in &self.declared_effects {
			parsed.push(DeclaredEffect::parse(raw)?);
		}
		Ok(DeclaredEffects::new(parsed))
	}

	/// Qualified Registry tool identifier `<app_id>.<tool_name>`.
	pub fn qualified_name(&self, app_id: &str) -> String {
		format!("{app_id}.{}", self.name)
	}
}

/// Reference to a Duty template (and optional Router script) packaged with an app version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DutyTemplateRef {
	pub id: String,
	pub version: String,
	pub path: String,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub router_script: Option<String>,
}

/// Package manifest (`app.json`) for one version of a built-in or Marketplace Tenant App.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AppManifest {
	pub schema_version: u32,
	pub id: String,
	pub version: String,
	pub name: String,
	#[serde(default)]
	pub description: String,
	pub source: AppSource,
	pub entry: String,
	#[serde(default = "default_static_dir")]
	pub static_dir: String,
	#[serde(default)]
	pub declared_effects: Vec<String>,
	#[serde(default)]
	pub bundled_tools: Vec<BundledToolManifest>,
	#[serde(default)]
	pub cdn_dependencies: Vec<CdnDependency>,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub duty_templates: Vec<DutyTemplateRef>,
	pub settings_schema: Value,
}

impl AppManifest {
	/// Parse `self.declared_effects` via [`DeclaredEffect::parse`].
	pub fn parse_declared_effects(&self) -> Result<DeclaredEffects> {
		let mut parsed = Vec::with_capacity(self.declared_effects.len());
		for raw in &self.declared_effects {
			parsed.push(DeclaredEffect::parse(raw)?);
		}
		Ok(DeclaredEffects::new(parsed))
	}

	/// Union of the app's own Declared Effects and those of every bundled Script tool.
	pub fn effective_declared_effects(&self) -> Result<DeclaredEffects> {
		let mut effects = self.parse_declared_effects()?;
		for tool in &self.bundled_tools {
			effects = effects.union(&tool.parse_declared_effects()?);
		}
		Ok(effects)
	}
}
