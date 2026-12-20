// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0310_task_settlements", "execution")
		.add_dependency("execution", "0309_merge_placement_and_cache")
		.atomic(true)
		.add_operation(Operation::CreateTable {
			name: "execution_task_settlements".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("subject_kind", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("task_id", FieldType::Uuid),
				ColumnDefinition::new("run_id", FieldType::Uuid),
				ColumnDefinition::new("attempt_id", FieldType::Uuid),
				ColumnDefinition::new("queue_name", FieldType::Text),
				ColumnDefinition::new("queue_item_id", FieldType::Text),
				ColumnDefinition::new("disposition_kind", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("retry_class", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("failure_public_code", FieldType::Text),
				ColumnDefinition::new("completion_message_id", FieldType::Uuid),
				ColumnDefinition::new("payload", FieldType::Jsonb).with_not_null(true),
				ColumnDefinition::new("settled_at", FieldType::TimestampTz).with_not_null(true),
				ColumnDefinition::new("created_at", FieldType::TimestampTz).with_not_null(true),
			],
			constraints: vec![Constraint::ForeignKey {
				name: "execution_task_settlements_tenants_fkey".into(),
				columns: vec!["tenant".into()],
				referenced_table: "tenants".into(),
				referenced_columns: vec!["name".into()],
				on_delete: ForeignKeyAction::NoAction,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			}],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateTable {
			name: "execution_external_effect_acknowledgements".into(),
			columns: vec![
				ColumnDefinition::new("invocation_id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("settlement_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("acknowledged_by", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("note", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("acknowledged_at", FieldType::TimestampTz).with_not_null(true),
			],
			constraints: vec![
				Constraint::ForeignKey {
					name: "execution_external_effect_acknowledgements_tenants_fkey".into(),
					columns: vec!["tenant".into()],
					referenced_table: "tenants".into(),
					referenced_columns: vec!["name".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "execution_external_effect_acknowledgements_settlement_fkey".into(),
					columns: vec!["settlement_id".into()],
					referenced_table: "execution_task_settlements".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		// Forced RLS, Tenant policies, DESC indexes, partial unique index, and
		// CURRENT_TIMESTAMP default require PostgreSQL-specific DDL.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0310_task_settlements.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0310_task_settlements.sql").into()),
		})
}
