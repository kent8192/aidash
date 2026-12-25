// reinhardt-migration-source: 1
// ORM state for the table added in 0143_script_tool_flows (#1657 d7).
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0145_script_tool_flows_state", "registry")
		.add_dependency("registry", "0144_script_tool_flows_rls")
		.state_only(true)
		.atomic(true)
		.add_operation(Operation::CreateTable {
			name: "script_tool_flows".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("node", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("tool_id", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("tool_version", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("source", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("target", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("collection_id", FieldType::Uuid),
				ColumnDefinition::new("approved_by", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("approved_at", FieldType::TimestampTz).with_not_null(true),
				ColumnDefinition::new("withdrawn_by", FieldType::Text),
				ColumnDefinition::new("withdrawn_at", FieldType::TimestampTz),
			],
			constraints: vec![],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
}
