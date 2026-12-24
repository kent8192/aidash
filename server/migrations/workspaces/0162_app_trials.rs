// reinhardt-migration-source: 1
// App Trials (#1658 decision 44): where one person tries a Tenant App version
// that is not in service. Keys and row level security need RunSQL (see the SQL
// file).
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0162_app_trials", "workspaces")
		.add_dependency("workspaces", "0161_tenant_apps_state")
		.atomic(true)
		.add_operation(Operation::CreateTable {
			name: "app_trials".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("subject", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("app_id", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("version", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("spec", FieldType::Jsonb).with_not_null(true),
				ColumnDefinition::new("updated_at", FieldType::TimestampTz).with_not_null(true),
			],
			constraints: vec![],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0162_app_trials.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0162_app_trials.sql").into()),
		})
}
