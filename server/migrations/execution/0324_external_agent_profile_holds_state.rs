// reinhardt-migration-source: 1
// ORM state for 0323_external_agent_profile_holds (ADR 0252).
// Physical tenant and profile foreign keys, check constraints, indexes, and RLS live in 0323.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0324_external_agent_profile_holds_state", "execution")
		.add_dependency("execution", "0323_external_agent_profile_holds")
		.state_only(true)
		.atomic(true)
		.add_operation(Operation::AddColumn {
			table: "workload_egress_credentials".into(),
			column: ColumnDefinition::new("key_owner", FieldType::Text),
			mysql_options: None,
		})
		.add_operation(Operation::CreateTable {
			name: "external_agent_profiles".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_primary_key(true)
					.with_not_null(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("scope_key", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("requester_subject", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("harness", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("credential_generation", FieldType::BigInteger)
					.with_not_null(true)
					.with_default(Some("1".into())),
				ColumnDefinition::new("state", FieldType::Jsonb).with_not_null(true),
				ColumnDefinition::new("due_at", FieldType::TimestampTz),
				ColumnDefinition::new("updated_at", FieldType::TimestampTz).with_not_null(true),
			],
			constraints: vec![],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateTable {
			name: "external_agent_profile_waits".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_primary_key(true)
					.with_not_null(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("scope_key", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("hold_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("hold_generation", FieldType::BigInteger).with_not_null(true),
				ColumnDefinition::new("hold_kind", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("run_id", FieldType::Uuid),
				ColumnDefinition::new("card_thread_id", FieldType::Uuid),
				ColumnDefinition::new("queue_name", FieldType::Text),
				ColumnDefinition::new("item_id", FieldType::Text),
				ColumnDefinition::new("attempt", FieldType::Integer),
				ColumnDefinition::new("participant", FieldType::Text),
				ColumnDefinition::new("operation_id", FieldType::Uuid),
				ColumnDefinition::new("status", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("resolution", FieldType::Jsonb),
				ColumnDefinition::new("created_at", FieldType::TimestampTz).with_not_null(true),
				ColumnDefinition::new("resolved_at", FieldType::TimestampTz),
				ColumnDefinition::new("delivered_at", FieldType::TimestampTz),
			],
			constraints: vec![],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateTable {
			name: "external_agent_aimd_signals".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_primary_key(true)
					.with_not_null(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("run_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("kind", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("retry_after_until", FieldType::TimestampTz),
				ColumnDefinition::new("observed_at", FieldType::TimestampTz).with_not_null(true),
			],
			constraints: vec![Constraint::ForeignKey {
				name: "external_agent_aimd_signals_run_fk".into(),
				columns: vec!["tenant".into(), "run_id".into()],
				referenced_table: "task_executions".into(),
				referenced_columns: vec!["tenant".into(), "id".into()],
				on_delete: ForeignKeyAction::Cascade,
				on_update: ForeignKeyAction::Restrict,
				deferrable: None,
			}],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
}
