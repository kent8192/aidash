//! The Sandboxed and page reading groups a Deployment offers every Tenant as
//! built-in definitions that each Tenant approves before use (ADR 0034). No
//! executable payloads.
use super::*;
use crate::{Error, ports::bindings::ProviderCatalog};
use aidash_domain::{
	registry::bindings::{BundleConfig, QualifiedRef},
	tool::providers::{ToolDescriptor, ToolTier, research_descriptor},
};
use std::collections::BTreeMap;

pub const SANDBOXED_GROUPS: &[(&str, &[&str])] = &[
	("documents", aidash_domain::tool::providers::DOCUMENT_TOOLS),
	("shell", &["shell", "shell_poll", "shell_cancel"]),
	(
		"python",
		&["code_interpreter", "python_poll", "python_cancel"],
	),
	("outbound_get", &["outbound_get"]),
	("apply_patch", &["apply_patch"]),
	("live_preview", &["live_preview_start", "live_preview_stop"]),
	(
		"drive_publication",
		&["drive_publish", "drive_publish_status"],
	),
	(
		"background_processes",
		&["process_list", "process_log", "process_stop"],
	),
	// Approving this group lets Agent Plugins' stdio MCP servers run in the
	// Run's Execution Pod (ADR 0073).
	("mcp_stdio", &["mcp_stdio"]),
	(
		aidash_domain::external_agent::GROUP,
		&[aidash_domain::external_agent::TOOL],
	),
	// The Agent Browser (ADR 0163): the pinned Playwright MCP tools and the handover. Its
	// bundle is `aidash.bundle.browser`. The names are `aidash_domain::browser::FORWARDED_TOOLS`
	// and `HANDOVER_TOOL`, which a test compares.
	(
		aidash_domain::browser::GROUP,
		&[
			"browser_navigate",
			"browser_navigate_back",
			"browser_snapshot",
			"browser_click",
			"browser_type",
			"browser_fill_form",
			"browser_press_key",
			"browser_select_option",
			"browser_hover",
			"browser_drag",
			"browser_file_upload",
			"browser_handle_dialog",
			"browser_wait_for",
			"browser_tabs",
			"browser_take_screenshot",
			"browser_close",
			"browser_handover",
		],
	),
];
/// Page reading, the one group left of the former research packages (#987).
/// Its definitions moved to 2.0.0 when it became an ordinary tool; the earlier
/// versions and the Brave and fixture groups stay as definitions only, so
/// pinned Agent versions still resolve, and no longer bind.
pub const RESEARCH_GROUPS: &[(&str, &str)] = &[("research_page", "research.page@1")];
/// The version of page reading's definitions since #987.
pub use aidash_domain::tool::providers::PAGE_READING_VERSION;
#[derive(Clone)]
pub struct PackageGroup {
	pub name: String,
	pub bundle: Entry,
	pub operations: Vec<Entry>,
}
impl PackageGroup {
	pub fn verify_provider(&self, providers: &dyn ProviderCatalog) -> Result<()> {
		for entry in &self.operations {
			let descriptor: ToolDescriptor = serde_json::from_value(entry.config.clone())?;
			providers.contract(
				&descriptor,
				&QualifiedRef {
					registry_deployment: descriptor.registry_deployment.clone(),
					id: entry.id.clone(),
					version: entry.version.clone(),
				},
			)?;
			providers.implementation(&descriptor)?;
		}
		Ok(())
	}
}
/// The groups whose provider the Deployment runs. A Deployment without a
/// runner offers no Sandboxed group (ADR 0034), and one without a preview
/// domain offers no Live preview group (ADR 0068).
pub fn offered(
	validation: &DefinitionValidation,
	providers: &dyn ProviderCatalog,
	node: &str,
) -> Result<Vec<PackageGroup>> {
	Ok(declarations(validation, node)?
		.into_iter()
		.filter(|group| validation.preview_available() || group.name != "live_preview")
		.filter(|group| group.verify_provider(providers).is_ok())
		.collect())
}

fn previous_description(operation: &str) -> Option<&'static str> {
	match operation {
		"aidash.shell" => Some(
			"Start a Shell operation. Set background to true and provide timeout_seconds to keep it running without waiting. Set notify_on_exit to receive a Task input when it ends. wait_seconds defaults to 300 for foreground commands and zero for Background processes, and is capped at 3600. Cancellation cannot undo earlier effects. expected_revision is the revision from the previous result; a new area starts at 1.",
		),
		"aidash.code_interpreter" => Some(
			"Execute in the live isolated Python kernel and wait for completion without another model call. wait_seconds defaults to 300, is capped at 3600, and zero returns immediately. Pass the previous result's session_id as expected_session_id when relying on variables or imports. On SESSION_RESET, rebuild state using the new ID if supplied, or omit expected_session_id to start fresh. Saved files survive heap loss. expected_revision is the revision from the previous result; a new area starts at 1.",
		),
		"aidash.process_list" => Some(
			"List this Run's Background processes in the Execution Pod: what a command left running when it ended (its result names it in left_running) and Live previews.",
		),
		_ => None,
	}
}

/// Keeps the last Working Area package and operation revisions resolvable
/// after their descriptions move to Scratch Space terminology.
pub fn legacy_entries(node: &str, group: &PackageGroup) -> Result<Vec<Entry>> {
	let mut operations = group.operations.clone();
	let mut entries = Vec::new();
	for operation in &mut operations {
		if let Some(description) = previous_description(&operation.id) {
			operation.version = "1.0.0".into();
			operation
				.description
				.insert("en".into(), description.into());
			entries.push(operation.clone());
		}
	}
	if !entries.is_empty() {
		let mut bundle = bundle_entry(node, &group.name, "sandboxed", &operations)?;
		bundle.version = "1.0.0".into();
		entries.push(bundle);
	}
	Ok(entries)
}

/// Every Sandboxed and research group, whether or not the Deployment runs it.
pub fn declarations(validation: &DefinitionValidation, node: &str) -> Result<Vec<PackageGroup>> {
	aidash_domain::nodes::DeploymentId::parse(node)?;
	let specs = validation.node_specifications();
	SANDBOXED_GROUPS
		.iter()
		.map(|(name, operations)| {
			let operations = operations
				.iter()
				.map(|operation| {
					let spec = specs.get(*operation).ok_or_else(|| {
						Error::Invalid(format!("provider has no specification for {operation}"))
					})?;
					let descriptor = core_descriptor(node, operation)?;
					if descriptor.tier != ToolTier::Sandboxed {
						return Err(Error::Invalid(
							"a Sandboxed group contains a builtin".into(),
						));
					}
					Ok(Entry {
						binding_normalization: None,
						installation: None,
						id: format!("aidash.{operation}"),
						version: if matches!(*name, "apply_patch" | "live_preview")
							|| matches!(*operation, "shell" | "code_interpreter" | "process_list")
						{ "1.1.0" } else { "1.0.0" }.into(),
						kind: "tool".into(),
						name: BTreeMap::from([("en".into(), operation.to_string())]),
						description: BTreeMap::from([("en".into(), spec.description.clone())]),
						capabilities: vec![operation.to_string()],
						tags: vec!["sandboxed".into()],
						languages: vec![],
						schema: spec.parameters.clone(),
						config: serde_json::to_value(descriptor)?,
					})
				})
				.collect::<Result<Vec<_>>>()?;
			Ok(PackageGroup {
				name: (*name).into(),
				bundle: bundle_entry(node, name, "sandboxed", &operations)?,
				operations,
			})
		})
		.chain(RESEARCH_GROUPS.iter().map(|(name, provider)| {
			let (_, operations, _) = aidash_domain::tool::providers::RESEARCH_PROVIDERS
				.iter()
				.find(|(candidate, _, _)| candidate == provider)
				.ok_or_else(|| Error::Invalid(format!("unknown research provider {provider}")))?;
			let stem = provider.trim_end_matches("@1");
			let operations = operations
				.iter()
				.map(|operation| {
					let descriptor = research_descriptor(node, provider, operation)?;
					let spec = crate::research::specification();
					Ok(Entry {
						binding_normalization: None,
						installation: None,
						id: format!("aidash.{stem}.{operation}"),
						version: PAGE_READING_VERSION.into(),
						kind: "tool".into(),
						name: BTreeMap::from([("en".into(), spec.name.clone())]),
						description: BTreeMap::from([("en".into(), spec.description)]),
						capabilities: vec![format!("research.{operation}")],
						tags: vec!["research".into()],
						languages: vec![],
						schema: spec.parameters,
						config: serde_json::to_value(descriptor)?,
					})
				})
				.collect::<Result<Vec<_>>>()?;
			Ok(PackageGroup {
				name: (*name).into(),
				bundle: bundle_entry(node, name, "research", &operations)?,
				operations,
			})
		}))
        .chain(aidash_domain::tool::provider_tools::TOOLS.iter().map(|tool| {
            let descriptor = aidash_domain::tool::providers::ToolDescriptor {
                registry_deployment: node.into(), provider: tool.id.into(), operation: tool.alias.into(),
                default_alias: tool.alias.into(), tier: ToolTier::Provider, narrow: Default::default(), transport: None, lifecycle: None,
            };
            let entry = Entry {
                binding_normalization: None, installation: None,
                id: tool.id.trim_end_matches("@1").into(), version: "1.0.0".into(), kind: "tool".into(),
                name: BTreeMap::from([("en".into(),tool.tool_type.into())]),
                description: BTreeMap::from([("en".into(),"Provider tool activity is not Research evidence. Parameters and spending caps are pinned by the Agent Binding.".into())]),
                capabilities: vec![tool.alias.into()], tags: if tool.warning { vec!["provider".into(), "warning".into()] } else { vec!["provider".into()] }, languages: vec![],
                schema: tool.binding_schema(), config: serde_json::to_value(descriptor)?,
            };
            Ok(PackageGroup { name: tool.alias.into(), bundle: bundle_entry(node,tool.alias,"provider",std::slice::from_ref(&entry))?, operations:vec![entry] })
        }))
        .collect()
}

fn bundle_entry(node: &str, name: &str, tag: &str, operations: &[Entry]) -> Result<Entry> {
	Ok(Entry {
		binding_normalization: None,
		installation: None,
		id: format!("aidash.bundle.{name}"),
		version: match name {
			"research_page" => PAGE_READING_VERSION,
			"apply_patch" | "live_preview" | "shell" | "python" | "background_processes" => "1.1.0",
			_ => "1.0.0",
		}
		.into(),
		kind: "bundle".into(),
		name: BTreeMap::from([("en".into(), format!("Aidash {name}"))]),
		description: BTreeMap::from([("en".into(), format!("Node-provided {name} operations"))]),
		capabilities: operations
			.iter()
			.flat_map(|entry| entry.capabilities.clone())
			.collect(),
		tags: vec![tag.into()],
		languages: vec![],
		schema: json!({}),
		config: serde_json::to_value(BundleConfig {
			members: operations
				.iter()
				.map(|entry| QualifiedRef {
					registry_deployment: node.into(),
					id: entry.id.clone(),
					version: entry.version.clone(),
				})
				.collect(),
		})?,
	})
}

#[cfg(test)]
mod tests;
