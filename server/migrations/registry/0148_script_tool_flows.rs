// reinhardt-migration-source: 1
// Data flows a Tenant Administrator approved for one Script tool version in one
// Node (#1657 d7, #1868 d16). A row is an approval and stays after it was
// withdrawn, so that it says who allowed what, and until when.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0148_script_tool_flows", "registry")
		.add_dependency("registry", "0147_app_kind_state")
		.database_only(true)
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
			constraints: vec![
				// A Collection is approved by its ID: another one may take its name.
				Constraint::Check {
					name: "script_tool_flows_collection_check".into(),
					expression: "(target LIKE 'collection:%') = (collection_id IS NOT NULL)".into(),
				},
				Constraint::Check {
					name: "script_tool_flows_withdrawn_check".into(),
					expression: "(withdrawn_by IS NULL) = (withdrawn_at IS NULL)".into(),
				},
				Constraint::ForeignKey {
					name: "script_tool_flows_tenant_fkey".into(),
					columns: vec!["tenant".into()],
					referenced_table: "tenants".into(),
					referenced_columns: vec!["name".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "script_tool_flows".into(),
			name: "script_tool_flows_one_approval".into(),
			columns: vec![
				"tenant".into(),
				"node".into(),
				"tool_id".into(),
				"tool_version".into(),
				"source".into(),
				"target".into(),
			],
			unique: true,
			index_type: Some(IndexType::BTree),
			where_clause: Some("withdrawn_at IS NULL".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
}
