// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0078_dreaming_state", "knowledge")
		.add_dependency("knowledge", "0077_dreaming")
		.atomic(true)
		.state_only(true)
		.add_operation(Operation::CreateTable {
			name: "memory_dreaming_routes".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("owner", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("revision", FieldType::BigInteger).with_not_null(true),
				ColumnDefinition::new("enabled", FieldType::Boolean).with_not_null(true),
				ColumnDefinition::new("selection", FieldType::Jsonb).with_not_null(false),
				ColumnDefinition::new("payer", FieldType::Jsonb).with_not_null(false),
				ColumnDefinition::new("daily_calls", FieldType::BigInteger).with_not_null(true),
				ColumnDefinition::new("deferral", FieldType::Text).with_not_null(false),
			],
			constraints: vec![],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateTable {
			name: "memory_dreaming_usage".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("owner", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("day_number", FieldType::BigInteger).with_not_null(true),
				ColumnDefinition::new("calls", FieldType::BigInteger).with_not_null(true),
			],
			constraints: vec![],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
}
