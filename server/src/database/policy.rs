//! The row-level policy of every owned table (ADR 0284).
//!
//! A table belongs to a Tenant or to a Workspace, and each tier has one policy.
//! Migrations hold the policy statements as literal SQL assets, because the
//! migration source reads assets without running Rust. This module renders
//! them, and a test checks every asset against its rendering, so all tables of a
//! tier keep one template.
use super::classification::{Classification, Table};

/// The name of the policy every Tenant-owned table carries.
pub const TENANT_POLICY: &str = "tenant_isolation";
/// The name of the policy every Workspace-owned table carries.
pub const WORKSPACE_POLICY: &str = "workspace_isolation";
/// [`WORKSPACE_POLICY`] by its shorter name.
pub const POLICY: &str = WORKSPACE_POLICY;

/// The rows of a Tenant-owned table that a transaction may read and write: its
/// own Tenant's rows, or every Tenant's during a declared
/// [scan](super::scope::SystemScan). Each function call is a sub-select, so
/// PostgreSQL evaluates it once per statement as an InitPlan instead of once per
/// row.
pub const TENANT_EXPRESSION: &str =
	"(SELECT public.aidash_system_scope()) OR tenant_id = (SELECT public.aidash_scope_tenant())";
/// [`TENANT_EXPRESSION`] for the rows of a Workspace-owned table.
pub const WORKSPACE_EXPRESSION: &str = "(SELECT public.aidash_system_scope()) OR workspace_id = (SELECT public.aidash_scope_workspace())";

/// The SQLSTATE the policy functions raise when a transaction carries no
/// usable scope for the table. It belongs to no PostgreSQL class.
pub const SCOPE_MISSING: &str = "WS001";

/// The one policy of a tier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Policy {
	pub name: &'static str,
	/// The `USING` and the `WITH CHECK` of the policy.
	pub expression: &'static str,
}

impl Policy {
	/// The policy a table of this classification carries, if any.
	pub const fn of(classification: Classification) -> Option<Self> {
		match classification {
			Classification::TenantOwned => Some(Self {
				name: TENANT_POLICY,
				expression: TENANT_EXPRESSION,
			}),
			Classification::WorkspaceOwned => Some(Self {
				name: WORKSPACE_POLICY,
				expression: WORKSPACE_EXPRESSION,
			}),
			Classification::GlobalIdentityOrSystem => None,
		}
	}

	/// Statements that enable and force the policy on `table`.
	fn enable(self, table: &str) -> String {
		let Self { name, expression } = self;
		format!(
			"ALTER TABLE public.{table} ENABLE ROW LEVEL SECURITY;\n\
			 ALTER TABLE public.{table} FORCE ROW LEVEL SECURITY;\n\
			 CREATE POLICY {name} ON public.{table} AS PERMISSIVE FOR ALL TO PUBLIC\n    \
			 USING ({expression})\n    \
			 WITH CHECK ({expression});\n"
		)
	}

	/// Statements that remove what [`Self::enable`] added.
	fn disable(self, table: &str) -> String {
		let Self { name, .. } = self;
		format!(
			"DROP POLICY {name} ON public.{table};\n\
			 ALTER TABLE public.{table} NO FORCE ROW LEVEL SECURITY;\n\
			 ALTER TABLE public.{table} DISABLE ROW LEVEL SECURITY;\n"
		)
	}
}

/// The forward asset of a migration that enforces the policy of each of `tables`.
/// A global table has none and renders nothing.
pub fn enable(tables: &[Table]) -> String {
	tables
		.iter()
		.filter_map(|table| Some(Policy::of(table.classification)?.enable(table.name)))
		.collect()
}

/// The backward asset of that migration, in reverse table order.
pub fn disable(tables: &[Table]) -> String {
	tables
		.iter()
		.rev()
		.filter_map(|table| Some(Policy::of(table.classification)?.disable(table.name)))
		.collect()
}

#[cfg(test)]
mod tests;
