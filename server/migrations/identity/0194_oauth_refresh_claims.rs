// reinhardt-migration-source: 1
// Durable cross-worker OAuth refresh claims for MCP OAuth Connections (#2015,
// ADR 0100, ADR 0234). One row per OAuth Connection stores a monotonic fencing
// generation, lease owner/expiry, dispatch phase, and intent version so token
// refreshes run with no open database transaction and expired dispatched claims
// transition to `uncertain` instead of silently re-sending a rotating token.
// Forced RLS requires raw SQL.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0194_oauth_refresh_claims", "identity")
		.add_dependency("identity", "0193_site_signin_claims_state")
		.database_only(true)
		.atomic(true)
		.add_operation(Operation::CreateTable {
			name: "oauth_connection_refresh_claims".to_owned(),
			columns: vec![
				ColumnDefinition::new("oauth_connection_id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("subject", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("state", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("generation", FieldType::BigInteger).with_not_null(true),
				ColumnDefinition::new("owner_token", FieldType::Uuid).with_not_null(false),
				ColumnDefinition::new("lease_until", FieldType::TimestampTz).with_not_null(false),
				ColumnDefinition::new("base_revision", FieldType::BigInteger).with_not_null(false),
				ColumnDefinition::new("intent_version", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("updated_at", FieldType::TimestampTz).with_not_null(true),
			],
			constraints: vec![
				Constraint::ForeignKey {
					name: "oauth_connection_refresh_claims_tenant_root_fkey".to_owned(),
					columns: vec!["tenant".to_owned()],
					referenced_table: "tenants".to_owned(),
					referenced_columns: vec!["name".to_owned()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "oauth_connection_refresh_claims_connection_fkey".to_owned(),
					columns: vec!["oauth_connection_id".to_owned()],
					referenced_table: "oauth_connections".to_owned(),
					referenced_columns: vec!["id".to_owned()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "oauth_connection_refresh_claims_state".to_owned(),
					expression: r#"generation > 0 AND state IN ('idle','claimed','dispatched','uncertain','disconnecting') AND ((state IN ('idle','disconnecting') AND owner_token IS NULL AND lease_until IS NULL AND base_revision IS NULL AND intent_version IS NULL) OR (state = 'claimed' AND owner_token IS NOT NULL AND lease_until IS NOT NULL AND base_revision IS NOT NULL AND base_revision > 0 AND intent_version IS NULL) OR (state = 'dispatched' AND owner_token IS NOT NULL AND lease_until IS NOT NULL AND base_revision IS NOT NULL AND base_revision > 0 AND intent_version IS NOT NULL) OR (state = 'uncertain' AND owner_token IS NULL AND lease_until IS NULL AND base_revision IS NOT NULL AND base_revision > 0))"#.to_owned(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateIndex {
			table: "oauth_connection_refresh_claims".into(),
			columns: vec!["tenant".into(), "subject".into(), "oauth_connection_id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0194_oauth_refresh_claims_rls.sql").into(),
			reverse_sql: Some(
				include_str!("sql/backward/0194_oauth_refresh_claims_rls.sql").into(),
			),
		})
}
