//! ADR 0286: a Plugin that an Agent made is tested in its Workspace, copied into the Tenant
//! Registry and used by the Agents of every Workspace.
use crate::fixtures::*;
use aidash_domain::{
	Error, ForbiddenReason,
	agent_plugin::{
		AgentPluginRef, Component, ListedTool, Listing, LoadedPlugin, MCP_SCHEMA, PLUGIN_SCHEMA,
		PluginData, PluginFile, PluginSource, PluginUse, PromotedArtifact, TenantPlugin,
		check::{Problem, Required, Trial, TrialCall, check},
		load, require_enabled, tree_digest,
	},
	artifact::{Artifact, ArtifactFile},
	digest::raw_hex_sha256,
	task::Actor,
	tenant::TenantRole,
	workspace::Workspace,
};
use serde_json::json;

fn file(path: &str, text: &str) -> PluginFile {
	PluginFile {
		path: path.into(),
		bytes: text.as_bytes().to_vec(),
	}
}

/// A package that a Run of the Task published.
fn published() -> (Artifact, Vec<PluginFile>) {
	let task = task();
	let (run, authority) = working(&task, 1, at(0));
	let files = vec![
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
	(artifact, files)
}

fn package() -> (LoadedPlugin, TenantPlugin) {
	let (artifact, files) = published();
	let copy = PromotedArtifact::copy(owner(), &artifact, &files).unwrap();
	let plugin = TenantPlugin::promote(id(0xA5), owner().tenant(), copy, at(0)).unwrap();
	(load(&files).unwrap(), plugin)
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
	let enabled = |plugin: &TenantPlugin, wanted| {
		require_enabled(std::slice::from_ref(plugin), shared_tenant().id, wanted).is_ok()
	};
	// A passed test enables nothing, and neither does a Member.
	assert!(!enabled(&plugin, &wanted));
	assert_eq!(
		plugin
			.save_and_enable(requester().tenant(), at(2))
			.unwrap_err(),
		Error::ForbiddenBecause(ForbiddenReason::AdministratorOnly)
	);
	plugin.save_and_enable(owner().tenant(), at(2)).unwrap();
	assert!(enabled(&plugin, &wanted));
	let mut changed = wanted.clone();
	changed.servers.clear();
	assert!(!enabled(&plugin, &changed));
	let elsewhere = personal_tenant(OWNER).id;
	assert!(require_enabled(std::slice::from_ref(&plugin), elsewhere, &wanted).is_err());
	plugin.disable(owner().tenant(), at(3)).unwrap();
	assert!(!enabled(&plugin, &wanted));
}

/// The Registry shows a copied package to the whole Tenant. So it takes an Administrator who can
/// read the Workspace of the Artifact, and the copy has to be the published files.
#[test]
fn an_artifact_enters_the_registry_only_as_a_checked_copy_by_an_administrator() {
	let (artifact, files) = published();
	let copy = |by| PromotedArtifact::copy(by, &artifact, &files);
	assert_eq!(
		copy(requester()).unwrap_err(),
		Error::ForbiddenBecause(ForbiddenReason::AdministratorOnly)
	);
	let administrator = access(id(0xA4), TenantRole::Administrator);
	let promoted = copy(administrator).unwrap();
	assert_eq!(promoted.digest(), artifact.sha256);
	let mut changed = files.clone();
	changed[1].bytes.push(b' ');
	assert!(PromotedArtifact::copy(owner(), &artifact, &changed).is_err());

	// Naming the Artifact is not enough: nobody would have read its files.
	let task = task();
	let source = PluginSource::of_artifact(task.workspace_id, &artifact, &files).unwrap();
	let named = AgentPluginRef::of(&load(&files).unwrap(), &source);
	assert_eq!(
		TenantPlugin::pin(id(0xA5), owner().tenant(), named.clone(), at(0)).unwrap_err(),
		Error::ForbiddenBecause(ForbiddenReason::NotGranted)
	);
	// One Tenant's Artifacts are not another's.
	let elsewhere = role_in(&personal_tenant(OWNER), OWNER, TenantRole::Owner);
	assert_eq!(
		TenantPlugin::promote(id(0xA5), elsewhere, promoted.clone(), at(0)).unwrap_err(),
		Error::ForbiddenBecause(ForbiddenReason::WrongScope)
	);
	let plugin = TenantPlugin::promote(id(0xA5), owner().tenant(), promoted, at(0)).unwrap();
	assert_eq!((&plugin.package, plugin.enabled), (&named, false));
}

/// One Plugin serves every Workspace of the Tenant, and what it keeps stays with one Agent in one
/// of them.
#[test]
fn plugin_persistent_data_opt_in() {
	let (_, mut plugin) = package();
	let (run, authority) = working(&task(), 2, at(1));
	let actor = Actor::Run(&run, &authority);
	let files = [file("last.txt", "last report")];
	let here = shared_workspace();
	let save = |current: Option<&PluginData>,
	            plugin: &TenantPlugin,
	            workspace: &Workspace,
	            agent,
	            expected| {
		let place = PluginUse::of(plugin, workspace, agent)?;
		PluginData::save(current, place, actor, expected, &files, at(1))
	};
	plugin.save_and_enable(owner().tenant(), at(1)).unwrap();
	assert!(save(None, &plugin, &here, "reader", 0).is_err());
	plugin.keep_data(owner().tenant(), true, at(1)).unwrap();
	let stored = save(None, &plugin, &here, "reader", 0).unwrap();
	assert_eq!(stored.files().unwrap(), files);
	assert_eq!(
		(
			stored.workspace_id,
			stored.agent_id.as_str(),
			stored.plugin_id
		),
		(here.id, "reader", plugin.id)
	);
	// A Run saves for its own Agent in its own Workspace alone.
	assert!(save(None, &plugin, &here, "other", 0).is_err());
	assert!(save(None, &plugin, &sibling_workspace(), "reader", 0).is_err());
	assert!(save(None, &plugin, &personal_workspace(OWNER), "reader", 0).is_err());

	assert!(save(Some(&stored), &plugin, &here, "reader", 0).is_err());
	let mut foreign = stored.clone();
	foreign.workspace_id = sibling_workspace().id;
	assert!(save(Some(&foreign), &plugin, &here, "reader", 1).is_err());
	let mut updated = save(Some(&stored), &plugin, &here, "reader", 1).unwrap();
	assert_eq!(updated.version, 2);
	updated.payload_sha256 = digest_of("other");
	assert!(updated.files().is_none());
}
