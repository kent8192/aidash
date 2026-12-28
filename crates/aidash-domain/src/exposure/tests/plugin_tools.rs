use super::*;
use crate::agent_plugin::{
	ListedTool, Listing, PluginSettings, ServerSettings, fixtures::reference, pin, schema_digest,
};
use crate::tool::KnowledgeRefusal;

const PLUGIN: &str = "acme-tools";

fn listed(names: &[&str]) -> Listing {
	Listing::Listed(
		names
			.iter()
			.map(|name| ListedTool {
				name: (*name).to_owned(),
				description: Some(format!("Does {name}.")),
				input_schema: json!({"type": "object", "properties": {"q": {"type": "string"}}}),
			})
			.collect(),
	)
}

fn pinned(exposure: Option<BindingExposure>, names: &[&str]) -> PluginTools {
	let plugin = reference(PLUGIN, &[]);
	let docs = ServerName::try_from("docs".to_owned()).unwrap();
	let settings: PluginSettings = [(
		plugin.name.clone(),
		[(
			docs.clone(),
			ServerSettings {
				exposure,
				..Default::default()
			},
		)]
		.into(),
	)]
	.into();
	let listings = [((plugin.name.clone(), docs), listed(names))].into();
	pin(&[plugin], &settings, &listings, &BTreeSet::new())
}

/// Dispatch advertises a pinned tool under its alias, like any other bound tool.
fn advertised(run: &mut Run, pinned: &PluginTools) {
	for tool in pinned.servers.iter().flat_map(|server| &server.tools) {
		run.specs.insert(
			tool.alias.clone(),
			ToolSpec {
				name: tool.alias.clone(),
				description: tool.description.clone(),
				parameters: tool.input_schema.clone(),
			},
		);
	}
}

fn with_plugins(run: &mut Run, pinned: &PluginTools) -> Vec<Capability> {
	advertised(run, pinned);
	catalog(&run.snapshot(), &run.specs, &[], Some(pinned)).unwrap()
}

#[test]
fn a_plugin_tool_is_found_and_loaded_like_a_registry_tool() {
	let mut run = Run::default();
	run.mandatory();
	let pinned = pinned(None, &["search"]);
	let catalog = with_plugins(&mut run, &pinned);
	let alias = "acme-tools__docs__search";
	let state = ExposureState::default();

	let before = select(&catalog, &state);
	let found = search(&catalog, &state, "search", None).unwrap();
	let output = load(&catalog, &state, alias, None, 1).unwrap();
	let after = select(&catalog, &applied(&state, &output));

	assert!(!before.tools.contains(alias));
	assert!(
		before
			.index
			.contains(&format!("{alias} [tool]: Does search."))
	);
	assert_eq!(found["results"][0]["alias"], alias);
	assert_eq!(found["results"][0]["loaded"], false);
	assert_eq!(output["status"], "loaded");
	assert!(after.tools.contains(alias));
	assert_eq!(
		describe(&catalog, alias).unwrap()["identity"],
		json!({"agent_plugin_tool": {"plugin": PLUGIN, "server": "docs", "tool": "search"}})
	);
}

#[test]
fn a_changed_digest_is_refused_when_loading_a_plugin_tool() {
	let mut run = Run::default();
	run.mandatory();
	let catalog = with_plugins(&mut run, &pinned(None, &["search"]));

	assert_eq!(
		load(
			&catalog,
			&ExposureState::default(),
			"acme-tools__docs__search",
			Some(&schema_digest(&json!({}))),
			1,
		),
		Err(Error::ToolRefused(
			KnowledgeRefusal::CapabilityChanged.boxed()
		))
	);
}

#[test]
fn an_eager_plugin_tool_is_selected_like_an_eager_binding() {
	let mut run = Run::default();
	run.mandatory()
		.tool("lookup", "Lookup", 0)
		.eager("tool", "lookup");
	let pinned = pinned(Some(BindingExposure::Eager), &["search"]);
	let catalog = with_plugins(&mut run, &pinned);
	let alias = "acme-tools__docs__search";

	assert!(capability(&catalog, alias).eager);
	assert!(capability(&catalog, "lookup").eager);
	let state = ExposureState::default();
	let selection = select(&catalog, &state);
	assert!(selection.tools.contains(alias) && selection.tools.contains("lookup"));
	assert!(!selection.index.contains(alias));
	let digest = capability(&catalog, alias).digest.clone();
	assert_eq!(
		load(&catalog, &state, alias, Some(&digest), 2).unwrap()["status"],
		"already_loaded"
	);
}
