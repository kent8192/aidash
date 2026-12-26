// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0337_pod_heartbeats", "execution")
		.add_dependency("execution", "0336_cancelled_failure_delivery_backoff")
		.atomic(true)
		.add_operation(Operation::CreateTable {
			name: "execution_pod_heartbeats".into(),
			columns: vec![
				ColumnDefinition::new("pod_id", FieldType::Uuid).with_not_null(true).with_primary_key(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("scratch_space_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("generation", FieldType::BigInteger).with_not_null(true),
				ColumnDefinition::new("observed_at", FieldType::TimestampTz).with_not_null(false),
				ColumnDefinition::new("lease_expires_at", FieldType::TimestampTz).with_not_null(false),
			],
			constraints: vec![],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		// The ORM cannot express the synthetic Pod FK target key (kept out of
		// logical model state for makemigrations parity) or the incarnation trigger.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0337_pod_heartbeats.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0337_pod_heartbeats.sql").into()),
		})
		// Reinhardt has no operations for forced PostgreSQL row-level security.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0337_pod_heartbeats_rls.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0337_pod_heartbeats_rls.sql").into()),
		})
}
