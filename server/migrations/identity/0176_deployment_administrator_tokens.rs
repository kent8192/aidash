// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0176_deployment_administrator_tokens", "identity")
		.add_dependency("identity", "0135_topology_max_rounds")
		.atomic(true)
		.add_operation(Operation::CreateTable {
			name: "deployment_administrator_tokens".into(),
			columns: vec![
				ColumnDefinition::new("token_hash", FieldType::Binary)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("identity_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("grant_revision", FieldType::BigInteger).with_not_null(true),
				ColumnDefinition::new("expires_at", FieldType::TimestampTz).with_not_null(true),
			],
			constraints: vec![],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::DropColumn {
			table: "tenant_invitations".into(),
			column: "issued_by_token_hash".into(),
			old_definition: Some(
				ColumnDefinition::new("issued_by_token_hash", FieldType::Binary)
					.with_not_null(false),
			),
		})
}
