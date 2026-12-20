// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0147_deliverable_lineage_taint", "workspaces")
		.add_dependency("workspaces", "0146_task_abandoned_by_run")
		.add_dependency("execution", "0310_task_settlements")
		.atomic(true)
		.add_operation(Operation::CreateTable {
			name: "workspace_deliverable_lineage_events".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("root_task_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("seq", FieldType::BigInteger).with_not_null(true),
				ColumnDefinition::new("event_kind", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("source_event_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("deliverable_id", FieldType::Uuid),
				ColumnDefinition::new("payload", FieldType::Jsonb).with_not_null(true),
				ColumnDefinition::new("created_at", FieldType::TimestampTz).with_not_null(true),
			],
			constraints: vec![Constraint::ForeignKey {
				name: "workspace_deliverable_lineage_events_tenants_fkey".into(),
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
		// Forced RLS, Tenant policies, identity seq, check constraint, COALESCE
		// unique index, partial index, and CURRENT_TIMESTAMP default require
		// PostgreSQL-specific DDL.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0147_deliverable_lineage_taint.sql").into(),
			reverse_sql: Some(
				include_str!("sql/backward/0147_deliverable_lineage_taint.sql").into(),
			),
		})
}
