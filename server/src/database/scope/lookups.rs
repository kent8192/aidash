//! Questions that no scope can answer, because each comes before the scope that
//! would, or needs a sum over Workspaces that the caller may not read.
//!
//! Behind each stands a function of the migrations `workspaces/0003` and
//! `execution/0004`. It reads across Tenants for the length of one query, returns
//! only the rows of its argument and leaves the caller's scope as it was, so no
//! request ever holds the system scope itself.
use crate::{
	Result,
	database::native::{query_as, query_scalar},
};
use aidash_application::coordination::Spending;
use chrono::{DateTime, Utc};
use reinhardt::db::backends::TransactionExecutor;
use uuid::Uuid;

/// A Tenant that a person belongs to, with their membership. The columns are the
/// rows' own values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdentityTenant {
	pub id: Uuid,
	pub slug: String,
	pub label: String,
	/// `personal` or `shared`.
	pub kind: String,
	pub owner_identity_id: Uuid,
	pub mcp_clients_enabled: bool,
	pub separate_image_approver: bool,
	pub created_at: DateTime<Utc>,
	pub updated_at: DateTime<Utc>,
	/// `owner`, `admin` or `member`.
	pub role: String,
	pub joined_at: DateTime<Utc>,
}
crate::native_record!(IdentityTenant {
	id,
	slug,
	label,
	kind,
	owner_identity_id,
	mcp_clients_enabled,
	separate_image_approver,
	created_at,
	updated_at,
	role,
	joined_at,
});

/// Every Tenant `person` belongs to, their Personal Tenant first. It works in any
/// scope. Pass only the identity of an authenticated session.
pub async fn identity_tenants(
	tx: &mut dyn TransactionExecutor,
	person: Uuid,
) -> Result<Vec<IdentityTenant>> {
	query_as(
		"SELECT id, slug, label, kind, owner_identity_id, mcp_clients_enabled, separate_image_approver, \
		 created_at, updated_at, role, joined_at FROM public.aidash_identity_tenants($1)",
	)
	.bind(person)
	.fetch_all(tx)
	.await
}

/// A Workspace of a Tenant, as one of its members sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TenantWorkspace {
	pub id: Uuid,
	pub tenant_id: Uuid,
	pub slug: String,
	pub label: String,
	/// `open` or `restricted`.
	pub access_mode: String,
	pub created_by: Uuid,
	pub dreaming_enabled: bool,
	/// Where what runs there can connect to.
	pub network: serde_json::Value,
	pub created_at: DateTime<Utc>,
	pub updated_at: DateTime<Utc>,
	/// Whether the person may open it. An Owner or Administrator also sees the
	/// Restricted Workspaces they have not joined (ADR 0285).
	pub is_member: bool,
}
crate::native_record!(TenantWorkspace {
	id,
	tenant_id,
	slug,
	label,
	access_mode,
	created_by,
	dreaming_enabled,
	network,
	created_at,
	updated_at,
	is_member,
});

/// The Workspaces of the scope's Tenant that `person` sees, the oldest first, and
/// none if they are not a member. It needs a Tenant or Workspace scope.
pub async fn tenant_workspaces(
	tx: &mut dyn TransactionExecutor,
	person: Uuid,
) -> Result<Vec<TenantWorkspace>> {
	query_as(
		"SELECT id, tenant_id, slug, label, access_mode, created_by, dreaming_enabled, \
		 network, created_at, updated_at, is_member \
		 FROM public.aidash_tenant_workspaces($1)",
	)
	.bind(person)
	.fetch_all(tx)
	.await
}

/// The Tenant of the invitation whose token has the SHA-256 digest `token_hash`.
/// It says only where to look, in any scope: read and check the invitation itself
/// in that Tenant's scope.
pub async fn invitation_tenant(
	tx: &mut dyn TransactionExecutor,
	token_hash: &[u8],
) -> Result<Option<Uuid>> {
	query_scalar("SELECT public.aidash_invitation_tenant($1) AS tenant_id")
		.bind(token_hash)
		.scalar_one(tx)
		.await
}

/// The Tenant around `workspace`, for a caller that was given only the Workspace
/// and has to build its [scope](super::DatabaseScope::Workspace). It works in any scope
/// and says nothing about who may enter.
pub async fn workspace_tenant(
	tx: &mut dyn TransactionExecutor,
	workspace: Uuid,
) -> Result<Option<Uuid>> {
	query_scalar("SELECT public.aidash_workspace_tenant($1) AS tenant_id")
		.bind(workspace)
		.scalar_one(tx)
		.await
}

crate::native_record!(Spending {
	spent_nanocredits,
	unknown_cost_calls,
	included_calls,
	input_tokens,
	output_tokens,
});

/// What the model calls of the scope's Tenant cost together, over all of its Workspaces and its
/// Configurator: those that began from `start` until before `end`.
pub async fn tenant_month_spend(
	tx: &mut dyn TransactionExecutor,
	start: DateTime<Utc>,
	end: DateTime<Utc>,
) -> Result<Spending> {
	query_as(
		"SELECT spent_nanocredits, unknown_cost_calls, included_calls, input_tokens, output_tokens \
		 FROM public.aidash_tenant_month_spend($1, $2)",
	)
	.bind(start)
	.bind(end)
	.fetch_one(tx)
	.await
}

/// Tenants that hold package cache entries unused since before `before`, bounded by `max`.
pub async fn idle_package_tenants(
	tx: &mut dyn TransactionExecutor,
	before: DateTime<Utc>,
	max: i32,
) -> Result<Vec<Uuid>> {
	query_scalar("SELECT tenant_id FROM public.aidash_idle_package_tenants($1, $2)")
		.bind(before)
		.bind(max)
		.scalar_all(tx)
		.await
}
