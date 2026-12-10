// reinhardt-migration-source: 1
// A Task whose Task Layer starts from another Task's Layer without being its
// child: a Work Queue item starts from the Layer of the Participant that
// enqueued it (#1386). The row is read once, when the Layer is placed. No ORM
// model maps this table, so the migration is database-only.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0247_task_layer_sources", "execution")
		.add_dependency("execution", "0246_merge_topology_and_actual_usage")
		.database_only(true)
		.atomic(true)
		.add_operation(Operation::CreateTable {
			name: "execution_task_layer_sources".into(),
			columns: vec![
				ColumnDefinition::new("task_id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("source_task_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("created_at", FieldType::TimestampTz).with_not_null(true),
			],
			constraints: vec![
				Constraint::ForeignKey {
					name: "execution_task_layer_sources_task_fk".into(),
					columns: vec!["tenant".into(), "task_id".into()],
					referenced_table: "tasks".into(),
					referenced_columns: vec!["tenant".into(), "id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "execution_task_layer_sources_source_fk".into(),
					columns: vec!["tenant".into(), "source_task_id".into()],
					referenced_table: "tasks".into(),
					referenced_columns: vec!["tenant".into(), "id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "execution_task_layer_sources_distinct".into(),
					expression: "task_id <> source_task_id".into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateIndex {
			table: "execution_task_layer_sources".into(),
			columns: vec!["source_task_id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		// Forced RLS requires PostgreSQL DDL.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0247_task_layer_sources.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0247_task_layer_sources.sql").into()),
		})
}
