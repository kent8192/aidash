// reinhardt-migration-source: 1
// Durable event intake (#1656, ADR 0214): add sequence ordering, replay/loop/retry
// columns, topic Triggers and while_busy modes on duty_triggers, and
// duty_delayed_events; checks, partial indexes, data migration, and dropping
// duty_pending_events follow in 0140_durable_event_intake_checks.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0139_durable_event_intake", "workspaces")
		.add_dependency("workspaces", "0138_webhook_secret_deletions")
		.atomic(true)
		.add_operation(Operation::AddColumn {
			table: "duty_triggers".into(),
			column: ColumnDefinition::new("node", FieldType::Text),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "duty_triggers".into(),
			column: ColumnDefinition::new("topic", FieldType::Text),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "duty_triggers".into(),
			column: ColumnDefinition::new("while_busy", FieldType::Text),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "duty_triggers".into(),
			column: ColumnDefinition::new("allow_own_events", FieldType::Boolean),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "duty_events".into(),
			column: ColumnDefinition::new("seq", FieldType::BigInteger),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "duty_events".into(),
			column: ColumnDefinition::new("source", FieldType::Text),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "duty_events".into(),
			column: ColumnDefinition::new("topic", FieldType::Text),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "duty_events".into(),
			column: ColumnDefinition::new("event_key", FieldType::Text),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "duty_events".into(),
			column: ColumnDefinition::new("event_id", FieldType::Uuid),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "duty_events".into(),
			column: ColumnDefinition::new("cause_task_id", FieldType::Uuid),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "duty_events".into(),
			column: ColumnDefinition::new("cause_duty_id", FieldType::Uuid),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "duty_events".into(),
			column: ColumnDefinition::new("chain_depth", FieldType::Integer),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "duty_events".into(),
			column: ColumnDefinition::new("redelivered_from", FieldType::Uuid),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "duty_events".into(),
			column: ColumnDefinition::new("attempts", FieldType::Integer),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "duty_events".into(),
			column: ColumnDefinition::new("next_retry_at", FieldType::TimestampTz),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "duty_events".into(),
			column: ColumnDefinition::new("payload_bytes", FieldType::BigInteger),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "duty_events".into(),
			column: ColumnDefinition::new("payload_visible", FieldType::Boolean),
			mysql_options: None,
		})
		// Reinhardt has no typed operation to backfill NOT NULL columns or initialize duty_events_seq.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0139_durable_event_intake_backfill.sql").to_owned(),
			reverse_sql: Some(
				include_str!("sql/backward/0139_durable_event_intake_backfill.sql").to_owned(),
			),
		})
		.add_operation(Operation::AlterColumn {
			table: "duty_triggers".into(),
			column: "while_busy".into(),
			old_definition: Some(ColumnDefinition::new("while_busy", FieldType::Text)),
			new_definition: ColumnDefinition::new("while_busy", FieldType::Text).with_not_null(true),
			mysql_options: None,
		})
		.add_operation(Operation::AlterColumn {
			table: "duty_triggers".into(),
			column: "allow_own_events".into(),
			old_definition: Some(ColumnDefinition::new(
				"allow_own_events",
				FieldType::Boolean,
			)),
			new_definition: ColumnDefinition::new("allow_own_events", FieldType::Boolean)
				.with_not_null(true),
			mysql_options: None,
		})
		.add_operation(Operation::AlterColumn {
			table: "duty_events".into(),
			column: "seq".into(),
			old_definition: Some(ColumnDefinition::new("seq", FieldType::BigInteger)),
			new_definition: ColumnDefinition::new("seq", FieldType::BigInteger).with_not_null(true),
			mysql_options: None,
		})
		.add_operation(Operation::AlterColumn {
			table: "duty_events".into(),
			column: "source".into(),
			old_definition: Some(ColumnDefinition::new("source", FieldType::Text)),
			new_definition: ColumnDefinition::new("source", FieldType::Text).with_not_null(true),
			mysql_options: None,
		})
		.add_operation(Operation::AlterColumn {
			table: "duty_events".into(),
			column: "event_id".into(),
			old_definition: Some(ColumnDefinition::new("event_id", FieldType::Uuid)),
			new_definition: ColumnDefinition::new("event_id", FieldType::Uuid).with_not_null(true),
			mysql_options: None,
		})
		.add_operation(Operation::AlterColumn {
			table: "duty_events".into(),
			column: "chain_depth".into(),
			old_definition: Some(ColumnDefinition::new("chain_depth", FieldType::Integer)),
			new_definition: ColumnDefinition::new("chain_depth", FieldType::Integer)
				.with_not_null(true),
			mysql_options: None,
		})
		.add_operation(Operation::AlterColumn {
			table: "duty_events".into(),
			column: "attempts".into(),
			old_definition: Some(ColumnDefinition::new("attempts", FieldType::Integer)),
			new_definition: ColumnDefinition::new("attempts", FieldType::Integer)
				.with_not_null(true),
			mysql_options: None,
		})
		.add_operation(Operation::AlterColumn {
			table: "duty_events".into(),
			column: "payload_bytes".into(),
			old_definition: Some(ColumnDefinition::new(
				"payload_bytes",
				FieldType::BigInteger,
			)),
			new_definition: ColumnDefinition::new("payload_bytes", FieldType::BigInteger)
				.with_not_null(true),
			mysql_options: None,
		})
		.add_operation(Operation::AlterColumn {
			table: "duty_events".into(),
			column: "payload_visible".into(),
			old_definition: Some(ColumnDefinition::new(
				"payload_visible",
				FieldType::Boolean,
			)),
			new_definition: ColumnDefinition::new("payload_visible", FieldType::Boolean)
				.with_not_null(true),
			mysql_options: None,
		})
		// Reinhardt has no typed operation to bind duty_events.seq default to duty_events_seq.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0139_durable_event_intake_schema.sql").to_owned(),
			reverse_sql: Some(
				include_str!("sql/backward/0139_durable_event_intake_schema.sql").to_owned(),
			),
		})
		.add_operation(Operation::CreateTable {
			name: "duty_delayed_events".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("node", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("topic", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("event_key", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("event_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("payload", FieldType::Jsonb).with_not_null(true),
				ColumnDefinition::new("payload_bytes", FieldType::BigInteger).with_not_null(true),
				ColumnDefinition::new("deliver_at", FieldType::TimestampTz).with_not_null(true),
				ColumnDefinition::new("cause_task_id", FieldType::Uuid),
				ColumnDefinition::new("cause_duty_id", FieldType::Uuid),
				ColumnDefinition::new("chain_depth", FieldType::Integer).with_not_null(true),
				ColumnDefinition::new("created_at", FieldType::TimestampTz).with_not_null(true),
				ColumnDefinition::new("updated_at", FieldType::TimestampTz).with_not_null(true),
			],
			constraints: vec![],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		// PostgreSQL forced row-level security for duty_delayed_events requires SQL.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0139_durable_event_intake.sql").to_owned(),
			reverse_sql: Some(
				include_str!("sql/backward/0139_durable_event_intake.sql").to_owned(),
			),
		})
}
