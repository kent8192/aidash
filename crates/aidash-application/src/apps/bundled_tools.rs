//! The Registry definitions of an app version's bundled Script tools (#1657 d30).
use crate::{Error, Result};
use aidash_domain::{
	apps::AppManifest,
	registry::Entry,
	tool::{
		ToolConfig,
		providers::{ToolDescriptor, ToolTier},
		script::ScriptToolConfig,
	},
};

/// The provider of every Script tool.
const SCRIPT_PROVIDER: &str = "integration.script@1";

/// One definition per bundled tool, `<app>.<tool>` at the app's version.
/// `source` gives the text of a package file.
pub fn bundled_tool_entries(
	manifest: &AppManifest,
	deployment: &str,
	source: impl Fn(&str) -> Option<String>,
) -> Result<Vec<Entry>> {
	let app = manifest.reference();
	manifest
		.bundled_tools
		.iter()
		.map(|tool| {
			let text = source(&tool.entry).ok_or_else(|| {
				Error::Invalid(format!(
					"bundled tool '{}' of {}@{} has no source at '{}'",
					tool.name, app.id, app.version, tool.entry
				))
			})?;
			let config = tool.script_config(&app, text)?;
			let description = if tool.description.trim().is_empty() {
				format!("Bundled Script tool {} from {}", tool.name, app.id)
			} else {
				tool.description.clone()
			};
			let entry = Entry {
				binding_normalization: None,
				installation: None,
				id: tool.qualified_name(&app.id),
				version: app.version.clone(),
				kind: "tool".into(),
				name: [("en".into(), format!("{} {}", manifest.name, tool.name))].into(),
				description: [("en".into(), description)].into(),
				capabilities: vec![],
				tags: vec!["app".into()],
				languages: vec![],
				schema: config.input_schema.clone(),
				config: serde_json::to_value(descriptor(deployment, &tool.name, config))?,
			};
			aidash_domain::registry::rules::validate_metadata(&entry, false)?;
			Ok(entry)
		})
		.collect()
}

fn descriptor(deployment: &str, name: &str, config: ScriptToolConfig) -> ToolDescriptor {
	ToolDescriptor {
		registry_deployment: deployment.to_owned(),
		provider: SCRIPT_PROVIDER.into(),
		operation: "invoke".into(),
		default_alias: name.replace('-', "_"),
		tier: ToolTier::Integration,
		narrow: Default::default(),
		transport: Some(ToolConfig::Script {
			language: config.language,
			source: config.source,
			dependencies: config.dependencies,
			declared_effects: config.declared_effects,
			data_flows: config.data_flows,
			replay: config.replay,
			input_schema: config.input_schema,
			output_schema: config.output_schema,
			examples: config.examples,
			bundled_app: config.bundled_app,
			image: config.image,
		}),
		lifecycle: None,
	}
}
