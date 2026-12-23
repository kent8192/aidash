// reinhardt-migration-source: 1
// #1847 (ADR 0222): a finishing Run that held Card work leaves a Settle
// Request; the Card Writer ends the Run and its Task and settles the work.
// The tenant-scoped foreign keys and row level security need RunSQL (see the
// SQL file).
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0314_settle_requests", "execution")
		.add_dependency("execution", "0313_card_heads")
		.atomic(true)
		.add_operation(Operation::CreateTable {
			name: "settle_requests".into(),
			columns: vec![
				ColumnDefinition::new("run_id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("card_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("task_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("owner", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("completion_key", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("completion", FieldType::Jsonb).with_not_null(true),
				ColumnDefinition::new("abandon", FieldType::Jsonb).with_not_null(true),
				ColumnDefinition::new("tracked", FieldType::Boolean).with_not_null(true),
				ColumnDefinition::new("control_revision", FieldType::BigInteger)
					.with_not_null(true),
				ColumnDefinition::new("attempts", FieldType::Integer)
					.with_not_null(true)
					.with_default(Some("0".to_owned())),
				ColumnDefinition::new("failures", FieldType::Integer)
					.with_not_null(true)
					.with_default(Some("0".to_owned())),
				ColumnDefinition::new("last_error", FieldType::Text),
				ColumnDefinition::new("failed_at", FieldType::TimestampTz),
				// The DB default is set in the SQL file; the model has none.
				ColumnDefinition::new("created_at", FieldType::TimestampTz).with_not_null(true),
			],
			constraints: vec![],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0314_settle_requests.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0314_settle_requests.sql").into()),
		})
}
