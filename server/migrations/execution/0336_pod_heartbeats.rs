// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0336_pod_heartbeats", "execution")
		.add_dependency("execution", "0335_journal_maintenance")
		.atomic(true)
		.add_operation(Operation::AddConstraintDefinition {
			table: "execution_task_pods".into(),
			constraint: Constraint::Unique {
				name: "execution_task_pods_heartbeat_key".into(),
				columns: vec!["tenant".into(), "scratch_space_id".into(), "id".into()],
			},
		})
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
		// The ORM cannot express forced RLS and the incarnation trigger.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0336_pod_heartbeats.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0336_pod_heartbeats.sql").into()),
		})
}
