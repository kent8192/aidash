// reinhardt-migration-source: 1
// Durable cross-worker OIDC refresh claims for Plan Connections (#2015,
// ADR 0007, ADR 0234). One row per Plan Connection stores a monotonic fencing
// generation, lease owner/expiry, dispatch phase, and intent version so HTTP
// refreshes run with no open database transaction and expired dispatched claims
// transition to `uncertain` instead of silently re-sending a rotating token.
// `ending` leases the same row to a disconnect or a retirement, so no refresh
// and no reconnection commits while its tokens are revoked and deleted.
// Physical forced RLS policies require raw SQL because Reinhardt cannot
// express forced row-level security.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0185_plan_refresh_claims", "identity")
		.add_dependency("identity", "0184_merge_decisions_and_inputs")
		.database_only(true)
		.atomic(true)
		.add_operation(Operation::CreateTable {
			name: "plan_connection_refresh_claims".to_owned(),
			columns: vec![
				ColumnDefinition::new("base_revision", FieldType::BigInteger).with_not_null(false),
				ColumnDefinition::new("generation", FieldType::BigInteger).with_not_null(true),
				ColumnDefinition::new("intent_version", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("lease_until", FieldType::TimestampTz).with_not_null(false),
				ColumnDefinition::new("owner_token", FieldType::Uuid).with_not_null(false),
				ColumnDefinition::new("plan_connection_id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("provider", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("state", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("subject", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("updated_at", FieldType::TimestampTz).with_not_null(true),
			],
			constraints: vec![
				Constraint::ForeignKey {
					name: "plan_connection_refresh_claims_tenant_root_fkey".to_owned(),
					columns: vec!["tenant".to_owned()],
					referenced_table: "tenants".to_owned(),
					referenced_columns: vec!["name".to_owned()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "plan_connection_refresh_claims_owner_target".to_owned(),
					columns: vec![
						"tenant".to_owned(),
						"subject".to_owned(),
						"provider".to_owned(),
						"plan_connection_id".to_owned(),
					],
					referenced_table: "plan_connections".to_owned(),
					referenced_columns: vec![
						"tenant".to_owned(),
						"subject".to_owned(),
						"provider".to_owned(),
						"id".to_owned(),
					],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "plan_connection_refresh_claims_state".to_owned(),
					expression: r#"provider = 'chatgpt' AND generation > 0 AND state IN ('idle','claimed','dispatched','uncertain','ending') AND ((state = 'idle' AND owner_token IS NULL AND lease_until IS NULL AND base_revision IS NULL AND intent_version IS NULL) OR (state = 'claimed' AND owner_token IS NOT NULL AND lease_until IS NOT NULL AND base_revision IS NOT NULL AND base_revision > 0 AND intent_version IS NULL) OR (state = 'dispatched' AND owner_token IS NOT NULL AND lease_until IS NOT NULL AND base_revision IS NOT NULL AND base_revision > 0 AND intent_version IS NOT NULL) OR (state = 'uncertain' AND owner_token IS NULL AND lease_until IS NULL AND base_revision IS NOT NULL AND base_revision > 0) OR (state = 'ending' AND owner_token IS NOT NULL AND lease_until IS NOT NULL AND base_revision IS NOT NULL AND base_revision > 0))"#.to_owned(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateIndex {
			table: "plan_connection_refresh_claims".into(),
			columns: vec![
				"tenant".into(),
				"subject".into(),
				"provider".into(),
				"plan_connection_id".into(),
			],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0185_plan_refresh_claims_rls.sql").into(),
			reverse_sql: Some(
				include_str!("sql/backward/0185_plan_refresh_claims_rls.sql").into(),
			),
		})
}
