//! What a test of a Plugin in isolation has shown (ADR 0289).
//!
//! A package that loads may have lost a part: a Skill with a broken header is skipped, and the rest
//! goes on. So the test is told what the workflow needs, and fails without it. The report is an
//! observation about one copy. Nothing here enables the Plugin or gives it anything.
use super::{
	AgentPluginRef, Component, Finding, Listing, LoadedPlugin, Outcome, PluginSettings,
	PluginSource, PluginTools, Reason, ServerName, pin,
};
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

/// What the workflow needs from the package.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Required {
	/// Skills by directory and servers by name.
	pub components: BTreeSet<Component>,
	/// Calls that have to come back. A server that is needed needs at least one: that it answers
	/// says nothing about its tools.
	#[serde(default)]
	pub calls: Vec<TrialCall>,
}

/// One call of a tool of the package.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TrialCall {
	pub server: ServerName,
	/// The server's own name for the tool.
	pub tool: String,
	pub arguments: Value,
}

impl Required {
	/// Everything the package declares, what was skipped included.
	pub fn everything(plugin: &LoadedPlugin, calls: Vec<TrialCall>) -> Self {
		let skills = plugin.skills.iter().map(|skill| &skill.directory);
		let servers = plugin.servers.keys().map(ServerName::to_string);
		let skipped = plugin
			.findings
			.iter()
			.filter(|finding| finding.outcome == Outcome::Skipped)
			.map(|finding| finding.component.clone());
		Self {
			components: skills
				.cloned()
				.map(Component::Skill)
				.chain(servers.map(Component::Server))
				.chain(skipped)
				.collect(),
			calls,
		}
	}
}

/// What the isolated environment saw.
#[derive(Debug, Clone, Default)]
pub struct Trial {
	/// How each server answered the handshake and the listing.
	pub listed: BTreeMap<ServerName, Listing>,
	/// Each call that was made, with the cause where it failed.
	pub called: Vec<(TrialCall, std::result::Result<(), String>)>,
}

/// Why the workflow cannot rely on the package.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "problem", rename_all = "snake_case")]
pub enum Problem {
	/// The package has it, and it was left out.
	Skipped {
		component: Component,
		reason: Reason,
		detail: String,
	},
	/// The package does not have it.
	Missing {
		component: Component,
	},
	/// The server did not start, or did not answer the handshake or the listing.
	Unreachable {
		server: String,
		cause: String,
	},
	/// The server answers and nothing shows that a tool of it works.
	Untried {
		server: String,
	},
	/// The server does not list the tool, or lists it in a form no Run can use.
	NoTool {
		server: String,
		tool: String,
	},
	NotCalled {
		server: String,
		tool: String,
	},
	CallFailed {
		server: String,
		tool: String,
		cause: String,
	},
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CheckReport {
	/// The copy that was tested. The report says nothing about any other.
	pub digest: String,
	/// Every part that was ignored or left out, needed or not.
	pub findings: Vec<Finding>,
	pub problems: Vec<Problem>,
	pub checked_at: DateTime<Utc>,
}

impl CheckReport {
	pub fn passed(&self) -> bool {
		self.problems.is_empty()
	}
}

/// Judge what `trial` saw of `plugin` against what the workflow needs.
pub fn check(
	plugin: &LoadedPlugin,
	source: &PluginSource,
	required: &Required,
	trial: &Trial,
	now: DateTime<Utc>,
) -> CheckReport {
	let tools = tools_of_a_run(plugin, source, trial);
	let mut problems = Vec::new();
	let called = required
		.calls
		.iter()
		.map(|call| Component::Server(call.server.to_string()));
	let needed: BTreeSet<Component> = required.components.iter().cloned().chain(called).collect();
	for component in needed {
		if let Some(skipped) = plugin
			.findings
			.iter()
			.find(|f| f.outcome == Outcome::Skipped && f.component == component)
		{
			problems.push(Problem::Skipped {
				component,
				reason: skipped.reason,
				detail: skipped.detail.clone(),
			});
			continue;
		}
		match component {
			Component::Manifest | Component::Mcp => {}
			Component::Skill(ref directory) => {
				if !plugin.skills.iter().any(|s| s.directory == *directory) {
					problems.push(Problem::Missing { component });
				}
			}
			Component::Server(ref server) => {
				if !plugin.servers.keys().any(|s| s.as_str() == server) {
					problems.push(Problem::Missing { component });
				} else if let Some(cause) = unreachable(&tools, server) {
					problems.push(Problem::Unreachable {
						server: server.clone(),
						cause,
					});
				} else if !required.calls.iter().any(|c| c.server.as_str() == server) {
					problems.push(Problem::Untried {
						server: server.clone(),
					});
				}
			}
		}
	}
	for call in &required.calls {
		let Some(pinned) = tools.servers.iter().find(|s| s.server == call.server) else {
			// Said above, once for the server.
			continue;
		};
		let (server, tool) = (call.server.to_string(), call.tool.clone());
		if !pinned.tools.iter().any(|t| t.name == call.tool) {
			problems.push(Problem::NoTool { server, tool });
			continue;
		}
		match trial.called.iter().find(|(made, _)| made == call) {
			Some((_, Ok(()))) => {}
			Some((_, Err(cause))) => problems.push(Problem::CallFailed {
				server,
				tool,
				cause: cause.clone(),
			}),
			None => problems.push(Problem::NotCalled { server, tool }),
		}
	}
	let mut findings = plugin.findings.clone();
	findings.extend(tools.findings.into_iter().map(|f| f.finding));
	CheckReport {
		digest: plugin.digest.clone(),
		findings,
		problems,
		checked_at: now,
	}
}

/// What a Run of an Agent with this Plugin would have to work with: the same rules pin the tools
/// here and there.
fn tools_of_a_run(plugin: &LoadedPlugin, source: &PluginSource, trial: &Trial) -> PluginTools {
	let listed = trial
		.listed
		.iter()
		.map(|(server, listing)| {
			(
				(plugin.manifest.name.clone(), server.clone()),
				listing.clone(),
			)
		})
		.collect();
	pin(
		&[AgentPluginRef::of(plugin, source)],
		&PluginSettings::new(),
		&listed,
		&BTreeSet::new(),
	)
}

fn unreachable(tools: &PluginTools, server: &str) -> Option<String> {
	tools
		.findings
		.iter()
		.map(|f| &f.finding)
		.find(|f| {
			f.reason == Reason::ServerUnavailable
				&& f.component == Component::Server(server.to_owned())
		})
		.map(|f| f.detail.clone())
}
