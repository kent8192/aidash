// reinhardt-migration-source: 1
// Tenant Apps persistence (#1658): create app_serving_versions, app_placements,
// app_placement_changes, app_pins, and app_recent_opens.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0162_tenant_apps", "workspaces")
		.add_dependency("workspaces", "0161_completion_review_overrides")
		.database_only(true)
		.atomic(true)
		.add_operation(Operation::CreateTable {
			name: "app_serving_versions".into(),
			columns: vec![
				ColumnDefinition::new("tenant", FieldType::Text)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("app_id", FieldType::Text)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("source", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("version_id", FieldType::Uuid),
				ColumnDefinition::new("version", FieldType::Text),
				ColumnDefinition::new("previous_version", FieldType::Text),
				ColumnDefinition::new("selected_by", FieldType::Text),
				ColumnDefinition::new("selected_at", FieldType::TimestampTz),
				ColumnDefinition::new("withdrawn_reason", FieldType::Text),
				ColumnDefinition::new("withdrawn_at", FieldType::TimestampTz),
				ColumnDefinition::new("always_on", FieldType::Boolean).with_not_null(true),
				ColumnDefinition::new("pod_status", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("updated_at", FieldType::TimestampTz).with_not_null(true),
			],
			constraints: vec![
				Constraint::ForeignKey {
					name: "app_serving_versions_tenant_fkey".into(),
					columns: vec!["tenant".into()],
					referenced_table: "tenants".into(),
					referenced_columns: vec!["name".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "app_serving_versions_source_check".into(),
					expression: "source IN ('builtin', 'marketplace')".into(),
				},
				Constraint::Check {
					name: "app_serving_versions_pod_status_check".into(),
					expression: "pod_status IN ('stopped', 'starting', 'running', 'draining', 'withdrawn', 'failed')".into(),
				},
				Constraint::Check {
					name: "app_serving_versions_version_pair_check".into(),
					expression: "(version_id IS NULL) = (version IS NULL)".into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateTable {
			name: "app_placements".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("app_id", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("source", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("scope", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("node", FieldType::Text),
				ColumnDefinition::new("allowed_nodes", FieldType::Jsonb),
				ColumnDefinition::new("name", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("settings", FieldType::Jsonb).with_not_null(true),
				ColumnDefinition::new("viewer_restriction", FieldType::Jsonb),
				ColumnDefinition::new("revision", FieldType::BigInteger).with_not_null(true),
				ColumnDefinition::new("created_by", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("created_at", FieldType::TimestampTz).with_not_null(true),
				ColumnDefinition::new("updated_by", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("updated_at", FieldType::TimestampTz).with_not_null(true),
			],
			constraints: vec![
				Constraint::ForeignKey {
					name: "app_placements_tenant_fkey".into(),
					columns: vec!["tenant".into()],
					referenced_table: "tenants".into(),
					referenced_columns: vec!["name".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "app_placements_nodes_fkey".into(),
					columns: vec!["tenant".into(), "node".into()],
					referenced_table: "nodes".into(),
					referenced_columns: vec!["tenant".into(), "name".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Unique {
					name: "app_placements_tenant_id_key".into(),
					columns: vec!["tenant".into(), "id".into()],
				},
				Constraint::Check {
					name: "app_placements_source_check".into(),
					expression: "source IN ('builtin', 'marketplace')".into(),
				},
				Constraint::Check {
					name: "app_placements_scope_check".into(),
					expression: "(scope = 'node' AND node IS NOT NULL AND allowed_nodes IS NULL) OR (scope = 'tenant' AND node IS NULL AND (allowed_nodes IS NULL OR jsonb_typeof(allowed_nodes) = 'array'))".into(),
				},
				Constraint::Check {
					name: "app_placements_json_check".into(),
					expression: "jsonb_typeof(settings) = 'object' AND (viewer_restriction IS NULL OR jsonb_typeof(viewer_restriction) = 'object') AND revision >= 1".into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "app_placements".into(),
			name: "app_placements_tenant_node_idx".into(),
			columns: vec!["tenant".into(), "scope".into(), "node".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "app_placements".into(),
			name: "app_placements_tenant_app_idx".into(),
			columns: vec!["tenant".into(), "app_id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateTable {
			name: "app_placement_changes".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("placement_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("app_id", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("action", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("actor", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("changed_at", FieldType::TimestampTz).with_not_null(true),
				ColumnDefinition::new("summary", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("settings_changed", FieldType::Boolean).with_not_null(true),
				ColumnDefinition::new("restriction_changed", FieldType::Boolean)
					.with_not_null(true),
				ColumnDefinition::new("before_spec", FieldType::Jsonb),
				ColumnDefinition::new("after_spec", FieldType::Jsonb),
			],
			constraints: vec![
				Constraint::ForeignKey {
					name: "app_placement_changes_tenant_fkey".into(),
					columns: vec!["tenant".into()],
					referenced_table: "tenants".into(),
					referenced_columns: vec!["name".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "app_placement_changes_action_check".into(),
					expression: "action IN ('created', 'updated', 'removed')".into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "app_placement_changes".into(),
			name: "app_placement_changes_lookup_idx".into(),
			columns: vec!["tenant".into(), "placement_id".into(), "changed_at".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateTable {
			name: "app_pins".into(),
			columns: vec![
				ColumnDefinition::new("tenant", FieldType::Text)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("subject", FieldType::Text)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("placement_id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("pinned_at", FieldType::TimestampTz).with_not_null(true),
			],
			constraints: vec![
				Constraint::ForeignKey {
					name: "app_pins_tenant_fkey".into(),
					columns: vec!["tenant".into()],
					referenced_table: "tenants".into(),
					referenced_columns: vec!["name".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "app_pins_placement_fkey".into(),
					columns: vec!["tenant".into(), "placement_id".into()],
					referenced_table: "app_placements".into(),
					referenced_columns: vec!["tenant".into(), "id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateTable {
			name: "app_recent_opens".into(),
			columns: vec![
				ColumnDefinition::new("tenant", FieldType::Text)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("subject", FieldType::Text)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("placement_id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("app_id", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("last_opened_at", FieldType::TimestampTz).with_not_null(true),
			],
			constraints: vec![
				Constraint::ForeignKey {
					name: "app_recent_opens_tenant_fkey".into(),
					columns: vec!["tenant".into()],
					referenced_table: "tenants".into(),
					referenced_columns: vec!["name".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "app_recent_opens_placement_fkey".into(),
					columns: vec!["tenant".into(), "placement_id".into()],
					referenced_table: "app_placements".into(),
					referenced_columns: vec!["tenant".into(), "id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "app_recent_opens".into(),
			name: "app_recent_opens_subject_recent_idx".into(),
			columns: vec!["tenant".into(), "subject".into(), "last_opened_at".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
}
