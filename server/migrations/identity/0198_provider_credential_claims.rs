// reinhardt-migration-source: 1
// Durable per-Tenant claim table for Provider Credentials (#2015, ADR 0006,
// ADR 0234). Serializes creates, rotations, revocations, deletions, bindings,
// and reconciliation without holding a DB transaction or advisory lock across
// validator or Secret Store I/O. Forced RLS requires raw SQL.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0198_provider_credential_claims", "identity")
		.add_dependency("identity", "0197_tenant_secret_claims_state")
		.database_only(true)
		.atomic(true)
		.add_operation(Operation::CreateTable {
			name: "provider_credential_claims".to_owned(),
			columns: vec![
				ColumnDefinition::new("tenant", FieldType::Text)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("generation", FieldType::BigInteger).with_not_null(true),
				ColumnDefinition::new("owner_token", FieldType::Uuid).with_not_null(false),
				ColumnDefinition::new("lease_until", FieldType::TimestampTz).with_not_null(false),
				ColumnDefinition::new("updated_at", FieldType::TimestampTz).with_not_null(true),
			],
			constraints: vec![
				Constraint::ForeignKey {
					name: "provider_credential_claims_tenant_root_fkey".to_owned(),
					columns: vec!["tenant".to_owned()],
					referenced_table: "tenants".to_owned(),
					referenced_columns: vec!["name".to_owned()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "provider_credential_claims_lease_check".to_owned(),
					expression: "generation > 0 AND ((owner_token IS NULL AND lease_until IS NULL) OR (owner_token IS NOT NULL AND lease_until IS NOT NULL))".to_owned(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0198_provider_credential_claims_rls.sql").into(),
			reverse_sql: Some(
				include_str!("sql/backward/0198_provider_credential_claims_rls.sql").into(),
			),
		})
}
