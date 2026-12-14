// reinhardt-migration-source: 1
//! PostgreSQL validation function bodies require DDL.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0124_event_emit_tools", "registry")
		.add_dependency("registry", "0123_playbook_draft_tool")
		.database_only(true)
		.atomic(true)
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0124_event_emit_tools.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0124_event_emit_tools.sql").into()),
		})
}
