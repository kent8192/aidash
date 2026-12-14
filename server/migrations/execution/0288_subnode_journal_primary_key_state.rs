// reinhardt-migration-source: 1
// Record each component of the existing composite primary keys in model state.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0288_subnode_journal_primary_key_state", "execution")
		.add_dependency("execution", "0287_subnode_journal_index_state")
		.state_only(true)
		.add_operation(Operation::AlterColumn {
			table: "subnode_journal_events".into(),
			column: "sequence".into(),
			old_definition: Some(
				ColumnDefinition::new("sequence", FieldType::BigInteger).with_not_null(true),
			),
			new_definition: ColumnDefinition::new("sequence", FieldType::BigInteger)
				.with_not_null(true)
				.with_primary_key(true),
			mysql_options: None,
		})
		.add_operation(Operation::AlterColumn {
			table: "subnode_journal_events".into(),
			column: "subnode".into(),
			old_definition: Some(
				ColumnDefinition::new("subnode", FieldType::Uuid).with_not_null(true),
			),
			new_definition: ColumnDefinition::new("subnode", FieldType::Uuid)
				.with_not_null(true)
				.with_primary_key(true),
			mysql_options: None,
		})
		.add_operation(Operation::AlterColumn {
			table: "subnode_journal_items".into(),
			column: "item".into(),
			old_definition: Some(
				ColumnDefinition::new("item", FieldType::Text).with_not_null(true),
			),
			new_definition: ColumnDefinition::new("item", FieldType::Text)
				.with_not_null(true)
				.with_primary_key(true),
			mysql_options: None,
		})
		.add_operation(Operation::AlterColumn {
			table: "subnode_journal_items".into(),
			column: "queue".into(),
			old_definition: Some(
				ColumnDefinition::new("queue", FieldType::Text).with_not_null(true),
			),
			new_definition: ColumnDefinition::new("queue", FieldType::Text)
				.with_not_null(true)
				.with_primary_key(true),
			mysql_options: None,
		})
		.add_operation(Operation::AlterColumn {
			table: "subnode_journal_items".into(),
			column: "subnode".into(),
			old_definition: Some(
				ColumnDefinition::new("subnode", FieldType::Uuid).with_not_null(true),
			),
			new_definition: ColumnDefinition::new("subnode", FieldType::Uuid)
				.with_not_null(true)
				.with_primary_key(true),
			mysql_options: None,
		})
		.add_operation(Operation::AlterColumn {
			table: "subnode_journal_participants".into(),
			column: "participant".into(),
			old_definition: Some(
				ColumnDefinition::new("participant", FieldType::Text).with_not_null(true),
			),
			new_definition: ColumnDefinition::new("participant", FieldType::Text)
				.with_not_null(true)
				.with_primary_key(true),
			mysql_options: None,
		})
		.add_operation(Operation::AlterColumn {
			table: "subnode_journal_participants".into(),
			column: "subnode".into(),
			old_definition: Some(
				ColumnDefinition::new("subnode", FieldType::Uuid).with_not_null(true),
			),
			new_definition: ColumnDefinition::new("subnode", FieldType::Uuid)
				.with_not_null(true)
				.with_primary_key(true),
			mysql_options: None,
		})
}
