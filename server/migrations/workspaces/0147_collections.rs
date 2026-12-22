// reinhardt-migration-source: 1
// Versioned collections (#1655): create collections, collection_rules,
// collection_records, collection_record_versions, and collection_unique_values;
// extend duty_triggers and duty_events for data_change subscriptions.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0147_collections", "workspaces")
		.add_dependency("workspaces", "0144_thread_card_relation")
		.database_only(true)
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
			constraints: vec![
				Constraint::ForeignKey {
					name: "collections_tenant_fkey".into(),
					columns: vec!["tenant".into()],
					referenced_table: "tenants".into(),
					referenced_columns: vec!["name".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "collections_nodes_fkey".into(),
					columns: vec!["tenant".into(), "node".into()],
					referenced_table: "nodes".into(),
					referenced_columns: vec!["tenant".into(), "name".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Unique {
					name: "collections_tenant_node_id_key".into(),
					columns: vec!["tenant".into(), "node".into(), "id".into()],
				},
				Constraint::Check {
					name: "collections_retention_check".into(),
					expression: "retention_days IS NULL OR retention_days >= 1".into(),
				},
				Constraint::Check {
					name: "collections_deletion_check".into(),
					expression: "(deleted_at IS NULL) = (purge_after IS NULL) AND (deleted_at IS NULL) = (deleted_by IS NULL)".into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "collections".into(),
			name: "collections_live_name_uniq".into(),
			columns: vec!["tenant".into(), "node".into(), "name".into()],
			unique: true,
			index_type: Some(IndexType::BTree),
			where_clause: Some("deleted_at IS NULL".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "collections".into(),
			name: "collections_node_lookup".into(),
			columns: vec!["tenant".into(), "node".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "collections".into(),
			name: "collections_purge_due".into(),
			columns: vec!["purge_after".into(), "id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: Some("purge_after IS NOT NULL".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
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
					name: "collection_rules_tenant_fkey".into(),
					columns: vec!["tenant".into()],
					referenced_table: "tenants".into(),
					referenced_columns: vec!["name".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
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
				Constraint::Unique {
					name: "collection_rules_tenant_node_id_key".into(),
					columns: vec!["tenant".into(), "node".into(), "id".into()],
				},
				Constraint::Unique {
					name: "collection_rules_unique_def_key".into(),
					columns: vec![
						"tenant".into(),
						"node".into(),
						"collection_id".into(),
						"field_path".into(),
						"kind".into(),
					],
				},
				Constraint::Check {
					name: "collection_rules_kind_check".into(),
					expression: "kind IN ('unique', 'required', 'type', 'reference') AND (kind = 'type') = (value_type IS NOT NULL) AND (value_type IS NULL OR value_type IN ('text', 'number', 'integer', 'boolean', 'datetime')) AND (kind = 'reference') = (target_collection_id IS NOT NULL)".into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "collection_rules".into(),
			name: "collection_rules_collection_idx".into(),
			columns: vec!["tenant".into(), "node".into(), "collection_id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "collection_rules".into(),
			name: "collection_rules_target_idx".into(),
			columns: vec!["tenant".into(), "node".into(), "target_collection_id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: Some("target_collection_id IS NOT NULL".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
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
			constraints: vec![
				Constraint::ForeignKey {
					name: "collection_records_tenant_fkey".into(),
					columns: vec!["tenant".into()],
					referenced_table: "tenants".into(),
					referenced_columns: vec!["name".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "collection_records_collection_fkey".into(),
					columns: vec!["tenant".into(), "node".into(), "collection_id".into()],
					referenced_table: "collections".into(),
					referenced_columns: vec!["tenant".into(), "node".into(), "id".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Unique {
					name: "collection_records_tenant_node_collection_id_key".into(),
					columns: vec![
						"tenant".into(),
						"node".into(),
						"collection_id".into(),
						"id".into(),
					],
				},
				Constraint::Unique {
					name: "collection_records_tenant_node_id_key".into(),
					columns: vec!["tenant".into(), "node".into(), "id".into()],
				},
				Constraint::Check {
					name: "collection_records_version_check".into(),
					expression: "version >= 1 AND payload_bytes >= 0 AND jsonb_typeof(data) = 'object'".into(),
				},
				Constraint::Check {
					name: "collection_records_deletion_check".into(),
					expression: "(deleted_at IS NULL) = (purge_after IS NULL) AND (deleted_at IS NULL) = (deleted_by IS NULL)".into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "collection_records".into(),
			name: "collection_records_collection_idx".into(),
			columns: vec![
				"tenant".into(),
				"node".into(),
				"collection_id".into(),
				"created_at".into(),
				"id".into(),
			],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "collection_records".into(),
			name: "collection_records_live_idx".into(),
			columns: vec![
				"tenant".into(),
				"node".into(),
				"collection_id".into(),
				"id".into(),
			],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: Some("deleted_at IS NULL".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "collection_records".into(),
			name: "collection_records_payload_bytes".into(),
			columns: vec!["tenant".into(), "payload_bytes".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "collection_records".into(),
			name: "collection_records_purge_due".into(),
			columns: vec!["purge_after".into(), "id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: Some("purge_after IS NOT NULL".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "collection_records".into(),
			name: "collection_records_data_gin".into(),
			columns: vec!["data".into()],
			unique: false,
			index_type: Some(IndexType::Gin),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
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
			constraints: vec![
				Constraint::ForeignKey {
					name: "collection_record_versions_tenant_fkey".into(),
					columns: vec!["tenant".into()],
					referenced_table: "tenants".into(),
					referenced_columns: vec!["name".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "collection_record_versions_collection_fkey".into(),
					columns: vec!["tenant".into(), "node".into(), "collection_id".into()],
					referenced_table: "collections".into(),
					referenced_columns: vec!["tenant".into(), "node".into(), "id".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "collection_record_versions_record_fkey".into(),
					columns: vec![
						"tenant".into(),
						"node".into(),
						"collection_id".into(),
						"record_id".into(),
					],
					referenced_table: "collection_records".into(),
					referenced_columns: vec![
						"tenant".into(),
						"node".into(),
						"collection_id".into(),
						"id".into(),
					],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Unique {
					name: "collection_record_versions_version_key".into(),
					columns: vec![
						"tenant".into(),
						"node".into(),
						"record_id".into(),
						"version".into(),
					],
				},
				Constraint::Check {
					name: "collection_record_versions_kind_check".into(),
					expression: "change_kind IN ('inserted', 'updated', 'deleted', 'restored') AND version >= 1 AND payload_bytes >= 0 AND jsonb_typeof(data) = 'object' AND jsonb_typeof(changed_fields) = 'array' AND jsonb_typeof(evidence) = 'array'".into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "collection_record_versions".into(),
			name: "collection_record_versions_lookup".into(),
			columns: vec![
				"tenant".into(),
				"node".into(),
				"record_id".into(),
				"version".into(),
			],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "collection_record_versions".into(),
			name: "collection_record_versions_collection_age".into(),
			columns: vec![
				"tenant".into(),
				"node".into(),
				"collection_id".into(),
				"changed_at".into(),
			],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "collection_record_versions".into(),
			name: "collection_record_versions_payload_bytes".into(),
			columns: vec!["tenant".into(), "payload_bytes".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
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
					name: "collection_unique_values_tenant_fkey".into(),
					columns: vec!["tenant".into()],
					referenced_table: "tenants".into(),
					referenced_columns: vec!["name".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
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
				Constraint::ForeignKey {
					name: "collection_unique_values_record_fkey".into(),
					columns: vec![
						"tenant".into(),
						"node".into(),
						"collection_id".into(),
						"record_id".into(),
					],
					referenced_table: "collection_records".into(),
					referenced_columns: vec![
						"tenant".into(),
						"node".into(),
						"collection_id".into(),
						"id".into(),
					],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Unique {
					name: "collection_unique_values_uniq".into(),
					columns: vec![
						"tenant".into(),
						"node".into(),
						"collection_id".into(),
						"rule_id".into(),
						"normalized_value".into(),
					],
				},
				Constraint::Unique {
					name: "collection_unique_values_rule_record_uniq".into(),
					columns: vec![
						"tenant".into(),
						"node".into(),
						"rule_id".into(),
						"record_id".into(),
					],
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "collection_unique_values".into(),
			name: "collection_unique_values_record_idx".into(),
			columns: vec!["tenant".into(), "node".into(), "record_id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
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
		.add_operation(Operation::DropConstraintDefinition {
			table: "duty_triggers".into(),
			constraint: Constraint::Check {
				name: "duty_triggers_kind_check".into(),
				expression: "kind IN ('webhook', 'duty_completed', 'node_event', 'topic') AND (kind = 'duty_completed') = (source_duty_id IS NOT NULL) AND source_duty_id IS DISTINCT FROM duty_id AND (from_node IS NULL OR kind = 'node_event') AND (kind = 'topic') = (node IS NOT NULL AND topic IS NOT NULL)".into(),
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "duty_triggers".into(),
			constraint: Constraint::Check {
				name: "duty_triggers_kind_check".into(),
				expression: "kind IN ('webhook', 'duty_completed', 'node_event', 'topic', 'data_change') AND (kind = 'duty_completed') = (source_duty_id IS NOT NULL) AND source_duty_id IS DISTINCT FROM duty_id AND (from_node IS NULL OR kind = 'node_event') AND (kind = 'topic') = (node IS NOT NULL AND topic IS NOT NULL) AND (kind = 'data_change') = (node IS NOT NULL AND collection_name IS NOT NULL) AND (topic IS NULL OR kind = 'topic') AND (collection_name IS NULL OR kind = 'data_change') AND (filter_json IS NULL OR kind = 'data_change')".into(),
			},
		})
		.add_operation(Operation::DropConstraintDefinition {
			table: "duty_events".into(),
			constraint: Constraint::Check {
				name: "duty_events_source_check".into(),
				expression: "source IN ('webhook', 'duty_completed', 'node_event', 'watcher', 'topic', 'delayed')".into(),
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "duty_events".into(),
			constraint: Constraint::Check {
				name: "duty_events_source_check".into(),
				expression: "source IN ('webhook', 'duty_completed', 'node_event', 'watcher', 'topic', 'delayed', 'data_change')".into(),
			},
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "duty_triggers".into(),
			name: "duty_triggers_data_change_lookup".into(),
			columns: vec!["tenant".into(), "node".into(), "collection_name".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: Some("kind = 'data_change'".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
}
