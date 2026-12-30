//! Questions that no scope can answer, because each comes before the scope that
//! would, or needs a sum over Workspaces that the caller may not read.
//!
//! Behind each stands a function of the migrations `workspaces/0003` and
//! `execution/0004`. It reads across Tenants for the length of one query, returns
//! only the rows of its argument and leaves the caller's scope as it was, so no
//! request ever holds the system scope itself.
use super::DatabaseScope;
use crate::{
	Error, Result,
	database::{
		lock_order::{self, Tenants, Update},
		native::{Transaction, query_as, query_scalar},
	},
};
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
	pub monthly_budget_nanocredits: Option<i64>,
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
	monthly_budget_nanocredits,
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
		"SELECT id, slug, label, kind, owner_identity_id, monthly_budget_nanocredits, \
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
	pub monthly_budget_nanocredits: Option<i64>,
	pub created_at: DateTime<Utc>,
	pub updated_at: DateTime<Utc>,
	/// Whether the person may open it. An Owner or Administrator also sees the
	/// Restricted Workspaces they have not joined (ADR 0282).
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
	monthly_budget_nanocredits,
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
		 monthly_budget_nanocredits, created_at, updated_at, is_member \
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
/// and has to build its [scope](DatabaseScope::Workspace). It works in any scope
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

/// What counts against a Tenant's budget, in nanocredits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TenantSpending {
	/// Held by calls that have not reported their cost.
	pub reserved_nanocredits: i64,
	pub settled_nanocredits: i64,
	/// Kept for the Goal judges of the Tenant's open Tasks, for each Workspace up to what
	/// is left of its own budget. Only a judge may spend it.
	pub judge_headroom_nanocredits: i64,
}
crate::native_record!(TenantSpending {
	reserved_nanocredits,
	settled_nanocredits,
	judge_headroom_nanocredits,
});

/// What all Workspaces of the scope's Tenant spend: the model calls that began from
/// `start` until before `end`, and what the Tasks open now keep for their Goal judges.
///
/// The Tenant's row stays locked until the transaction ends, so a reservation that
/// follows in the same transaction is counted by the next caller. It is the first
/// lock of such a transaction: a Workspace and its rows come after it.
pub async fn tenant_month_spend(
	tx: &mut Transaction,
	start: DateTime<Utc>,
	end: DateTime<Utc>,
) -> Result<TenantSpending> {
	let tenant = tx.scope().and_then(DatabaseScope::tenant);
	if let Some(tenant) = tenant
		&& lock_order::lock_one_held::<Tenants, Update>(tx, tenant)
			.await?
			.is_none()
	{
		return Err(Error::NotFound("Tenant".into()));
	}
	sum_month(&mut **tx, start, end).await
}

/// The sums of [`tenant_month_spend`], for a transaction that has just locked the
/// Tenant's row itself.
pub(crate) async fn sum_month(
	tx: &mut dyn TransactionExecutor,
	start: DateTime<Utc>,
	end: DateTime<Utc>,
) -> Result<TenantSpending> {
	query_as(
		"SELECT reserved_nanocredits, settled_nanocredits, judge_headroom_nanocredits \
		 FROM public.aidash_tenant_month_spend($1, $2)",
	)
	.bind(start)
	.bind(end)
	.fetch_one(tx)
	.await
}
