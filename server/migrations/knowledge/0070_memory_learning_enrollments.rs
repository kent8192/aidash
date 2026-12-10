// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0070_memory_learning_enrollments", "knowledge")
		.atomic(true)
		.database_only(true)
		.add_dependency("knowledge", "0069_actual_model_usage")
		.add_dependency("workspaces", "0074_task_outcome")
		.add_operation(Operation::CreateTable {
			name: "memory_learning_enrollments".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid).with_not_null(true).with_primary_key(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("node", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("requester", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("revision", FieldType::BigInteger).with_not_null(true),
				ColumnDefinition::new("selection", FieldType::Jsonb),
				ColumnDefinition::new("duty_id", FieldType::Uuid),
				ColumnDefinition::new("payer", FieldType::Jsonb),
				ColumnDefinition::new("next_scan", FieldType::TimestampTz)
					.with_not_null(true).with_default(Some("CURRENT_TIMESTAMP".into())),
				ColumnDefinition::new("message_cursor", FieldType::Uuid),
				ColumnDefinition::new("drive_cursor", FieldType::Uuid),
				ColumnDefinition::new("run_cursor", FieldType::Uuid),
				ColumnDefinition::new("human_cursor", FieldType::Uuid),
				ColumnDefinition::new("external_cursor", FieldType::Text),
				ColumnDefinition::new("source_event_cursor", FieldType::BigInteger),
				ColumnDefinition::new("published_drive_version", FieldType::BigInteger),
				ColumnDefinition::new("published_drive_entry", FieldType::Uuid),
			],
			constraints: vec![
				Constraint::ForeignKey {
					name: "memory_learning_enrollments_tenant_fkey".into(),
					columns: vec!["tenant".into()],
					referenced_table: "tenants".into(),
					referenced_columns: vec!["name".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "memory_learning_enrollments_node_fkey".into(),
					columns: vec!["tenant".into(), "node".into()],
					referenced_table: "nodes".into(),
					referenced_columns: vec!["tenant".into(), "name".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "memory_learning_enrollments_duty_fkey".into(),
					columns: vec!["tenant".into(), "duty_id".into()],
					referenced_table: "duties".into(),
					referenced_columns: vec!["tenant".into(), "id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Unique {
					name: "memory_learning_enrollments_requester_key".into(),
					columns: vec!["tenant".into(), "node".into(), "requester".into()],
				},
				Constraint::Unique {
					name: "memory_learning_enrollments_duty_key".into(),
					columns: vec!["tenant".into(), "duty_id".into()],
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		// Reinhardt has no operations for forced PostgreSQL row-level security.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0070_memory_learning_enrollments.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0070_memory_learning_enrollments.sql").into()),
		})
}
