// reinhardt-migration-source: 1
// Durable state for serial Fold Verification and opt-in Completion Review
// gates (ADR 0271). Raw SQL handles PostgreSQL-specific tenant-scoped FKs,
// CHECKs, partial unique serialization/open-gate indexes, and forced RLS.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0341_fold_verification_and_completion_reviews", "execution")
		.add_dependency("execution", "0340_script_tool_model_calls")
		.add_dependency("workspaces", "0161_completion_review_overrides")
		.atomic(true)
		.add_operation(Operation::CreateTable {
			name: "execution_fold_verifications".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("scratch_space_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("target_kind", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("target_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("task_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("run_id", FieldType::Uuid).with_not_null(false),
				ColumnDefinition::new("status", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("completion_key", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("attempt_count", FieldType::Integer)
					.with_not_null(true)
					.with_default(Some("1".to_owned())),
				ColumnDefinition::new("target_version_id", FieldType::Uuid).with_not_null(false),
				ColumnDefinition::new("candidate_digest", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("command_passed", FieldType::Boolean).with_not_null(false),
				ColumnDefinition::new("command_exit_code", FieldType::Integer).with_not_null(false),
				ColumnDefinition::new("integration_verdict", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("failure_kind", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("judge_attempt_id", FieldType::Uuid).with_not_null(false),
				ColumnDefinition::new("judge_request_digest", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("judge_replay_key", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("detail", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("created_at", FieldType::TimestampTz).with_not_null(true),
				ColumnDefinition::new("updated_at", FieldType::TimestampTz).with_not_null(true),
			],
			constraints: vec![],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateTable {
			name: "execution_completion_reviews".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("node", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("thread_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("root_task_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("run_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("scratch_space_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("status", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("thread_revision", FieldType::BigInteger).with_not_null(true),
				ColumnDefinition::new("verified_space_base_version_id", FieldType::Uuid)
					.with_not_null(false),
				ColumnDefinition::new("prior_space_base_version_id", FieldType::Uuid)
					.with_not_null(false),
				ColumnDefinition::new("candidate_digest", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("completion_key", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("outcome_snapshot", FieldType::Jsonb).with_not_null(false),
				ColumnDefinition::new("detail", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("decided_by", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("decided_at", FieldType::TimestampTz).with_not_null(false),
				ColumnDefinition::new("created_at", FieldType::TimestampTz).with_not_null(true),
				ColumnDefinition::new("updated_at", FieldType::TimestampTz).with_not_null(true),
			],
			constraints: vec![],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0341_fold_verification_and_completion_reviews.sql")
				.into(),
			reverse_sql: Some(
				include_str!("sql/backward/0341_fold_verification_and_completion_reviews.sql")
					.into(),
			),
		})
}
