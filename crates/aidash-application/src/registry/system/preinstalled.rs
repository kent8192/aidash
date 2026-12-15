//! Release-owned remote MCP operations. The inventory is an allowlist: runtime
//! discovery cannot add operations to it. See docs/operations/preinstalled-connectors.md.
use super::*;
use aidash_domain::tool::{
	SecretOwner, ToolConfig, ToolEffect,
	preinstalled::mcp_effect,
	providers::{ToolDescriptor, ToolTier},
};
use serde_json::Value;

const EXA: &str = "https://mcp.exa.ai/mcp";
const PARALLEL: &str = "https://mcp.parallel.ai/mcp";
const PERPLEXITY: &str = "https://api.perplexity.ai/mcp";
const GITHUB: &str = "https://api.githubcopilot.com/mcp/";
const DRIVE: &str = "https://drivemcp.googleapis.com/mcp/v1";
const GMAIL: &str = "https://gmailmcp.googleapis.com/mcp/v1";
const CALENDAR: &str = "https://calendarmcp.googleapis.com/mcp/v1";
const SLACK: &str = "https://mcp.slack.com/mcp";
const NOTION: &str = "https://mcp.notion.com/mcp";

const DRIVE_READ: &[&str] = &["https://www.googleapis.com/auth/drive.readonly"];
const GMAIL_READ: &[&str] = &["https://www.googleapis.com/auth/gmail.readonly"];
const GMAIL_DRAFT: &[&str] = &["https://www.googleapis.com/auth/gmail.drafts.create"];
const CALENDAR_READ: &[&str] = &["https://www.googleapis.com/auth/calendar.events.readonly"];
const SLACK_PUBLIC_READ: &[&str] = &["search:read.public"];

struct Operation {
	alias: &'static str,
	name: &'static str,
	description: &'static str,
	read_only_hint: Option<bool>,
	properties: Value,
	required: &'static [&'static str],
	scopes: &'static [&'static str],
}

pub(super) fn entries(node: &str) -> Result<Vec<Entry>> {
	let mut entries = Vec::new();
	for (endpoint, secret, secret_owner, operations) in [
		(EXA, Some("exa_mcp_key"), SecretOwner::Any, exa()),
		(
			PARALLEL,
			Some("parallel_mcp_key"),
			SecretOwner::Any,
			parallel(),
		),
		(
			PERPLEXITY,
			Some("perplexity_mcp_key"),
			SecretOwner::Any,
			perplexity(),
		),
		// GitHub PATs grant repository access for one person rather than a shared Tenant slot.
		(
			GITHUB,
			Some("github_mcp_token"),
			SecretOwner::Personal,
			github(),
		),
		(DRIVE, None, SecretOwner::Any, drive()),
		(GMAIL, None, SecretOwner::Any, gmail()),
		(CALENDAR, None, SecretOwner::Any, calendar()),
		(SLACK, None, SecretOwner::Any, slack()),
		(NOTION, None, SecretOwner::Any, notion()),
	] {
		for operation in operations {
			let descriptor = ToolDescriptor {
				registry_deployment: node.into(),
				provider: "integration.mcp@1".into(),
				operation: "invoke".into(),
				default_alias: operation.alias.into(),
				tier: ToolTier::Preinstalled,
				narrow: Default::default(),
				lifecycle: None,
				transport: Some(ToolConfig::Mcp {
					endpoint: endpoint.into(),
					tool_name: operation.name.into(),
					replay: match mcp_effect(operation.read_only_hint) {
						ToolEffect::ReadOnly => "read_only",
						_ => "unsafe",
					}
					.into(),
					idempotency_argument: None,
					secret: secret.map(str::to_owned),
					secret_owner,
					scopes: (!operation.scopes.is_empty()).then(|| {
						operation
							.scopes
							.iter()
							.map(|scope| (*scope).into())
							.collect()
					}),
				}),
			};
			entries.push(Entry {
				binding_normalization: None,
				installation: None,
				id: format!("aidash.preinstalled.{}", operation.alias),
				version: "1.0.0".into(),
				kind: "tool".into(),
				name: [("en".into(), operation.alias.into())].into(),
				description: [("en".into(), operation.description.into())].into(),
				capabilities: vec![operation.alias.into()],
				tags: vec!["preinstalled".into()],
				languages: vec![],
				schema: json!({
					"type": "object",
					"properties": operation.properties,
					"required": operation.required,
					"additionalProperties": false,
				}),
				config: serde_json::to_value(descriptor)?,
			});
		}
	}
	Ok(entries)
}

fn exa() -> Vec<Operation> {
	vec![Operation {
		alias: "exa_search",
		name: "web_search_exa",
		description: "Search the web with Exa. Describe the page you want to find.",
		read_only_hint: Some(true),
		properties: json!({"query":{"type":"string"}, "numResults":{"type":"integer"}}),
		required: &["query"],
		scopes: &[],
	}]
}

fn parallel() -> Vec<Operation> {
	vec![Operation {
		alias: "parallel_search",
		name: "web_search",
		description: "Search the web with Parallel. Give the search objective and short keyword queries.",
		read_only_hint: Some(true),
		properties: json!({
			"objective":{"type":"string"},
			"search_queries":{"type":"array","items":{"type":"string"}},
		}),
		required: &["objective", "search_queries"],
		scopes: &[],
	}]
}

fn perplexity() -> Vec<Operation> {
	vec![Operation {
		alias: "perplexity_search",
		name: "perplexity_search",
		description: "Search the web with Perplexity and return ranked source excerpts.",
		read_only_hint: Some(true),
		properties: json!({"query":{"type":"string"}, "max_results":{"type":"integer"}}),
		required: &["query"],
		scopes: &[],
	}]
}

fn github() -> Vec<Operation> {
	vec![
		Operation {
			alias: "github_search_repositories",
			name: "search_repositories",
			description: "Find GitHub repositories using GitHub's repository search syntax.",
			read_only_hint: Some(true),
			properties: json!({"query":{"type":"string"}, "page":{"type":"integer"}, "perPage":{"type":"integer"}}),
			required: &["query"],
			scopes: &[],
		},
		Operation {
			alias: "github_get_file_contents",
			name: "get_file_contents",
			description: "Read a file or list a directory in a GitHub repository accessible to you.",
			read_only_hint: Some(true),
			properties: json!({
				"owner":{"type":"string"}, "repo":{"type":"string"}, "path":{"type":"string"},
				"ref":{"type":"string"},
			}),
			required: &["owner", "repo"],
			scopes: &[],
		},
	]
}

fn drive() -> Vec<Operation> {
	vec![
		Operation {
			alias: "google_drive_search_files",
			name: "search_files",
			description: "Search files in Google Drive using Drive query syntax.",
			read_only_hint: Some(true),
			properties: json!({"query":{"type":"string"}, "pageToken":{"type":"string"}}),
			required: &[],
			scopes: DRIVE_READ,
		},
		Operation {
			alias: "google_drive_read_file",
			name: "read_file_content",
			description: "Read a Google Drive file as text by file ID.",
			read_only_hint: Some(true),
			properties: json!({"fileId":{"type":"string"}, "includeComments":{"type":"boolean"}}),
			required: &["fileId"],
			scopes: DRIVE_READ,
		},
	]
}

fn gmail() -> Vec<Operation> {
	// Each definition dispatches one fixed remote name. There is no generic
	// operation for selecting an arbitrary Gmail tool at call time.
	vec![
		Operation {
			alias: "gmail_search_threads",
			name: "search_threads",
			description: "Search your Gmail threads using Gmail search syntax.",
			read_only_hint: Some(true),
			properties: json!({"query":{"type":"string"}, "pageToken":{"type":"string"}}),
			required: &[],
			scopes: GMAIL_READ,
		},
		Operation {
			alias: "gmail_get_thread",
			name: "get_thread",
			description: "Read a Gmail thread by its thread ID.",
			read_only_hint: Some(true),
			properties: json!({"threadId":{"type":"string"}}),
			required: &["threadId"],
			scopes: GMAIL_READ,
		},
		Operation {
			alias: "gmail_get_message",
			name: "get_message",
			description: "Read a Gmail message by its message ID.",
			read_only_hint: Some(true),
			properties: json!({"messageId":{"type":"string"}}),
			required: &["messageId"],
			scopes: GMAIL_READ,
		},
		Operation {
			alias: "gmail_list_drafts",
			name: "list_drafts",
			description: "List your Gmail drafts, optionally filtered by a Gmail search query.",
			read_only_hint: Some(true),
			properties: json!({"query":{"type":"string"}, "pageToken":{"type":"string"}}),
			required: &[],
			scopes: GMAIL_READ,
		},
		Operation {
			alias: "gmail_get_draft",
			name: "get_draft",
			description: "Read a Gmail draft by its draft ID.",
			read_only_hint: Some(true),
			properties: json!({"draftId":{"type":"string"}}),
			required: &["draftId"],
			scopes: GMAIL_READ,
		},
		Operation {
			alias: "gmail_create_draft",
			name: "create_draft",
			description: "Save a Gmail draft or a draft reply. For a draft reply, include the original message ID.",
			read_only_hint: Some(false),
			properties: json!({
				"to":{"type":"array","items":{"type":"string"}},
				"cc":{"type":"array","items":{"type":"string"}},
				"bcc":{"type":"array","items":{"type":"string"}},
				"subject":{"type":"string"}, "body":{"type":"string"},
				"replyToMessageId":{"type":"string"},
			}),
			required: &[],
			scopes: GMAIL_DRAFT,
		},
	]
}

fn calendar() -> Vec<Operation> {
	vec![
		Operation {
			alias: "google_calendar_search_events",
			name: "search_events",
			description: "Search for events in Google Calendar.",
			read_only_hint: Some(true),
			properties: json!({"query":{"type":"string"}, "pageToken":{"type":"string"}}),
			required: &["query"],
			scopes: CALENDAR_READ,
		},
		Operation {
			alias: "google_calendar_list_events",
			name: "list_events",
			description: "List upcoming events or events in an RFC 3339 time range. Supply a calendar ID to select a calendar.",
			read_only_hint: Some(true),
			properties: json!({
				"calendarId":{"type":"string"}, "startTime":{"type":"string"},
				"endTime":{"type":"string"}, "pageToken":{"type":"string"},
			}),
			required: &[],
			scopes: CALENDAR_READ,
		},
	]
}

fn slack() -> Vec<Operation> {
	vec![Operation {
		alias: "slack_search_public",
		name: "slack_search_public",
		description: "Search messages in public Slack channels using Slack's search syntax.",
		read_only_hint: None,
		properties: json!({"query":{"type":"string"}, "cursor":{"type":"string"}}),
		required: &["query"],
		scopes: SLACK_PUBLIC_READ,
	}]
}

fn notion() -> Vec<Operation> {
	vec![
		Operation {
			alias: "notion_search",
			name: "notion-search",
			description: "Search Notion for pages and databases by topic or title.",
			read_only_hint: None,
			properties: json!({"query":{"type":"string"}}),
			required: &["query"],
			scopes: &[],
		},
		Operation {
			alias: "notion_fetch",
			name: "notion-fetch",
			description: "Read a Notion page or database by URL or ID.",
			read_only_hint: None,
			properties: json!({"id":{"type":"string"}}),
			required: &["id"],
			scopes: &[],
		},
	]
}
