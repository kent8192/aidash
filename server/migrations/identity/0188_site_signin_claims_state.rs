// reinhardt-migration-source: 1
// ORM state for durable Saved Site Sign-in claims (#2015, ADR 0164, ADR 0234).
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0188_site_signin_claims_state", "identity")
		.add_dependency("identity", "0187_site_signin_claims")
		.state_only(true)
		.atomic(true)
		.add_operation(Operation::CreateTable {
			name: "site_signin_claims".to_owned(),
			columns: vec![
				ColumnDefinition::new("owner_key", FieldType::Text)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("subject", FieldType::Text).with_not_null(true),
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
		.add_operation(Operation::AddConstraintDefinition {
			table: "site_signin_claims".to_owned(),
			constraint: Constraint::Unique {
				name: "site_signin_claims_owner_key_unique".to_owned(),
				columns: vec!["tenant".to_owned(), "subject".to_owned()],
			},
		})
}
