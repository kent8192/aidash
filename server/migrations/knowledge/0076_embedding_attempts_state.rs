// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0076_embedding_attempts_state", "knowledge")
		.add_dependency("knowledge", "0075_embedding_attempts")
		.atomic(true)
		.state_only(true)
		.add_operation(Operation::CreateTable {
			name: "embedding_attempts".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("build", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("portion", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("source", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("source_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("source_revision", FieldType::BigInteger).with_not_null(true),
				ColumnDefinition::new("digest", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("ordinal", FieldType::BigInteger).with_not_null(true),
				ColumnDefinition::new("target", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("origin", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("head", FieldType::Boolean).with_not_null(true),
				ColumnDefinition::new("approval", FieldType::Uuid).with_not_null(false),
				ColumnDefinition::new("state", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("started_at", FieldType::TimestampTz).with_not_null(true),
				ColumnDefinition::new("decision", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("decided_by", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("decided_at", FieldType::TimestampTz).with_not_null(false),
				ColumnDefinition::new("vector", FieldType::Jsonb).with_not_null(false),
			],
			constraints: vec![],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
}
