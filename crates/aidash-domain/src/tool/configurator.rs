//! Tools reserved for the Tenant Configurator and the local API surface it can call.
use crate::registry::bindings::QualifiedRef;

pub const VERSION: &str = "0.1.1";
pub const PREVIOUS_VERSION: &str = "0.1.0";

// The command providers bring their poll and cancellation operations as lifecycle companions.
pub const SANDBOX: &[&str] = &[
	"shell",
	"code_interpreter",
	// file_save, file_remove, file_copy and file_share were retired with the
	// Working Area (#1176); commands write the Scratch Space directly.
	"outbound_get",
	"apply_patch",
	"process_list",
	"process_log",
	"process_stop",
	// The Agent Browser (ADR 0163), so it creates service keys itself; its tools are
	// `crate::browser::FORWARDED_TOOLS` and the handover, checked by a test.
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
];
/// The version of a Sandboxed operation's current declaration. Working Area
/// removal moved `apply_patch` to 1.1.0; the others stay at 1.0.0.
pub fn sandbox_version(operation: &str) -> &'static str {
	if operation == "apply_patch" {
		"1.1.0"
	} else {
		"1.0.0"
	}
}
pub fn sandbox_operation<'a>(agent: &QualifiedRef, target: &'a QualifiedRef) -> Option<&'a str> {
	let operation = target.id.strip_prefix("aidash.")?;
	(agent.id == crate::identity::tenant_administration::CONFIGURATOR_ID
		&& matches!(agent.version.as_str(), VERSION | PREVIOUS_VERSION)
		&& target.version == sandbox_version(operation)
		&& agent.registry_deployment == target.registry_deployment
		&& (SANDBOX.contains(&operation)
			|| matches!(
				operation,
				"shell_poll" | "shell_cancel" | "python_poll" | "python_cancel"
			)))
	.then_some(operation)
}

pub const TOOLS: &[&str] = &[
	"aidash_api",
	"aidash_api_catalog",
	"tenant_overview",
	"scratch_space_configure",
	"node_update",
	"member_invite",
	"member_set_groups",
	"registry_create",
	"catalog_approve",
	"catalog_review_approve",
	"provider_binding_set",
	"budget_set",
	"approval_mode_set",
	"approval_rule_set",
	"tenant_instructions_set",
	"data_protection_set",
	"tenant_secret_set",
	"stint_start",
	"marketplace_install",
	"mcp_server_add",
	"tool_add",
	"agent_plugin_add",
	"skill_add",
	"reference_upload",
	"duty_template_install",
	"agent_create",
	"generation_policy_set",
	"node_registration",
	"app_find",
	"app_request",
	"app_place",
	"app_scaffold",
	"app_validate",
	"app_register",
];

/// Match literal path segments before the router decodes parameters. Every
/// accepted path has one interpretation. Query strings may carry read filters.
pub fn permits(tenant: &str, method: &str, uri: &str) -> bool {
	if !matches!(method, "GET" | "POST" | "PUT" | "PATCH" | "DELETE")
		|| !uri.is_ascii()
		|| uri
			.bytes()
			.any(|b| b.is_ascii_control() || matches!(b, b'#' | b'\\' | b' '))
	{
		return false;
	}
	let (path, _) = uri.split_once('?').unwrap_or((uri, ""));
	let Some(path) = path.strip_prefix("/api/") else {
		return false;
	};
	let parts: Vec<_> = path.split('/').collect();
	if parts.iter().any(|p| {
		p.is_empty()
			|| matches!(*p, "." | "..")
			|| !p
				.bytes()
				.all(|b| b.is_ascii_alphanumeric() || b"-._@".contains(&b))
	}) {
		return false;
	}
	// Personal consent, credential issuance and destructive lifecycle operations
	// need the person. Never relay a bearer token or a human answer to the model.
	if parts.iter().any(|p| {
		matches!(
			*p,
			"purge"
				| "deletion" | "credentials"
				| "registration-keys"
				| "authorizations"
				| "provider-authorizations"
				| "human-requests"
				| "setting-requests"
				| "provider-credentials"
				| "replace-secret"
				| "leave"
		)
	}) {
		return false;
	}
	match parts.as_slice() {
		["tenants" | "authorization" | "generation", owner, ..] => *owner == tenant,
		["workbench", "test-limits" | "test-profiles", owner, ..] => *owner == tenant,
		["marketplace", "packages", _, "consents", owner] => *owner == tenant,
		[
			"registry" | "marketplace" | "duties" | "workbench" | "references" | "agents"
			| "threads" | "tasks" | "scratch-spaces",
			..,
		] => true,
		_ => false,
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	#[test]
	fn configurator_routes_stay_within_the_requesters_tenant() {
		for path in [
			"/api/tenants/mine/nodes",
			"/api/tenants/mine/oauth-clients",
			"/api/registry",
			"/api/scratch-spaces/123/settings",
			"/api/authorization/mine/catalog?node=a",
			"/api/workbench/test-profiles/mine",
			"/api/duties/123/triggers",
		] {
			assert!(permits("mine", "GET", path), "{path}");
		}
		for path in [
			"/api/tenants/other/nodes",
			"/api/dashboard/foo",
			"/api/setting-requests/123/answer",
			"/api/registry/../dashboard",
			"/api/tenants/mine/purge",
			"/api/tenants/mine/nodes/a/purge",
			"/api/tenants/mine/nodes/a/deletion",
			"/api/authorization/mine/credentials",
			"/api/threads/%2e%2e/dashboard",
			"/api/workbench/test-profiles/other",
			"/api/marketplace/packages/x/consents/other",
			"/api/duties/123/triggers/456/replace-secret",
			"https://elsewhere/api/tasks",
		] {
			assert!(!permits("mine", "POST", path), "{path}");
		}
	}

	#[test]
	fn the_configurator_binds_every_agent_browser_tool() {
		for name in crate::browser::FORWARDED_TOOLS
			.iter()
			.chain([&crate::browser::HANDOVER_TOOL])
		{
			assert!(SANDBOX.contains(name), "{name}");
		}
		assert_eq!(
			SANDBOX
				.iter()
				.filter(|name| crate::browser::is_browser_tool(name))
				.count(),
			crate::browser::FORWARDED_TOOLS.len() + 1
		);
	}
}
