// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0337_staging_claims", "execution")
		.add_dependency("execution", "0336_pod_heartbeats")
		.atomic(true)
		.add_operation(Operation::CreateTable {
			name: "execution_staging_claims".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Text).with_not_null(true).with_primary_key(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("scratch_space_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("owner", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("until", FieldType::TimestampTz).with_not_null(true),
			],
			constraints: vec![],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		// Raw DDL for the tenant-scoped Space reference and forced RLS.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0337_staging_claims.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0337_staging_claims.sql").into()),
		})
}
