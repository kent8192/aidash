// reinhardt-migration-source: 1
// Opt-in Completion Review overrides on Threads and Duties (ADR 0271).
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0161_completion_review_overrides", "workspaces")
		.add_dependency("workspaces", "0160_record_write_digest")
		.atomic(true)
		.add_operation(Operation::AddColumn {
			table: "threads".into(),
			column: ColumnDefinition::new("completion_review", FieldType::Boolean)
				.with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "duties".into(),
			column: ColumnDefinition::new("completion_review", FieldType::Boolean)
				.with_not_null(false),
			mysql_options: None,
		})
}
