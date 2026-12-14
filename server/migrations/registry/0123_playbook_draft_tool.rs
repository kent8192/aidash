// reinhardt-migration-source: 1
//! PostgreSQL validation function bodies require DDL.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0123_playbook_draft_tool", "registry")
		.add_dependency("registry", "0121_playbook_tools")
		.add_dependency("registry", "0122_model_image_cap")
		.database_only(true)
		.atomic(true)
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0123_playbook_draft_tool.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0123_playbook_draft_tool.sql").into()),
		})
}
