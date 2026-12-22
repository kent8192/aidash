// reinhardt-migration-source: 1
// ORM state for durable OAuth Connection refresh claims (#2015, ADR 0100, ADR 0234).
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0190_oauth_refresh_claims_state", "identity")
		.add_dependency("identity", "0189_oauth_refresh_claims")
		.state_only(true)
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
			constraints: vec![],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "oauth_connection_refresh_claims".to_owned(),
			constraint: Constraint::ForeignKey {
				name: "oauth_connection_refresh_claims_connection_fkey".to_owned(),
				columns: vec!["oauth_connection_id".to_owned()],
				referenced_table: "oauth_connections".to_owned(),
				referenced_columns: vec!["id".to_owned()],
				on_delete: ForeignKeyAction::Cascade,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
}
