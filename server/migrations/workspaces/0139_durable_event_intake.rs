// reinhardt-migration-source: 1
// Durable event intake (#1656, ADR 0214): absorb duty_pending_events into
// duty_events with monotonic sequence ordering, replay/loop/retry metadata,
// topic Triggers and while_busy modes on duty_triggers, and
// duty_delayed_events with PostgreSQL sequences, partial indexes, checks, and
// row-level security.
use reinhardt::db::migrations::prelude::*;

fn col_nullable(name: &str, field_type: FieldType) -> ColumnDefinition {
	ColumnDefinition::new(name, field_type)
}

fn alter_not_null(table: &str, name: &str, field_type: FieldType) -> Operation {
	Operation::AlterColumn {
		table: table.into(),
		column: name.into(),
		old_definition: Some(ColumnDefinition::new(name, field_type.clone())),
		new_definition: ColumnDefinition::new(name, field_type).with_not_null(true),
		mysql_options: None,
	}
}

fn plain_index(table: &str, name: &str, columns: &[&str]) -> Operation {
	Operation::CreateNamedIndex {
		table: table.into(),
		name: name.into(),
		columns: columns.iter().map(|c| (*c).to_owned()).collect(),
		unique: false,
		index_type: Some(IndexType::BTree),
		where_clause: None,
		concurrently: false,
		expressions: None,
		mysql_options: None,
		operator_class: None,
	}
}

pub(super) fn migration() -> Migration {
	Migration::new("0139_durable_event_intake", "workspaces")
		.add_dependency("workspaces", "0138_webhook_secret_deletions")
		.atomic(true)
		.add_operation(Operation::AddColumn {
			table: "duty_triggers".into(),
			column: col_nullable("node", FieldType::Text),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "duty_triggers".into(),
			column: col_nullable("topic", FieldType::Text),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "duty_triggers".into(),
			column: col_nullable("while_busy", FieldType::Text),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "duty_triggers".into(),
			column: col_nullable("allow_own_events", FieldType::Boolean),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "duty_events".into(),
			column: col_nullable("seq", FieldType::BigInteger),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "duty_events".into(),
			column: col_nullable("source", FieldType::Text),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "duty_events".into(),
			column: col_nullable("topic", FieldType::Text),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "duty_events".into(),
			column: col_nullable("event_key", FieldType::Text),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "duty_events".into(),
			column: col_nullable("event_id", FieldType::Uuid),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "duty_events".into(),
			column: col_nullable("cause_task_id", FieldType::Uuid),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "duty_events".into(),
			column: col_nullable("cause_duty_id", FieldType::Uuid),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "duty_events".into(),
			column: col_nullable("chain_depth", FieldType::Integer),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "duty_events".into(),
			column: col_nullable("redelivered_from", FieldType::Uuid),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "duty_events".into(),
			column: col_nullable("attempts", FieldType::Integer),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "duty_events".into(),
			column: col_nullable("next_retry_at", FieldType::TimestampTz),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "duty_events".into(),
			column: col_nullable("payload_bytes", FieldType::BigInteger),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "duty_events".into(),
			column: col_nullable("payload_visible", FieldType::Boolean),
			mysql_options: None,
		})
		// Backfill non-null fields and create duty_events_seq in received_at, id order.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0139_durable_event_intake_backfill.sql").to_owned(),
			reverse_sql: Some(
				include_str!("sql/backward/0139_durable_event_intake_backfill.sql").to_owned(),
			),
		})
		.add_operation(alter_not_null("duty_triggers", "while_busy", FieldType::Text))
		.add_operation(alter_not_null(
			"duty_triggers",
			"allow_own_events",
			FieldType::Boolean,
		))
		.add_operation(alter_not_null("duty_events", "seq", FieldType::BigInteger))
		.add_operation(alter_not_null("duty_events", "source", FieldType::Text))
		.add_operation(alter_not_null("duty_events", "event_id", FieldType::Uuid))
		.add_operation(alter_not_null(
			"duty_events",
			"chain_depth",
			FieldType::Integer,
		))
		.add_operation(alter_not_null("duty_events", "attempts", FieldType::Integer))
		.add_operation(alter_not_null(
			"duty_events",
			"payload_bytes",
			FieldType::BigInteger,
		))
		.add_operation(alter_not_null(
			"duty_events",
			"payload_visible",
			FieldType::Boolean,
		))
		// Attach seq default, update DB-only checks, migrate duty_pending_events, add partial indexes.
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
			constraints: vec![
				Constraint::ForeignKey {
					name: "duty_delayed_events_tenant_fkey".into(),
					columns: vec!["tenant".into()],
					referenced_table: "tenants".into(),
					referenced_columns: vec!["name".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::Restrict,
					deferrable: None,
				},
				Constraint::Unique {
					name: "duty_delayed_events_key".into(),
					columns: vec![
						"tenant".into(),
						"node".into(),
						"topic".into(),
						"event_key".into(),
					],
				},
				Constraint::Check {
					name: "duty_delayed_events_payload_check".into(),
					expression: "octet_length(payload::text) <= 1048576".into(),
				},
				Constraint::Check {
					name: "duty_delayed_events_depth_check".into(),
					expression: "chain_depth >= 0".into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(plain_index(
			"duty_events",
			"duty_events_by_duty",
			&["tenant", "duty_id", "seq"],
		))
		.add_operation(plain_index(
			"duty_events",
			"duty_events_payload_bytes",
			&["tenant", "payload_bytes"],
		))
		.add_operation(plain_index(
			"duty_delayed_events",
			"duty_delayed_events_due",
			&["deliver_at", "id"],
		))
		.add_operation(plain_index(
			"duty_delayed_events",
			"duty_delayed_events_payload_bytes",
			&["tenant", "payload_bytes"],
		))
		// PostgreSQL forced row-level security for duty_delayed_events requires SQL.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0139_durable_event_intake.sql").to_owned(),
			reverse_sql: Some(
				include_str!("sql/backward/0139_durable_event_intake.sql").to_owned(),
			),
		})
}
