use super::*;
use crate::test_support::{PLUGIN_SOURCE, plugin_reference, stored_plugin};
use aidash_domain::{
	agent_plugin::PinnedAgentPlugin,
	registry::{AgentConfig, bindings::BindingOrigin},
};
use rstest::rstest;

fn take_in(catalog: &mut Catalog, config: &mut AgentBindings, plugin: StoredAgentPlugin) {
	config.agent_plugins.push(plugin_reference(&plugin));
	catalog.plugins.insert(plugin.plugin.digest.clone(), plugin);
}

fn exposure(policy: &str) -> Option<Value> {
	(policy == "deferred@1").then(|| json!({"version": "deferred@1"}))
}

fn origin(snapshot: &BindingSnapshot, operation: &str) -> BindingOrigin {
	snapshot
		.bindings
		.iter()
		.find(|binding| binding.identity == QualifiedRef::builtin(NODE, operation))
		.unwrap_or_else(|| panic!("{operation} is not bound"))
		.origin
}

#[rstest]
#[case::deferred("deferred@1", &["skill_asset_read"])]
#[tokio::test]
async fn plugin_skills_are_pinned_and_bring_the_skill_support_tools(
	#[case] policy: &str,
	#[case] support: &[&str],
) {
	let mut catalog = Catalog::new();
	let mut config = agent_config();
	config.exposure = exposure(policy).map(|value| serde_json::from_value(value).unwrap());
	let plugin = stored_plugin(
		"acme-tools",
		&[("lint", "Lint it."), ("deploy", "Ship it.")],
	);
	take_in(&mut catalog, &mut config, plugin.clone());

	let snapshot = snapshot(&mut catalog, &config, false).await.unwrap();

	let skills: Vec<_> = plugin
		.plugin
		.skills
		.iter()
		.map(|skill| skill.attachment(&plugin.plugin.digest, PLUGIN_SOURCE))
		.collect();
	assert_eq!(
		snapshot.agent_plugins,
		[PinnedAgentPlugin {
			digest: plugin.plugin.digest.clone(),
			skills: skills.clone(),
		}]
	);
	for operation in support {
		assert_eq!(origin(&snapshot, operation), BindingOrigin::SkillSupport);
	}
	let settings = AgentConfig::from_snapshot(&snapshot).unwrap();
	assert_eq!(
		serde_json::to_value(&settings.skill_attachments).unwrap(),
		serde_json::to_value(&skills).unwrap()
	);
	assert!(settings.core_capabilities.skills);
}

#[rstest]
#[case::other_version("other_version")]
#[case::other_source("other_source")]
#[case::other_copy_under_the_digest("other_copy")]
#[tokio::test]
async fn a_copy_that_no_longer_matches_the_definition_conflicts(#[case] change: &str) {
	let mut catalog = Catalog::new();
	let mut config = agent_config();
	let plugin = stored_plugin("acme-tools", &[("lint", "Lint it.")]);
	config.agent_plugins.push(plugin_reference(&plugin));
	let stored = match change {
		"other_version" => {
			let mut stored = plugin.clone();
			stored.plugin.manifest.version = Some("9.9.9".into());
			stored
		}
		"other_source" => StoredAgentPlugin {
			source: "https://github.com/mirror/tools/tree/abcdef".into(),
			..plugin.clone()
		},
		_ => stored_plugin("other-tools", &[("lint", "Lint it.")]),
	};
	catalog.plugins.insert(plugin.plugin.digest.clone(), stored);

	let error = snapshot(&mut catalog, &config, false).await.unwrap_err();

	assert!(
		matches!(&error, Error::Conflict(message) if message == "AGENT_PLUGIN_CHANGED: acme-tools"),
		"{error:?}"
	);
}

struct WithoutPlugins(Catalog);
#[async_trait]
impl BindingCatalog for WithoutPlugins {
	async fn definition(&mut self, reference: &QualifiedRef) -> Result<Entry> {
		self.0.definition(reference).await
	}
	async fn installation(
		&mut self,
		projection: &aidash_domain::registry::Projection,
	) -> Result<()> {
		self.0.installation(projection).await
	}
	async fn source(&mut self, definition: &Entry) -> Result<()> {
		self.0.source(definition).await
	}
}

async fn admit(catalog: &mut WithoutPlugins, config: &AgentBindings) -> Result<BindingSnapshot> {
	resolve(
		catalog,
		&providers(),
		reference("agent"),
		&agent_entry(config),
		false,
	)
	.await
}
