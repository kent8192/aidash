// reinhardt-migration-source: 1
// ORM state for the five Tenant App tables added in 0155_tenant_apps (#1658).
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0157_tenant_apps_state", "workspaces")
		.add_dependency("workspaces", "0156_tenant_apps_row_level_security")
		.state_only(true)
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
			constraints: vec![],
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
			constraints: vec![],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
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
			constraints: vec![],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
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
			constraints: vec![],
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
			constraints: vec![],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
}
