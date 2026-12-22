// reinhardt-migration-source: 1
// #2016 PR 8 (ADR 0233): append-only handoff queue for Work Queue judgment
// application through the Card Writer. Workers INSERT only (never lock
// `card_heads`); `card_id` is a routing hint with no FK to `card_heads`.
// Raw SQL handles DDL Reinhardt cannot express: tenant-scoped foreign keys,
// CHECK constraints, uniqueness indexes, partial indexes, and row level
// security.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0329_card_judge_requests", "execution")
		.add_dependency("execution", "0328_activation_wake_schedule")
		.atomic(true)
		.add_operation(Operation::CreateTable {
			name: "card_judge_requests".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				// Routing hint only: intentionally no FK to `card_heads` (ADR 0227 / 0233).
				ColumnDefinition::new("card_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("creator_run_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("queue_name", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("item_id", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("item_task_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("item_attempt_id", FieldType::Integer).with_not_null(true),
				ColumnDefinition::new("judge_generation", FieldType::BigInteger)
					.with_not_null(true),
				ColumnDefinition::new("logical_judgment_id", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("delivery", FieldType::BigInteger)
					.with_not_null(true)
					.with_default(Some("1".to_owned())),
				ColumnDefinition::new("is_paid", FieldType::Boolean)
					.with_not_null(true)
					.with_default(Some("false".to_owned())),
				ColumnDefinition::new("receipt_key", FieldType::Text),
				ColumnDefinition::new("receipt_identity", FieldType::Text),
				ColumnDefinition::new("retry_intent", FieldType::Text)
					.with_not_null(true)
					.with_default(Some("'crash_or_contention_recovery'".to_owned())),
				ColumnDefinition::new("snapshot_revision", FieldType::BigInteger)
					.with_not_null(true),
				ColumnDefinition::new("snapshot_phase", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("judge_round", FieldType::Integer)
					.with_not_null(true)
					.with_default(Some("0".to_owned())),
				ColumnDefinition::new("goal", FieldType::Text),
				ColumnDefinition::new("candidate_snapshot", FieldType::Jsonb).with_not_null(true),
				ColumnDefinition::new("payload", FieldType::Jsonb).with_not_null(true),
				ColumnDefinition::new("attempts", FieldType::Integer)
					.with_not_null(true)
					.with_default(Some("0".to_owned())),
				ColumnDefinition::new("failures", FieldType::Integer)
					.with_not_null(true)
					.with_default(Some("0".to_owned())),
				ColumnDefinition::new("last_error", FieldType::Text),
				ColumnDefinition::new("failed_at", FieldType::TimestampTz),
				ColumnDefinition::new("applied_at", FieldType::TimestampTz),
				ColumnDefinition::new("intervention_routed_at", FieldType::TimestampTz),
				// The DB default is set in the SQL file; the model has none.
				ColumnDefinition::new("created_at", FieldType::TimestampTz).with_not_null(true),
			],
			constraints: vec![],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0329_card_judge_requests.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0329_card_judge_requests.sql").into()),
		})
}
