//! Live Tenant & joined-Workspace authorization and default Workspace resolution for `/mcp` (ADR 0297).

use crate::{
	Result, Store, database::scope::DatabaseScope::Global,
	identity::mcp_token::AuthenticatedMcpClient, models::Identities,
};
use aidash_application::{OutsideTx, tenants::TenantDirectory};
use aidash_domain::{
	McpAnswerSource, McpClientProvenance, TenantId, TenantKind, TenantRole, Workspace, WorkspaceId,
	ids::IdentityId,
};
use reinhardt::db::orm::Model;
use serde_json::{Value, json};

/// A joined Workspace currently accessible to an MCP client session.
#[derive(Clone, Debug)]
pub struct AccessibleWorkspace {
	pub workspace: Workspace,
	pub tenant_id: TenantId,
	pub tenant_label: String,
	pub tenant_slug: String,
	pub tenant_kind: TenantKind,
	pub role: TenantRole,
}

impl AccessibleWorkspace {
	pub fn summary_json(&self) -> Value {
		json!({
			"workspace_id": self.workspace.id,
			"label": self.workspace.label,
			"slug": self.workspace.slug,
			"access_mode": self.workspace.access_mode,
			"tenant_id": self.tenant_id,
			"tenant_label": self.tenant_label,
			"tenant_slug": self.tenant_slug,
			"tenant_kind": self.tenant_kind,
			"role": self.role,
		})
	}

	pub fn candidate_json(&self) -> Value {
		json!({
			"workspace_id": self.workspace.id,
			"label": self.workspace.label,
			"slug": self.workspace.slug,
			"tenant_id": self.tenant_id,
			"tenant_label": self.tenant_label,
		})
	}
}

/// Structured tool-level error returned inside MCP `CallToolResult { isError: true }`.
#[derive(Clone, Debug)]
pub struct ToolError {
	pub code: &'static str,
	pub message: String,
	pub data: Option<Value>,
}

impl ToolError {
	pub fn new(code: &'static str, message: impl Into<String>) -> Self {
		Self {
			code,
			message: message.into(),
			data: None,
		}
	}

	pub fn with_data(code: &'static str, message: impl Into<String>, data: Value) -> Self {
		Self {
			code,
			message: message.into(),
			data: Some(data),
		}
	}

	pub fn to_json(&self) -> Value {
		let mut obj = json!({
			"error": self.code,
			"message": self.message,
		});
		if let Some(data) = &self.data {
			obj["details"] = data.clone();
		}
		obj
	}
}

impl From<crate::Error> for ToolError {
	fn from(error: crate::Error) -> Self {
		let code = match &error {
			crate::Error::NotFound(_) => "not_found",
			crate::Error::Conflict(_) | crate::Error::RecordChanged(_) => "conflict",
			crate::Error::Invalid(_)
			| crate::Error::Unprocessable(_)
			| crate::Error::RecordViolations(_)
			| crate::Error::Json(_) => "invalid_input",
			crate::Error::Unauthorized => "unauthorized",
			crate::Error::ForbiddenBecause(_) => "forbidden",
			crate::Error::Application(app) if app.is_forbidden() => "forbidden",
			crate::Error::Unavailable(_) => "unavailable",
			_ => "internal_error",
		};
		let data = match &error {
			crate::Error::RecordChanged(version) => Some(json!({ "current_version": version })),
			crate::Error::RecordViolations(violations) => Some(json!({ "violations": violations })),
			_ => None,
		};
		let message = match code {
			"internal_error" => "The operation failed due to an internal error.".into(),
			_ => error.to_string(),
		};
		Self {
			code,
			message,
			data,
		}
	}
}

impl From<aidash_application::Error> for ToolError {
	fn from(error: aidash_application::Error) -> Self {
		crate::Error::from(error).into()
	}
}

impl From<aidash_domain::Error> for ToolError {
	fn from(error: aidash_domain::Error) -> Self {
		crate::Error::from(error).into()
	}
}

impl From<serde_json::Error> for ToolError {
	fn from(error: serde_json::Error) -> Self {
		Self::new("invalid_input", error.to_string())
	}
}

/// Live permitted joined Workspaces for `client`:
/// - Tenant must be in `client.selected_tenants`
/// - Tenant must be Personal or have `mcp_clients_enabled == true`
/// - Workspace must have `is_member == true` (unjoined Restricted Workspaces are strictly excluded)
pub async fn accessible_workspaces(
	store: &Store,
	outside: &mut OutsideTx,
	client: &AuthenticatedMcpClient,
) -> Result<Vec<AccessibleWorkspace>> {
	let tenants = store.identity_tenants(outside, client.identity_id).await?;
	let mut accessible = Vec::new();
	for (tenant, member) in tenants {
		if !client.selected_tenants.contains(&tenant.id) {
			continue;
		}
		if tenant.kind != TenantKind::Personal && !tenant.mcp_clients_enabled {
			continue;
		}
		let workspaces = store
			.tenant_workspaces(outside, tenant.id, client.identity_id)
			.await?;
		for (workspace, is_member) in workspaces {
			if !is_member {
				continue;
			}
			accessible.push(AccessibleWorkspace {
				workspace,
				tenant_id: tenant.id,
				tenant_label: tenant.label.clone(),
				tenant_slug: tenant.slug.as_str().to_owned(),
				tenant_kind: tenant.kind,
				role: member.role,
			});
		}
	}
	accessible.sort_by(|a, b| {
		a.tenant_label
			.cmp(&b.tenant_label)
			.then_with(|| a.workspace.label.cmp(&b.workspace.label))
			.then_with(|| a.workspace.id.cmp(&b.workspace.id))
	});
	Ok(accessible)
}

/// Resolve a Workspace-scoped tool's target Workspace with live Tenant + membership checks.
pub async fn resolve_workspace(
	store: &Store,
	outside: &mut OutsideTx,
	client: &AuthenticatedMcpClient,
	requested: Option<WorkspaceId>,
) -> std::result::Result<AccessibleWorkspace, ToolError> {
	let mut accessible = accessible_workspaces(store, outside, client).await?;
	if let Some(workspace_id) = requested {
		return accessible
			.into_iter()
			.find(|ws| ws.workspace.id == workspace_id)
			.ok_or_else(|| {
				ToolError::new(
					"workspace_not_accessible",
					"Workspace is not accessible in this MCP session's permitted Tenants and joined Workspaces.",
				)
			});
	}
	match accessible.len() {
		1 => Ok(accessible.remove(0)),
		0 => Err(ToolError::new(
			"no_accessible_workspaces",
			"No joined Workspaces are currently accessible in this MCP session.",
		)),
		_ => {
			let candidates: Vec<Value> = accessible
				.iter()
				.map(AccessibleWorkspace::candidate_json)
				.collect();
			Err(ToolError::with_data(
				"workspace_id_required",
				"Multiple joined Workspaces are accessible; specify workspace_id.",
				json!({ "workspaces": candidates }),
			))
		}
	}
}

/// Build `McpClientProvenance` for audited Tasks, Messages, and Consents.
pub fn provenance(
	client: &AuthenticatedMcpClient,
	answer_source: Option<McpAnswerSource>,
) -> McpClientProvenance {
	McpClientProvenance {
		client_id: client.client_id.clone(),
		client_name: client.client_name.clone(),
		answer_source,
	}
}

/// Human-readable name for the signed-in person, used in fixed verbatim notices.
pub async fn person_display_name(
	store: &Store,
	outside: &mut OutsideTx,
	identity_id: IdentityId,
) -> Result<String> {
	let row = store
		.pool
		.atomic_with(outside, &Global, async |tx| {
			Ok(Identities::objects()
				.filter(Identities::field_id().eq(identity_id.get()))
				.all_with_executor(tx)
				.await?
				.pop())
		})
		.await?;
	let name = row
		.and_then(|person| {
			person
				.display_name
				.filter(|s| !s.trim().is_empty())
				.or_else(|| person.verified_email.filter(|s| !s.trim().is_empty()))
				.or_else(|| (!person.subject.trim().is_empty()).then_some(person.subject))
		})
		.unwrap_or_else(|| "the signed-in user".into());
	Ok(name)
}
