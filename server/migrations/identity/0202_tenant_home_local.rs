// reinhardt-migration-source: 1
// A Cell-bound worker predicate and trigger guard ensuring worker logins cannot
// mutate Tenant-wide rows on a non-home replica or multi-Cell Tenant (#2285,
// ADR 0198). Reinhardt has no typed operations for SECURITY DEFINER functions
// or triggers, so the DDL uses SQL assets.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0202_tenant_home_local", "identity")
		.add_dependency("identity", "0201_journal_retention")
		.database_only(true)
		.atomic(true)
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0202_tenant_home_local.sql").to_owned(),
			reverse_sql: Some(include_str!("sql/backward/0202_tenant_home_local.sql").to_owned()),
		})
}
