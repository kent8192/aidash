use crate::fixtures::*;
use aidash_domain::{
	agent_plugin::{
		AgentPluginRef, Component, ListedTool, Listing, LoadedPlugin, MCP_SCHEMA, PLUGIN_SCHEMA,
		PluginData, PluginFile, PluginSource, WorkspacePlugin,
		check::{Problem, Required, Trial, TrialCall, check},
		load, require_enabled, tree_digest,
	},
	artifact::ArtifactFile,
	digest::raw_hex_sha256,
	task::Actor,
};
use serde_json::json;

fn file(path: &str, text: &str) -> PluginFile {
	PluginFile {
		path: path.into(),
		bytes: text.as_bytes().to_vec(),
	}
}

fn package() -> (LoadedPlugin, WorkspacePlugin) {
	let task = task();
	let (run, authority) = working(&task, 1, at(0));
	let files = [
		file(
			"plugin.json",
			&json!({"$schema": PLUGIN_SCHEMA, "name":"reports"}).to_string(),
		),
		file(
			"skills/compare/SKILL.md",
			"---\nname: compare\ndescription: Compare reports.\n---\n\nCompare two reports.\n",
		),
		file(
			"mcp.json",
			&json!({"$schema": MCP_SCHEMA, "mcpServers": {
				"docs":{"type":"streamable-http","url":"https://docs.example.com/mcp"},
				"legacy":{"type":"sse","url":"https://legacy.example.com/sse"}
			}})
			.to_string(),
		),
	];
	let mut new = new_artifact(0xA0, "package");
	new.sha256 = tree_digest(&files);
	new.size_bytes = files.iter().map(|f| f.bytes.len() as i64).sum();
	new.files_manifest = Some(
		files
			.iter()
			.map(|f| ArtifactFile {
				path: f.path.clone(),
				size_bytes: f.bytes.len() as i64,
				sha256: raw_hex_sha256(&f.bytes),
			})
			.collect(),
	);
	let artifact = publish(new, None, &task, (&run, &authority), at(0));
	let source = PluginSource::of_artifact(task.workspace_id, &artifact, &files).unwrap();
	assert!(PluginSource::of_artifact(personal_workspace(OWNER).id, &artifact, &files).is_err());
	let loaded = load(&files).unwrap();
	let plugin = WorkspacePlugin::pin(
		id(0xA3),
		task.workspace_id,
		AgentPluginRef::of(&loaded, &source),
		Actor::Run(&run, &authority),
		at(0),
	)
	.unwrap();
	(loaded, plugin)
}

#[test]
fn artifact_sourced_plugin_isolated_check() {
	let (loaded, mut plugin) = package();
	let wanted = plugin.package.clone();
	assert_eq!(wanted.skills, ["compare"]);
	let server = loaded.servers.keys().next().unwrap().clone();
	let call = TrialCall {
		server: server.clone(),
		tool: "list".into(),
		arguments: json!({}),
	};
	let mut trial = Trial::default();
	trial.listed.insert(
		server,
		Listing::Listed(vec![ListedTool {
			name: "list".into(),
			description: None,
			input_schema: json!({"type":"object"}),
		}]),
	);
	let mut required = Required::everything(&loaded, vec![call.clone()]);
	let test =
		|required: &Required, trial: &Trial| check(&loaded, &wanted.source, required, trial, at(1));
	let failed = test(&required, &trial);
	assert!(
		failed
			.problems
			.iter()
			.any(|p| matches!(p, Problem::NotCalled { .. }))
	);
	trial.called.push((call, Ok(())));
	assert!(
		matches!(&test(&required,&trial).problems[..],[Problem::Skipped{component:Component::Server(server),..}] if server=="legacy")
	);
	required
		.components
		.remove(&Component::Server("legacy".into()));
	let report = test(&required, &trial);
	assert!(report.passed(), "{report:?}");
	plugin.checked(report).unwrap();
	let enabled = |plugin: &WorkspacePlugin, wanted| {
		require_enabled(std::slice::from_ref(plugin), task().workspace_id, wanted).is_ok()
	};
	assert!(!enabled(&plugin, &wanted));
	plugin.save_and_enable(owner(), at(2)).unwrap();
	assert!(enabled(&plugin, &wanted));
	let mut changed = wanted.clone();
	changed.servers.clear();
	assert!(!enabled(&plugin, &changed));
	plugin.disable(owner(), at(3)).unwrap();
	assert!(!enabled(&plugin, &wanted));
}

#[test]
fn plugin_persistent_data_opt_in() {
	let (_, mut plugin) = package();
	let (run, authority) = working(&task(), 2, at(1));
	let actor = Actor::Run(&run, &authority);
	let files = [file("last.txt", "last report")];
	let save = |current: Option<&PluginData>, plugin: &WorkspacePlugin, agent: &str, expected| {
		PluginData::save(current, plugin, agent, actor, expected, &files, at(1))
	};
	plugin.save_and_enable(owner(), at(1)).unwrap();
	assert!(save(None, &plugin, "reader", 0).is_err());
	plugin.keep_data(owner(), true, at(1)).unwrap();
	assert!(save(None, &plugin, "other", 0).is_err());
	let stored = save(None, &plugin, "reader", 0).unwrap();
	assert_eq!(stored.files().unwrap(), files);
	assert!(save(Some(&stored), &plugin, "reader", 0).is_err());
	let mut foreign = stored.clone();
	foreign.workspace_id = personal_workspace(OWNER).id;
	assert!(save(Some(&foreign), &plugin, "reader", 1).is_err());
	let mut updated = save(Some(&stored), &plugin, "reader", 1).unwrap();
	assert_eq!(updated.version, 2);
	updated.payload_sha256 = digest_of("other");
	assert!(updated.files().is_none());
}
