// reinhardt-migration-source: 1
// The digest of the request behind a keyed Record write (#1657). A repeat is
// compared with it and never with the stored data, which the caller may not read.
// Requests whose effect leaves no trace that outlives them keep their key in
// `app_request_keys`: delayed events, model questions and restored Records.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0158_record_write_digest", "workspaces")
		.add_dependency("workspaces", "0157_duty_script_tools_state")
		.atomic(true)
		.add_operation(Operation::AddColumn {
			table: "collection_record_versions".into(),
			column: ColumnDefinition::new("write_digest", FieldType::Text),
			mysql_options: None,
		})
		.add_operation(Operation::CreateTable {
			name: "app_request_keys".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("node", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("request_digest", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("result", FieldType::Jsonb),
				ColumnDefinition::new("created_at", FieldType::TimestampTz).with_not_null(true),
			],
			constraints: vec![Constraint::ForeignKey {
				name: "app_request_keys_tenant_fkey".into(),
				columns: vec!["tenant".into()],
				referenced_table: "tenants".into(),
				referenced_columns: vec!["name".into()],
				on_delete: ForeignKeyAction::NoAction,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			}],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		// Reinhardt does not express row policies; use the tenant policy template.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0158_app_request_keys_rls.sql").to_owned(),
			reverse_sql: Some(
				include_str!("sql/backward/0158_app_request_keys_rls.sql").to_owned(),
			),
		})
}
