// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0242_external_agent_history", "execution")
		.add_dependency("execution", "0241_generation_actual_usage_state")
		.database_only(true)
		.atomic(true)
		.add_operation(Operation::CreateTable {
			name: "external_agent_exchanges".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid).with_primary_key(true).with_not_null(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("run_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("exchange_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("captured_at", FieldType::TimestampTz).with_not_null(true),
				ColumnDefinition::new("record_count", FieldType::Integer).with_not_null(true),
				ColumnDefinition::new("records", FieldType::Text).with_not_null(true),
			],
			constraints: vec![
				Constraint::ForeignKey {
					name: "external_agent_exchange_run_fk".into(),
					columns: vec!["tenant".into(), "run_id".into()],
					referenced_table: "task_executions".into(),
					referenced_columns: vec!["tenant".into(), "id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::Restrict,
					deferrable: None,
				},
				Constraint::Unique {
					name: "external_agent_exchange_identity".into(),
					columns: vec!["tenant".into(), "run_id".into(), "exchange_id".into()],
				},
			],
			without_rowid: None, interleave_in_parent: None, partition: None,
		})
		// PostgreSQL RLS policies have no Reinhardt migration operation.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0242_external_agent_history.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0242_external_agent_history.sql").into()),
		})
}
