// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0078_memory_replication", "knowledge")
		.add_dependency("knowledge", "0077_memory_lookup")
		.atomic(true)
		.add_operation(Operation::AddColumn {
			table: "memory_documents".into(),
			column: ColumnDefinition::new("replica_generation", FieldType::BigInteger)
				.with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "memory_sources".into(),
			column: ColumnDefinition::new("source_cell", FieldType::Text).with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "memory_documents".into(),
			constraint: Constraint::Check {
				name: "memory_documents_replica_generation_check".into(),
				expression: "replica_generation IS NULL OR replica_generation > 0".into(),
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "memory_sources".into(),
			constraint: Constraint::Check {
				name: "memory_sources_source_cell_check".into(),
				expression: "source_cell IS NULL OR source_cell <> ''".into(),
			},
		})
		.add_operation(Operation::CreateTable {
			name: "memory_cell_watermarks".into(),
			columns: vec![
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("source_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("source_cell", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("lease_generation", FieldType::BigInteger).with_not_null(true),
				ColumnDefinition::new("fence_epoch", FieldType::BigInteger).with_not_null(true),
				ColumnDefinition::new("verified_at", FieldType::TimestampTz).with_not_null(true),
				ColumnDefinition::new("local_generation", FieldType::BigInteger).with_not_null(true),
			],
			constraints: vec![
				Constraint::PrimaryKey {
					name: "memory_cell_watermarks_pkey".into(),
					columns: vec!["tenant".into(), "source_id".into()],
				},
				Constraint::ForeignKey {
					name: "memory_cell_watermarks_tenant_fkey".into(),
					columns: vec!["tenant".into()],
					referenced_table: "tenants".into(),
					referenced_columns: vec!["name".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "memory_cell_watermarks_lease_check".into(),
					expression: "source_cell <> '' AND lease_generation > 0 AND fence_epoch >= 0 AND local_generation > 0".into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateTable {
			name: "memory_replica_states".into(),
			columns: vec![
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("document_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("replica_generation", FieldType::BigInteger).with_not_null(true),
				ColumnDefinition::new("home_cell", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("home_generation", FieldType::BigInteger).with_not_null(true),
				ColumnDefinition::new("synced_revision", FieldType::BigInteger).with_not_null(true),
				ColumnDefinition::new("verified_at", FieldType::TimestampTz).with_not_null(true),
				ColumnDefinition::new("required", FieldType::Jsonb).with_not_null(true),
				ColumnDefinition::new("invalidated_at", FieldType::TimestampTz),
			],
			constraints: vec![
				Constraint::PrimaryKey {
					name: "memory_replica_states_pkey".into(),
					columns: vec!["tenant".into(), "document_id".into()],
				},
				Constraint::ForeignKey {
					name: "memory_replica_states_tenant_fkey".into(),
					columns: vec!["tenant".into()],
					referenced_table: "tenants".into(),
					referenced_columns: vec!["name".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "memory_replica_states_lease_check".into(),
					expression: "home_cell <> '' AND replica_generation > 0 AND home_generation > 0 AND synced_revision > 0".into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		// PostgreSQL forced Tenant RLS has no typed Reinhardt operation.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0078_memory_replication.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0078_memory_replication.sql").into()),
		})
}
