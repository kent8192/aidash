// reinhardt-migration-source: 1
// #1847: triggers on tasks and messages stop locking the Card's Thread row
// for writing, every Run of an ending Task, and the whole schema's Task
// hierarchy. The legacy message triggers are dropped. Triggers and PL/pgSQL
// functions need RunSQL (see the SQL file).
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0315_trigger_locks", "execution")
		.add_dependency("execution", "0314_settle_requests")
		.atomic(true)
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0315_trigger_locks.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0315_trigger_locks.sql").into()),
		})
}
