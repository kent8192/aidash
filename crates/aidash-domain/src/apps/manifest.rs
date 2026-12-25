//! Tenant App manifest schema matching built-in and Marketplace `app.json` packages (#1658).
use super::{agents::AppAgent, cdn::CdnDependency};
use crate::{
	Result,
	app_api::{DeclaredEffect, DeclaredEffects, flows::DeclaredFlow},
	registry::EntityRef,
	tool::script::{
		ScriptDependency, ScriptExampleTest, ScriptLanguage, ScriptReplay, ScriptToolConfig,
	},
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
	/// What it may send past its Node once approved (#1657 d7).
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub data_flows: Vec<DeclaredFlow>,
	#[serde(default = "default_object_schema")]
	pub input_schema: Value,
	#[serde(default = "default_object_schema")]
	pub output_schema: Value,
	/// Omitted, a tool that declares no write is `read_only` and any other `unsafe`.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub replay: Option<ScriptReplay>,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub dependencies: Vec<ScriptDependency>,
	/// Example tests, run when the version is imported into a Tenant and, for a
	/// built-in app, when the release is built (#1657 d30, d31).
	#[serde(default)]
	pub examples: Vec<ScriptExampleTest>,
}

impl BundledToolManifest {
	/// The Script tool this declaration describes, with its entry file's text.
	pub fn script_config(&self, app: &EntityRef, source: String) -> Result<ScriptToolConfig> {
		let effects = self.parse_declared_effects()?;
		let writes = effects.iter().any(|effect| {
			matches!(
				effect,
				DeclaredEffect::RecordsWrite
					| DeclaredEffect::Notify
					| DeclaredEffect::EventsEmit
					| DeclaredEffect::Model(_)
					| DeclaredEffect::Agent(_)
					| DeclaredEffect::ExternalService(_)
			)
		});
		let config = ScriptToolConfig {
			language: match self.runtime {
				BundledToolRuntime::Python => ScriptLanguage::Python,
				BundledToolRuntime::Deno => ScriptLanguage::TypeScript,
			},
			source,
			dependencies: self.dependencies.clone(),
			declared_effects: self.declared_effects.clone(),
			data_flows: self.data_flows.clone(),
			replay: self.replay.unwrap_or(if writes {
				ScriptReplay::Unsafe
			} else {
				ScriptReplay::ReadOnly
			}),
			input_schema: self.input_schema.clone(),
			output_schema: self.output_schema.clone(),
			examples: self.examples.clone(),
			bundled_app: Some(app.clone()),
			image: None,
		};
		config.validate()?;
		Ok(config)
	}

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

/// A Duty template file packaged with an app version ([`super::AppDutyTemplate`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DutyTemplateRef {
	pub id: String,
	pub version: String,
	pub path: String,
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
	/// The Agents the app asks, named or left to its approver (#1658 d46).
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub agents: Vec<AppAgent>,
	#[serde(default)]
	pub bundled_tools: Vec<BundledToolManifest>,
	#[serde(default)]
	pub cdn_dependencies: Vec<CdnDependency>,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub duty_templates: Vec<DutyTemplateRef>,
	pub settings_schema: Value,
}

impl AppManifest {
	/// This version as a Registry reference.
	pub fn reference(&self) -> EntityRef {
		EntityRef {
			id: self.id.clone(),
			version: self.version.clone(),
		}
	}

	/// Parse `self.declared_effects` via [`DeclaredEffect::parse`].
	pub fn parse_declared_effects(&self) -> Result<DeclaredEffects> {
		let mut parsed = Vec::with_capacity(self.declared_effects.len());
		for raw in &self.declared_effects {
			parsed.push(DeclaredEffect::parse(raw)?);
		}
		Ok(DeclaredEffects::new(parsed))
	}

	/// Union of the app's own Declared Effects, the Agents it names and the effects
	/// of every bundled Script tool. Places left to the approver are not in it.
	pub fn effective_declared_effects(&self) -> Result<DeclaredEffects> {
		let mut effects = self.parse_declared_effects()?;
		for agent in self.agents.iter().filter_map(|place| place.agent.as_ref()) {
			let named = DeclaredEffect::parse(&format!("agent:{agent}"))?;
			effects = effects.union(&DeclaredEffects::new([named]));
		}
		for tool in &self.bundled_tools {
			effects = effects.union(&tool.parse_declared_effects()?);
		}
		Ok(effects)
	}
}
