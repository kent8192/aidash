// reinhardt-migration-source: 1
// Profile Coordinator state, durable per-Run / per-Work-Queue wait subscriptions,
// and ACP AIMD signals (ADR 0252).
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0323_external_agent_profile_holds", "execution")
		.add_dependency("execution", "0322_merge_provider_usage")
		.database_only(true)
		.atomic(true)
		// Whose API key an External Agent job was sent with.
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
			constraints: vec![
				Constraint::ForeignKey {
					name: "external_agent_profiles_tenant_fkey".into(),
					columns: vec!["tenant".into()],
					referenced_table: "tenants".into(),
					referenced_columns: vec!["name".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Unique {
					name: "external_agent_profiles_scope_uniq".into(),
					columns: vec!["tenant".into(), "scope_key".into()],
				},
				Constraint::Check {
					name: "external_agent_profiles_generation_pos".into(),
					expression: "credential_generation >= 1".into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "external_agent_profiles".into(),
			name: "external_agent_profiles_due_idx".into(),
			columns: vec!["due_at".into(), "id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: Some("due_at IS NOT NULL".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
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
			constraints: vec![
				Constraint::ForeignKey {
					name: "external_agent_profile_waits_tenant_fkey".into(),
					columns: vec!["tenant".into()],
					referenced_table: "tenants".into(),
					referenced_columns: vec!["name".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				// The parent row exists before anyone can wait for its hold.
				Constraint::ForeignKey {
					name: "external_agent_profile_waits_profile_fkey".into(),
					columns: vec!["tenant".into(), "scope_key".into()],
					referenced_table: "external_agent_profiles".into(),
					referenced_columns: vec!["tenant".into(), "scope_key".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "external_agent_profile_waits_kind_check".into(),
					expression: "hold_kind IN ('sign_in','api_key','allowance_outage')".into(),
				},
				Constraint::Check {
					name: "external_agent_profile_waits_status_check".into(),
					expression: "status IN ('waiting','ready','delivered')".into(),
				},
				Constraint::Check {
					name: "external_agent_profile_waits_generation_pos".into(),
					expression: "hold_generation >= 1".into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "external_agent_profile_waits".into(),
			name: "external_agent_profile_waits_status_idx".into(),
			columns: vec!["tenant".into(), "status".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "external_agent_profile_waits".into(),
			name: "external_agent_profile_waits_hold_idx".into(),
			columns: vec![
				"tenant".into(),
				"scope_key".into(),
				"hold_id".into(),
				"hold_generation".into(),
			],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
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
			constraints: vec![
				Constraint::ForeignKey {
					name: "external_agent_aimd_signals_tenant_fkey".into(),
					columns: vec!["tenant".into()],
					referenced_table: "tenants".into(),
					referenced_columns: vec!["name".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "external_agent_aimd_signals_run_fk".into(),
					columns: vec!["tenant".into(), "run_id".into()],
					referenced_table: "task_executions".into(),
					referenced_columns: vec!["tenant".into(), "id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::Restrict,
					deferrable: None,
				},
				Constraint::Check {
					name: "external_agent_aimd_signals_kind_check".into(),
					expression: "kind IN ('response','throttle','disconnect')".into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "external_agent_aimd_signals".into(),
			name: "external_agent_aimd_signals_run_observed_idx".into(),
			columns: vec!["tenant".into(), "run_id".into(), "observed_at".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		// PostgreSQL RLS policies have no Reinhardt migration operation.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0323_external_agent_profile_holds.sql").into(),
			reverse_sql: Some(
				include_str!("sql/backward/0323_external_agent_profile_holds.sql").into(),
			),
		})
}
