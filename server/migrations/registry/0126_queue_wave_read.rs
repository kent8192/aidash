// reinhardt-migration-source: 1
//! PostgreSQL validation function bodies require DDL.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0126_queue_wave_read", "registry")
		.add_dependency("registry", "0125_playbook_definition_lock")
		.database_only(true)
		.atomic(true)
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0126_queue_wave_read.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0126_queue_wave_read.sql").into()),
		})
}
