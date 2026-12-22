// reinhardt-migration-source: 1
// ORM state for the five versioned collection tables and the two new
// duty_triggers columns added in 0147_collections (#1655).
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0149_collections_state", "workspaces")
		.add_dependency("workspaces", "0148_collections_row_level_security")
		.state_only(true)
		.atomic(true)
		.add_operation(Operation::CreateTable {
			name: "collections".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("node", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("name", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("retention_days", FieldType::Integer),
				ColumnDefinition::new("created_by", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("created_at", FieldType::TimestampTz).with_not_null(true),
				ColumnDefinition::new("deleted_at", FieldType::TimestampTz),
				ColumnDefinition::new("deleted_by", FieldType::Text),
				ColumnDefinition::new("purge_after", FieldType::TimestampTz),
			],
			constraints: vec![],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateTable {
			name: "collection_rules".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("node", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("collection_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("field_path", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("kind", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("value_type", FieldType::Text),
				ColumnDefinition::new("target_collection_id", FieldType::Uuid),
				ColumnDefinition::new("created_by", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("created_at", FieldType::TimestampTz).with_not_null(true),
			],
			constraints: vec![
				Constraint::ForeignKey {
					name: "collection_rules_collection_fkey".into(),
					columns: vec!["tenant".into(), "node".into(), "collection_id".into()],
					referenced_table: "collections".into(),
					referenced_columns: vec!["tenant".into(), "node".into(), "id".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "collection_rules_target_fkey".into(),
					columns: vec![
						"tenant".into(),
						"node".into(),
						"target_collection_id".into(),
					],
					referenced_table: "collections".into(),
					referenced_columns: vec!["tenant".into(), "node".into(), "id".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateTable {
			name: "collection_records".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("node", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("collection_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("version", FieldType::BigInteger).with_not_null(true),
				ColumnDefinition::new("data", FieldType::Jsonb).with_not_null(true),
				ColumnDefinition::new("payload_bytes", FieldType::BigInteger).with_not_null(true),
				ColumnDefinition::new("created_by", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("created_at", FieldType::TimestampTz).with_not_null(true),
				ColumnDefinition::new("updated_by", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("updated_at", FieldType::TimestampTz).with_not_null(true),
				ColumnDefinition::new("deleted_at", FieldType::TimestampTz),
				ColumnDefinition::new("deleted_by", FieldType::Text),
				ColumnDefinition::new("purge_after", FieldType::TimestampTz),
			],
			constraints: vec![Constraint::ForeignKey {
				name: "collection_records_collection_fkey".into(),
				columns: vec!["tenant".into(), "node".into(), "collection_id".into()],
				referenced_table: "collections".into(),
				referenced_columns: vec!["tenant".into(), "node".into(), "id".into()],
				on_delete: ForeignKeyAction::NoAction,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			}],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateTable {
			name: "collection_record_versions".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("node", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("collection_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("record_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("version", FieldType::BigInteger).with_not_null(true),
				ColumnDefinition::new("change_kind", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("data", FieldType::Jsonb).with_not_null(true),
				ColumnDefinition::new("payload_bytes", FieldType::BigInteger).with_not_null(true),
				ColumnDefinition::new("changed_fields", FieldType::Jsonb).with_not_null(true),
				ColumnDefinition::new("changed_by", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("changed_at", FieldType::TimestampTz).with_not_null(true),
				ColumnDefinition::new("run_id", FieldType::Uuid),
				ColumnDefinition::new("app_version_id", FieldType::Uuid),
				ColumnDefinition::new("script_tool_version", FieldType::Text),
				ColumnDefinition::new("cause_event_id", FieldType::Uuid),
				ColumnDefinition::new("evidence", FieldType::Jsonb).with_not_null(true),
			],
			constraints: vec![Constraint::ForeignKey {
				name: "collection_record_versions_collection_fkey".into(),
				columns: vec!["tenant".into(), "node".into(), "collection_id".into()],
				referenced_table: "collections".into(),
				referenced_columns: vec!["tenant".into(), "node".into(), "id".into()],
				on_delete: ForeignKeyAction::NoAction,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			}],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateTable {
			name: "collection_unique_values".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("node", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("collection_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("rule_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("record_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("normalized_value", FieldType::Text).with_not_null(true),
			],
			constraints: vec![
				Constraint::ForeignKey {
					name: "collection_unique_values_collection_fkey".into(),
					columns: vec!["tenant".into(), "node".into(), "collection_id".into()],
					referenced_table: "collections".into(),
					referenced_columns: vec!["tenant".into(), "node".into(), "id".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "collection_unique_values_rule_fkey".into(),
					columns: vec!["tenant".into(), "node".into(), "rule_id".into()],
					referenced_table: "collection_rules".into(),
					referenced_columns: vec!["tenant".into(), "node".into(), "id".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::AddColumn {
			table: "duty_triggers".into(),
			column: ColumnDefinition::new("collection_name", FieldType::Text),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "duty_triggers".into(),
			column: ColumnDefinition::new("filter_json", FieldType::Jsonb),
			mysql_options: None,
		})
}
