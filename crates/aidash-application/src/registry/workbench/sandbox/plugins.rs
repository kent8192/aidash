//! A test offers the tools of its Agent's remote plugin servers from one listing made after reserving
//! admission. The session answers them only from fixtures, so no server is called after that.
use crate::{
	plugin_tools::{Listings, list_servers},
	ports::tools::PluginSessions,
};
use aidash_domain::{
	agent_plugin::{Component, PluginTools, Reason},
	registry::{bindings::AgentBindings, workbench::Draft},
};
use std::sync::Arc;
use uuid::Uuid;

/// The Agent definition a draft holds, when it parses and takes in a plugin with a remote server.
/// A draft that does not parse is for admission to refuse.
pub(super) fn remote_plugins(draft: &Draft) -> Option<AgentBindings> {
	let agent: AgentBindings =
		AgentBindings::from_stored(draft.entry.get("config")?.clone()).ok()?;
	agent
		.agent_plugins
		.iter()
		.any(|plugin| {
			plugin
				.servers
				.values()
				.any(|server| matches!(server, aidash_domain::agent_plugin::McpServer::Remote(_)))
		})
		.then_some(agent)
}

/// Each remote listing waits up to 15 s. Admission commits a reserved slot and releases
/// its locks before listing. The answers
/// are pinned only after authority and the draft revision are checked again. The listing's sessions
/// end before this returns.
pub(super) async fn list(
	outside: &mut crate::OutsideTx,
	sessions: &Arc<dyn PluginSessions>,
	agent: &AgentBindings,
) -> Listings {
	// Listing uses a temporary key; it never creates a retained execution session.
	let listing = Uuid::new_v4();
	let listed = list_servers(outside, sessions, listing, agent).await;
	sessions.close(outside, listing).await;
	listed
}

/// One line telling the model which plugin servers contribute no tools to this test.
pub(super) fn note(pinned: &PluginTools) -> Option<String> {
	let unavailable: Vec<String> = pinned
		.findings
		.iter()
		.filter(|entry| entry.finding.reason == Reason::ServerUnavailable)
		.filter_map(|entry| match &entry.finding.component {
			Component::Server(server) => Some(format!("{}/{server}", entry.plugin.as_str())),
			_ => None,
		})
		.collect();
	(!unavailable.is_empty()).then(|| {
		format!(
			"\nSandbox: the tools of the plugin servers {} are unavailable in this test.\n",
			unavailable.join(", ")
		)
	})
}
