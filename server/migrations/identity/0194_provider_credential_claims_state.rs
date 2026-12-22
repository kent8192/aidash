// reinhardt-migration-source: 1
// ORM state for durable Provider Credential claims (#2015, ADR 0006, ADR 0234).
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0194_provider_credential_claims_state", "identity")
		.add_dependency("identity", "0193_provider_credential_claims")
		.state_only(true)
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
			constraints: vec![],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
}
