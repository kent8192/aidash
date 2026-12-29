// reinhardt-migration-source: 1
// The Runner's own journal and leader lease (ADR 0278). The Runner writes these
// tables itself as `aidash_runner`, which `deploy/postgres/gateway-grants.sql`
// admits to this schema and to nothing in `public`.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0006_runner_journal", "execution")
		.add_dependency("execution", "0005_duty_work")
		.database_only(true)
		.atomic(true)
		// Reinhardt creates tables only in `public`.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0006_runner_journal.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0006_runner_journal.sql").into()),
		})
}
