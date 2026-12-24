use super::*;
use crate::ports::registry::CoreToolCatalog;
use aidash_domain::{
	capabilities::CoreCapabilities, provider::ToolSpec, tool::providers::requires_runner,
};
use std::sync::Arc;
struct Provider {
	runner: bool,
}
impl CoreToolCatalog for Provider {
	fn specifications(&self, _: &CoreCapabilities) -> BTreeMap<String, ToolSpec> {
		SANDBOXED_GROUPS
			.iter()
			.flat_map(|(_, operations)| operations.iter())
			.chain(
				[
					"file_search",
					"file_read",
					"skill_list",
					"skill_load",
					"skill_read",
				]
				.iter(),
			)
			.map(|operation| {
				(
					operation.to_string(),
					ToolSpec {
						name: operation.to_string(),
						description: operation.to_string(),
						parameters: json!({"type":"object"}),
					},
				)
			})
			.collect()
	}
	fn provider_available(&self, descriptor: &ToolDescriptor) -> Result<()> {
		if requires_runner(&descriptor.operation) && !self.runner {
			Err(Error::Invalid(
				"PROVIDER_UNAVAILABLE: admitted runner required".into(),
			))
		} else {
			Ok(())
		}
	}
}
fn validation(runner: bool) -> DefinitionValidation {
	DefinitionValidation::new(Arc::new(Provider { runner }))
}
#[test]
fn sandboxed_and_page_reading_groups_have_only_provider_owned_declarations_and_complete_lifecycles()
{
	let validation = validation(true);
	let groups = declarations(&validation, "aidash://node").unwrap();
	assert_eq!(
		groups.len(),
		SANDBOXED_GROUPS.len()
			+ RESEARCH_GROUPS.len()
			+ aidash_domain::tool::provider_tools::TOOLS.len()
	);
	for group in groups.into_iter().take(SANDBOXED_GROUPS.len()) {
		assert_eq!(group.bundle.kind, "bundle");
		let bundle: BundleConfig = serde_json::from_value(group.bundle.config.clone()).unwrap();
		assert_eq!(bundle.members.len(), group.operations.len());
		for entry in &group.operations {
			let descriptor: ToolDescriptor = serde_json::from_value(entry.config.clone()).unwrap();
			assert_eq!(descriptor.tier, ToolTier::Sandboxed);
			assert!(descriptor.transport.is_none());
			if let Some(lifecycle) = descriptor.lifecycle {
				for member in [lifecycle.poll, lifecycle.cancel] {
					assert!(bundle.members.contains(&member));
				}
			}
		}
		group.verify_provider(&validation).unwrap();
	}
}
#[test]
fn a_deployment_without_a_runner_offers_no_runner_groups() {
	// Arrange
	let validation = validation(false);
	// Act
	let offered: Vec<_> = offered(&validation, &validation, "aidash://node")
		.unwrap()
		.into_iter()
		.map(|group| group.name)
		.collect();
	// Assert
	assert!(!offered.contains(&"shell".to_owned()));
	assert!(!offered.contains(&"python".to_owned()));
	assert!(offered.contains(&"outbound_get".to_owned()));
	assert!(!offered.contains(&"task_assign".to_owned()));
}

#[test]
fn page_reading_binds_as_a_read_only_preinstalled_tool() {
	let validation = validation(true);
	let groups = declarations(&validation, "aidash://node").unwrap();
	let page = groups
		.iter()
		.filter(|group| RESEARCH_GROUPS.iter().any(|(name, _)| *name == group.name))
		.collect::<Vec<_>>();
	assert_eq!(page.len(), 1);
	let group = page[0];
	group.verify_provider(&validation).unwrap();
	assert_eq!(group.bundle.version, PAGE_READING_VERSION);
	assert_eq!(group.operations.len(), 1);
	let entry = &group.operations[0];
	assert_eq!(entry.version, PAGE_READING_VERSION);
	let descriptor: ToolDescriptor = serde_json::from_value(entry.config.clone()).unwrap();
	assert_eq!(
		(descriptor.provider.as_str(), descriptor.operation.as_str()),
		("research.page@1", "fetch")
	);
	let contract = descriptor
		.declared_contract(QualifiedRef {
			registry_deployment: "aidash://node".into(),
			id: entry.id.clone(),
			version: entry.version.clone(),
		})
		.unwrap();
	assert!(!contract.behavior.tool_call_approval);
	assert!(crate::registry::system::approval_exempt(entry));
	assert_eq!(entry.schema["required"], json!(["url"]));
}

#[test]
fn owners_cannot_declare_research_node_providers() {
	let entry = Entry {
		binding_normalization: None,
		installation: None,
		id: "owner.search".into(),
		version: "1.0.0".into(),
		kind: "tool".into(),
		name: BTreeMap::new(),
		description: BTreeMap::new(),
		capabilities: vec![],
		tags: vec![],
		languages: vec![],
		schema: json!({}),
		config: serde_json::to_value(
			aidash_domain::tool::providers::research_descriptor(
				"aidash://node",
				"research.page@1",
				"fetch",
			)
			.unwrap(),
		)
		.unwrap(),
	};
	assert!(matches!(
		crate::registry::system::reject_owner_definition(&entry),
		Err(Error::Forbidden)
	));
}

#[test]
fn a_provider_read_has_implicit_catalog_approval_and_is_immutable() {
	let validation = validation(false);
	let group = crate::OutsideTx::test_root(async |outside| {
		declarations(&validation, "aidash://node")
			.unwrap()
			.into_iter()
			.find(outside, |group| group.name == "provider_web_search")
			.await
	})
	.expect("Provider tool group");
	group.verify_provider(&validation).unwrap();
	let entry = group
		.operations
		.into_iter()
		.next()
		.expect("Provider tool definition");
	assert!(!crate::registry::system::is_builtin(&entry));
	assert!(crate::registry::system::approval_exempt(&entry));
	assert!(crate::registry::system::reject_owner_definition(&entry).is_err());
	assert!(crate::registry::system::reject_distribution(&entry).is_err());
	let mut disguised = entry;
	disguised.id = "owner.disguised".into();
	assert!(crate::registry::system::reject_owner_definition(&disguised).is_err());
}

#[test]
fn a_deployment_without_a_preview_domain_offers_no_live_preview_group() {
	let without = validation(true);
	let offered: Vec<_> = offered(&without, &without, "aidash://node")
		.unwrap()
		.into_iter()
		.map(|group| group.name)
		.collect();
	assert!(!offered.contains(&"live_preview".to_owned()));
	let with = validation(true).with_preview_available(true);
	let with_previews: Vec<_> = super::offered(&with, &with, "aidash://node")
		.unwrap()
		.into_iter()
		.map(|group| group.name)
		.collect();
	assert!(with_previews.contains(&"live_preview".to_owned()));
	assert!(with_previews.contains(&"shell".to_owned()));
}

#[test]
fn external_delegation_is_an_explicit_binding_with_local_idempotent_admission() {
	use aidash_domain::{
		external_agent::{GROUP, PROVIDER, TOOL},
		registry::bindings::{DEFAULT_TOOLS, REQUIRED_TOOLS},
		tool::{Continuation, DisclosureBoundary, ToolEffect, ToolReach, builtin_contract},
	};

	let validation = validation(true);
	let pkg = crate::OutsideTx::test_root(async |outside| {
		declarations(&validation, "aidash://node")
			.unwrap()
			.into_iter()
			.find(outside, |package| package.name == GROUP)
			.await
	})
	.expect("External Agent package declaration");
	assert_eq!(pkg.bundle.id, "aidash.bundle.external_agent");
	let [entry] = pkg.operations.as_slice() else {
		panic!("External Agent package must have one tool");
	};
	assert_eq!(entry.id, format!("aidash.{TOOL}"));
	let descriptor: ToolDescriptor = serde_json::from_value(entry.config.clone()).unwrap();
	assert_eq!(descriptor.provider, PROVIDER);
	assert_eq!(descriptor.operation, TOOL);
	assert!(!DEFAULT_TOOLS.contains(&TOOL));
	assert!(!REQUIRED_TOOLS.contains(&TOOL));
	assert!(requires_runner(TOOL));

	let contract = builtin_contract(TOOL).unwrap();
	assert_eq!(contract.reach, ToolReach::Never);
	assert_eq!(contract.disclosure, DisclosureBoundary::External);
	assert_eq!(contract.behavior.effect, ToolEffect::Idempotent);
	assert_eq!(contract.behavior.continuation, Continuation::Operation);
	assert!(contract.behavior.tool_call_approval);
	assert!(contract.replay_safe());

	let mandatory = entry.schema["required"].as_array().unwrap();
	for property in [
		"source",
		"direction",
		"harness",
		"selection_reason",
		"prompt",
	] {
		assert!(mandatory.contains(&json!(property)));
	}
	assert_eq!(
		entry.schema["properties"]["harness"]["enum"],
		json!(["claude_code", "codex", "antigravity"])
	);
}
