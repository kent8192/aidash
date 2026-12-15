// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0301_cache_diagnostics", "execution")
		.add_dependency("execution", "0300_merge_topology_and_external_agent_tenant")
		.atomic(true)
		.add_operation(Operation::CreateTable {
			name: "cache_diagnostics".into(),
			columns: vec![
				ColumnDefinition::new("attempt_id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("run_id", FieldType::Uuid),
				ColumnDefinition::new("model_call_id", FieldType::Uuid),
				ColumnDefinition::new("created_at", FieldType::TimestampTz).with_not_null(true),
				ColumnDefinition::new("body", FieldType::Jsonb).with_not_null(true),
			],
			constraints: vec![],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateTable {
			name: "cache_daily".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("run_id", FieldType::Uuid),
				ColumnDefinition::new("model_call_id", FieldType::Uuid),
				ColumnDefinition::new("created_at", FieldType::TimestampTz).with_not_null(true),
				ColumnDefinition::new("model_id", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("model_version", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("purpose", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("body", FieldType::Jsonb).with_not_null(true),
			],
			constraints: vec![Constraint::ForeignKey {
				name: "cache_daily_task_executions_fkey".into(),
				columns: vec!["tenant".into(), "run_id".into()],
				referenced_table: "task_executions".into(),
				referenced_columns: vec!["tenant".into(), "id".into()],
				on_delete: ForeignKeyAction::Cascade,
				on_update: ForeignKeyAction::Restrict,
				deferrable: None,
			}],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
}
