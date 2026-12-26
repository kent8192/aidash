//! The tools a Run pins at its start from the remote MCP servers of its Agent's plugins. [`pin`]
//! is pure: the application lists each server and hands over what came back.
use super::{
	AgentPluginRef, Component, Finding, McpServer, Outcome, PluginName, PluginSettings, Reason,
	ServerName, ServerSettings, model_alias,
	settings::{MAX_TOOL_NAME, valid_tool_name},
};
use crate::agent_result::{Explain, Explanation, Quote, QuoteAuthor, SameCall};
use crate::exposure::BindingExposure;
use crate::{agent_code, statement};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

/// The cause of a stdio server no session listed: no Execution Pod, or no host for stdio sessions.
pub const STDIO_UNAVAILABLE: &str = "stdio_session_unavailable";

/// A tool as an MCP server listed it (`tools/list`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ListedTool {
	pub name: String,
	pub description: Option<String>,
	pub input_schema: Value,
}

/// One tool a Run pinned at its start.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PinnedTool {
	/// The server's own name for the tool.
	pub name: String,
	/// What the model calls it: [`model_alias`] of the plugin, the server and the name.
	pub alias: String,
	pub description: String,
	pub input_schema: Value,
	/// [`schema_digest`] of `input_schema`.
	pub schema_digest: String,
	/// Declared Read-only against exactly this `schema_digest`.
	pub read_only: bool,
	/// The server's settings choose eager exposure.
	pub eager: bool,
}

/// The tools one remote server contributed, tied to the plugin copy that declared it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PinnedServer {
	pub plugin: PluginName,
	/// The [`AgentPluginRef::digest`] of the copy.
	pub digest: String,
	pub server: ServerName,
	pub tools: Vec<PinnedTool>,
}

/// A Run-start finding names its plugin, because [`Finding::component`] only names the server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PluginFinding {
	pub plugin: PluginName,
	pub finding: Finding,
	/// An MCP authentication challenge retained for connection_request and later re-listing.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub connection: Option<ConnectionCause>,
}

/// A server that can contribute tools after the person connects or consents again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "error", rename_all = "snake_case")]
pub enum ConnectionCause {
	ConnectionRequired {
		resource: String,
	},
	ConnectionScopeInsufficient {
		resource: String,
		#[serde(default, skip_serializing_if = "Option::is_none")]
		scope: Option<String>,
	},
}
impl ConnectionCause {
	pub fn resource(&self) -> &str {
		match self {
			Self::ConnectionRequired { resource }
			| Self::ConnectionScopeInsufficient { resource, .. } => resource,
		}
	}
	pub fn code(&self) -> &'static str {
		match self {
			Self::ConnectionRequired { .. } => crate::oauth_connections::CONNECTION_REQUIRED,
			Self::ConnectionScopeInsufficient { .. } => crate::oauth_connections::CONNECTION_SCOPE,
		}
	}
}

/// What the model reads for a call refused for want of a connection. The resource and the scope
/// are the server's words, so they are quoted.
impl Explain for ConnectionCause {
	fn explain(&self) -> Explanation {
		let (code, message) = match self {
			Self::ConnectionRequired { .. } => (
				agent_code!("connection_required"),
				statement!("The call needs a connection that is not in place."),
			),
			Self::ConnectionScopeInsufficient { .. } => (
				agent_code!("connection_scope_insufficient"),
				statement!("The connection does not grant a scope this call needs."),
			),
		};
		let cause = serde_json::to_value(self)
			.map(|cause| cause.to_string())
			.unwrap_or_default();
		Explanation::new(code, message, SameCall::MaySucceed)
			.quoting(Quote::new(QuoteAuthor::Service, cause))
	}
}

/// What a Run pinned at its start: the servers it reached and everything left out.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PluginTools {
	pub servers: Vec<PinnedServer>,
	pub findings: Vec<PluginFinding>,
}

/// A server or tool a Run left out, as its event reports it: names and a reason code, never the
/// finding's detail, which can carry what a server answered.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Skipped<'a> {
	pub plugin: &'a PluginName,
	pub server: &'a str,
	pub reason: Reason,
}

impl PluginTools {
	/// What the Run left out, once per plugin, server and reason, in finding order.
	pub fn skipped(&self) -> Vec<Skipped<'_>> {
		let mut skipped: Vec<Skipped<'_>> = Vec::new();
		for entry in &self.findings {
			let Component::Server(server) = &entry.finding.component else {
				continue;
			};
			if entry.finding.outcome != Outcome::Skipped {
				continue;
			}
			let item = Skipped {
				plugin: &entry.plugin,
				server,
				reason: entry.finding.reason,
			};
			if !skipped.contains(&item) {
				skipped.push(item);
			}
		}
		skipped
	}
}

/// What listing one server produced, as the application hands it over.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub enum Listing {
	Listed(Vec<ListedTool>),
	/// An ordinary typed cause code, never a URL or a response body.
	Unavailable(String),
	/// A resource-bound authentication challenge, without response bodies or credentials.
	Connection(ConnectionCause),
}

pub fn schema_digest(schema: &Value) -> String {
	crate::registry::rules::digest(schema)
}

/// Decides the Run's plugin tools from what each server listed, in plugin order, then server key
/// order, then tool name order. A stdio server is pinned like a remote one once its session in
/// the Run's Execution Pod listed it (ADR 0073); unlisted, it is left out as unavailable. `taken`
/// holds the aliases the Run's Bindings and the reserved names already use.
pub fn pin(
	plugins: &[AgentPluginRef],
	settings: &PluginSettings,
	listed: &BTreeMap<(PluginName, ServerName), Listing>,
	taken: &BTreeSet<String>,
) -> PluginTools {
	let mut pinner = Pinner {
		taken,
		aliases: BTreeSet::new(),
		pinned: PluginTools::default(),
	};
	let unchosen = ServerSettings::default();
	for plugin in plugins {
		for (server, kind) in &plugin.servers {
			let choice = settings
				.get(&plugin.name)
				.and_then(|servers| servers.get(server))
				.unwrap_or(&unchosen);
			match listed.get(&(plugin.name.clone(), server.clone())) {
				Some(Listing::Listed(tools)) => pinner.server(plugin, server, choice, tools),
				Some(Listing::Connection(cause)) => {
					pinner.pinned.findings.push(PluginFinding {
						plugin: plugin.name.clone(),
						finding: Finding::skipped(
							Component::Server(server.to_string()),
							Reason::ServerUnavailable,
							cause.code(),
						),
						connection: Some(cause.clone()),
					});
				}
				Some(Listing::Unavailable(cause)) => pinner.note(
					plugin,
					server,
					Outcome::Skipped,
					Reason::ServerUnavailable,
					cause.clone(),
				),
				None => pinner.note(
					plugin,
					server,
					Outcome::Skipped,
					Reason::ServerUnavailable,
					match kind {
						McpServer::Remote(_) => "not listed",
						McpServer::Stdio(_) => STDIO_UNAVAILABLE,
					}
					.into(),
				),
			}
		}
	}
	pinner.pinned
}

struct Pinner<'a> {
	taken: &'a BTreeSet<String>,
	/// Aliases given to plugin tools of this Run so far.
	aliases: BTreeSet<String>,
	pinned: PluginTools,
}

impl Pinner<'_> {
	fn note(
		&mut self,
		plugin: &AgentPluginRef,
		server: &ServerName,
		outcome: Outcome,
		reason: Reason,
		detail: String,
	) {
		let component = Component::Server(server.to_string());
		let finding = match outcome {
			Outcome::Ignored => Finding::ignored(component, reason, detail),
			Outcome::Skipped => Finding::skipped(component, reason, detail),
		};
		self.pinned.findings.push(PluginFinding {
			plugin: plugin.name.clone(),
			finding,
			connection: None,
		});
	}

	fn server(
		&mut self,
		plugin: &AgentPluginRef,
		server: &ServerName,
		choice: &ServerSettings,
		listed: &[ListedTool],
	) {
		let mut tools: Vec<&ListedTool> = listed.iter().collect();
		tools.sort_by(|a, b| a.name.cmp(&b.name));
		if let Some(allowed) = &choice.tools {
			for wanted in allowed {
				if !tools.iter().any(|tool| &tool.name == wanted) {
					self.note(
						plugin,
						server,
						Outcome::Ignored,
						Reason::ToolNotListed,
						label(wanted),
					);
				}
			}
			tools.retain(|tool| allowed.contains(&tool.name));
		}
		let eager = choice.exposure == Some(BindingExposure::Eager);
		let mut pinned = Vec::new();
		for tool in tools {
			if let Some(why) = refusal(tool) {
				let detail = format!("{}: {why}", label(&tool.name));
				self.note(
					plugin,
					server,
					Outcome::Skipped,
					Reason::ToolInvalid,
					detail,
				);
				continue;
			}
			let alias = model_alias(&plugin.name, server, &tool.name);
			let skipped = if self.taken.contains(&alias) {
				Some(Reason::ReservedAlias)
			} else if self.aliases.contains(&alias) {
				Some(Reason::AliasCollision)
			} else {
				None
			};
			if let Some(reason) = skipped {
				self.note(plugin, server, Outcome::Skipped, reason, label(&tool.name));
				continue;
			}
			self.aliases.insert(alias.clone());
			let digest = schema_digest(&tool.input_schema);
			let read_only = match choice.read_only.iter().find(|d| d.name == tool.name) {
				Some(declared) if declared.schema_digest == digest => true,
				Some(_) => {
					self.note(
						plugin,
						server,
						Outcome::Ignored,
						Reason::ReadOnlyChanged,
						label(&tool.name),
					);
					false
				}
				None => false,
			};
			pinned.push(PinnedTool {
				name: tool.name.clone(),
				alias,
				description: tool.description.clone().unwrap_or_default(),
				input_schema: tool.input_schema.clone(),
				schema_digest: digest,
				read_only,
				eager,
			});
		}
		self.pinned.servers.push(PinnedServer {
			plugin: plugin.name.clone(),
			digest: plugin.digest.clone(),
			server: server.clone(),
			tools: pinned,
		});
	}
}

/// Why a listed tool cannot be pinned, if it cannot.
fn refusal(tool: &ListedTool) -> Option<&'static str> {
	if !valid_tool_name(&tool.name) {
		Some("name")
	} else if !tool.input_schema.is_object() {
		Some("schema_not_object")
	} else if jsonschema::validator_for(&tool.input_schema).is_err() {
		// Check the complete schema before it reaches the model provider or argument validation.
		// External schema retrieval is disabled in this crate.
		Some("schema_invalid")
	} else {
		None
	}
}

/// A tool name as a finding shows it: bounded, without control characters.
fn label(name: &str) -> String {
	name.chars()
		.take(MAX_TOOL_NAME)
		.map(|c| if c.is_control() { '\u{fffd}' } else { c })
		.collect()
}
