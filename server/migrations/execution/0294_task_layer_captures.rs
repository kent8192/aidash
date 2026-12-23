// reinhardt-migration-source: 1
// Record volume missing/blocked status on Task Layers and preserve capture
// evidence and Space Base version associations for #1577.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0294_task_layer_captures", "execution")
		.add_dependency("execution", "0293_egress_attachment_deadline")
		.database_only(true)
		.atomic(true)
		.add_operation(Operation::AddColumn {
			table: "execution_task_layers".into(),
			column: ColumnDefinition::new("volume_status", FieldType::Text).with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::CreateTable {
			name: "execution_layer_captures".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("scratch_space_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("layer_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("stint_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("pod_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("pod_generation", FieldType::BigInteger).with_not_null(true),
				ColumnDefinition::new("task_generation", FieldType::BigInteger).with_not_null(true),
				ColumnDefinition::new("kind", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("digest", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("base_version_id", FieldType::Uuid).with_not_null(false),
				ColumnDefinition::new("inherited_version_id", FieldType::Uuid).with_not_null(false),
				ColumnDefinition::new("captured_at", FieldType::TimestampTz).with_not_null(true),
			],
			constraints: vec![
				Constraint::ForeignKey {
					name: "execution_layer_captures_tenant_fkey".into(),
					columns: vec!["tenant".into()],
					referenced_table: "tenants".into(),
					referenced_columns: vec!["name".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "execution_layer_captures_layer_id_fk".into(),
					columns: vec!["tenant".into(), "layer_id".into()],
					referenced_table: "execution_task_layers".into(),
					referenced_columns: vec!["tenant".into(), "id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateIndex {
			table: "execution_layer_captures".into(),
			columns: vec!["tenant".into(), "digest".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateIndex {
			table: "execution_layer_captures".into(),
			columns: vec!["layer_id".into()],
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
			sql: include_str!("sql/forward/0294_task_layer_captures.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0294_task_layer_captures.sql").into()),
		})
		// Extend checkpoint states to admit 'missing' (with digest NULL) while
		// preserving every earlier restriction. Restoring the old constraint
		// must fail atomically while any confirmed absence remains.
		.add_operation(Operation::DropConstraintDefinition {
			table: "execution_layer_checkpoints".into(),
			constraint: Constraint::Check {
				name: "execution_layer_checkpoints_state".into(),
				expression: "state IN ('pending','uploaded','saved','network','lost') AND \
	                    ((digest IS NOT NULL) = (state IN ('saved','uploaded')))"
					.into(),
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "execution_layer_checkpoints".into(),
			constraint: Constraint::Check {
				name: "execution_layer_checkpoints_state".into(),
				expression: "state IN ('pending','uploaded','saved','network','lost','missing') AND \
	                    ((digest IS NOT NULL) = (state IN ('saved','uploaded')))"
					.into(),
			},
		})
}
