// reinhardt-migration-source: 1
// #1847: a Run's lease clock moves to `run_leases`, so the worker's renewal
// locks only its lease row and not the Run row every other writer needs.
// The foreign key, row level security, the copy of live leases and the legacy
// worker gate's body need RunSQL (see the SQL file).
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0311_run_leases", "execution")
		.add_dependency("execution", "0310_run_causes")
		.atomic(true)
		.add_operation(Operation::CreateTable {
			name: "run_leases".into(),
			columns: vec![
				ColumnDefinition::new("run_id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("owner", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("until", FieldType::TimestampTz).with_not_null(true),
			],
			constraints: vec![],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "run_leases".into(),
			name: "run_leases_until_idx".into(),
			columns: vec!["until".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0311_run_leases.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0311_run_leases.sql").into()),
		})
		.add_operation(Operation::DropColumn {
			table: "task_executions".into(),
			column: "lease_until".into(),
			old_definition: Some(ColumnDefinition::new("lease_until", FieldType::TimestampTz)),
		})
}
