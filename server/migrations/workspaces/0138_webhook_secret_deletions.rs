// reinhardt-migration-source: 1
// Retry broker deletion after the trigger transaction commits. Reinhardt has no
// typed operation for the Tenant row policy, so that DDL uses SQL assets.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0138_webhook_secret_deletions", "workspaces")
		.add_dependency("workspaces", "0137_merge_webhook_secrets_and_findings")
		.database_only(true)
		.atomic(true)
		.add_operation(Operation::CreateTable {
			name: "duty_webhook_secret_deletions".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("due_at", FieldType::TimestampTz).with_not_null(true),
			],
			constraints: vec![Constraint::ForeignKey {
				name: "duty_webhook_secret_deletions_tenant_fkey".into(),
				columns: vec!["tenant".into()],
				referenced_table: "tenants".into(),
				referenced_columns: vec!["name".into()],
				on_delete: ForeignKeyAction::Cascade,
				on_update: ForeignKeyAction::Restrict,
				deferrable: None,
			}],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "duty_webhook_secret_deletions".into(),
			name: "duty_webhook_secret_deletions_due".into(),
			columns: vec!["due_at".into(), "id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0138_webhook_secret_deletions.sql").to_owned(),
			reverse_sql: Some(
				include_str!("sql/backward/0138_webhook_secret_deletions.sql").to_owned(),
			),
		})
}
