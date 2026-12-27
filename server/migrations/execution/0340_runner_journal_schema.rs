// reinhardt-migration-source: 1
// ADR 0268: Externalized Runner journal schema and Active-Standby leader leases.
// Raw SQL handles DDL Reinhardt cannot express: creating the dedicated `runner`
// schema outside `public` and revoking `PUBLIC` schema access so only
// `aidash_runner` (granted by `deploy/postgres/gateway-grants.sql`) and the
// schema owner can access Runner operational records.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0340_runner_journal_schema", "execution")
		.add_dependency("execution", "0339_pinned_definition_locks")
		.atomic(true)
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0340_runner_journal_schema.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0340_runner_journal_schema.sql").into()),
		})
}
