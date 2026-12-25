// reinhardt-migration-source: 1
// ORM state for the Script tool tables added in 0138_script_tools (#1657).
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0140_script_tools_state", "registry")
		.add_dependency("registry", "0139_script_tools_rls")
		.state_only(true)
		.atomic(true)
		.add_operation(Operation::CreateTable {
			name: "script_tool_dependencies".into(),
			columns: vec![
				ColumnDefinition::new("tenant", FieldType::Text)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tool_id", FieldType::Text)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tool_version", FieldType::Text)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("ecosystem", FieldType::Text)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("lock_digest", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("digest", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("created_at", FieldType::TimestampTz).with_not_null(true),
			],
			constraints: vec![],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateTable {
			name: "script_tool_tests".into(),
			columns: vec![
				ColumnDefinition::new("tenant", FieldType::Text)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tool_id", FieldType::Text)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tool_version", FieldType::Text)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("name", FieldType::Text)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("passed", FieldType::Boolean).with_not_null(true),
				ColumnDefinition::new("output_digest", FieldType::Text),
				ColumnDefinition::new("error", FieldType::Text),
				ColumnDefinition::new("image_digest", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("ran_at", FieldType::TimestampTz).with_not_null(true),
			],
			constraints: vec![],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateTable {
			name: "script_tool_invocations".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("node", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("tool_id", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("tool_version", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("run_id", FieldType::Uuid),
				ColumnDefinition::new("task_id", FieldType::Uuid),
				ColumnDefinition::new("duty_id", FieldType::Uuid),
				ColumnDefinition::new("caller_kind", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("caller_subject", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("caller_scope", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("parent_invocation_id", FieldType::Uuid),
				ColumnDefinition::new("input", FieldType::Jsonb).with_not_null(true),
				ColumnDefinition::new("request_digest", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("output", FieldType::Jsonb),
				ColumnDefinition::new("dispatched_at", FieldType::TimestampTz),
				ColumnDefinition::new("image_digest", FieldType::Text),
				ColumnDefinition::new("idempotency_key", FieldType::Text),
				ColumnDefinition::new("replay", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("status", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("error", FieldType::Text),
				ColumnDefinition::new("logs", FieldType::Jsonb).with_not_null(true),
				ColumnDefinition::new("started_at", FieldType::TimestampTz).with_not_null(true),
				ColumnDefinition::new("ended_at", FieldType::TimestampTz),
			],
			constraints: vec![],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateTable {
			name: "script_tool_agent_calls".into(),
			columns: vec![
				ColumnDefinition::new("task_id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("node", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("run_id", FieldType::Uuid),
				ColumnDefinition::new("parent_invocation_id", FieldType::Uuid),
				ColumnDefinition::new("caller_task_id", FieldType::Uuid),
				ColumnDefinition::new("caller_subject", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("draft_digest", FieldType::Text),
				ColumnDefinition::new("request_digest", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("output_schema", FieldType::Jsonb),
				ColumnDefinition::new("event_key", FieldType::Text),
				ColumnDefinition::new("detached", FieldType::Boolean).with_not_null(true),
				ColumnDefinition::new("stopped_at", FieldType::TimestampTz),
				ColumnDefinition::new("created_at", FieldType::TimestampTz).with_not_null(true),
			],
			constraints: vec![],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
}
