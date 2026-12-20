// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0078_drive_index_staging_state", "knowledge")
		.add_dependency("knowledge", "0077_drive_index_staging")
		.atomic(true)
		.state_only(true)
		.add_operation(Operation::CreateTable {
			name: "drive_index_builds".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("request_id", FieldType::Uuid).with_not_null(false),
				ColumnDefinition::new("revision", FieldType::BigInteger).with_not_null(true),
				ColumnDefinition::new("target", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("owner", FieldType::Uuid).with_not_null(false),
				ColumnDefinition::new("lease_until", FieldType::TimestampTz).with_not_null(true),
			],
			constraints: vec![],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateTable {
			name: "drive_index_inputs".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("build_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("entry_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("version", FieldType::BigInteger).with_not_null(true),
				ColumnDefinition::new("digest", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("embedding_key", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("state", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("reason", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("passage_count", FieldType::BigInteger).with_not_null(false),
			],
			constraints: vec![],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateTable {
			name: "drive_index_parts".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("input_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("ordinal", FieldType::BigInteger).with_not_null(true),
				ColumnDefinition::new("start_line", FieldType::BigInteger).with_not_null(false),
				ColumnDefinition::new("end_line", FieldType::BigInteger).with_not_null(false),
				ColumnDefinition::new("body", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("vector", FieldType::Jsonb).with_not_null(true),
			],
			constraints: vec![],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
}
