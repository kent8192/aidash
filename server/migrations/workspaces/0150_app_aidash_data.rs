// reinhardt-migration-source: 1
// App API Aidash data (#1866): create app_notifications, app_run_reads, and app_read_audit.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0150_app_aidash_data", "workspaces")
		.add_dependency("workspaces", "0149_collections_state")
		.database_only(true)
		.atomic(true)
		.add_operation(Operation::CreateTable {
			name: "app_notifications".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("recipient", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("node", FieldType::Text),
				ColumnDefinition::new("title", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("body", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("link", FieldType::Text),
				ColumnDefinition::new("source_kind", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("app_version_id", FieldType::Uuid),
				ColumnDefinition::new("placement_id", FieldType::Uuid),
				ColumnDefinition::new("run_id", FieldType::Uuid),
				ColumnDefinition::new("duty_id", FieldType::Uuid),
				ColumnDefinition::new("created_at", FieldType::TimestampTz).with_not_null(true),
				ColumnDefinition::new("read_at", FieldType::TimestampTz),
			],
			constraints: vec![Constraint::ForeignKey {
				name: "app_notifications_tenant_fkey".into(),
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
		.add_operation(Operation::CreateNamedIndex {
			table: "app_notifications".into(),
			name: "app_notifications_recipient_created_idx".into(),
			columns: vec!["tenant".into(), "recipient".into(), "created_at".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateTable {
			name: "app_run_reads".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("run_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("node", FieldType::Text),
				ColumnDefinition::new("kind", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("source", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("created_at", FieldType::TimestampTz).with_not_null(true),
			],
			constraints: vec![
				Constraint::ForeignKey {
					name: "app_run_reads_tenant_fkey".into(),
					columns: vec!["tenant".into()],
					referenced_table: "tenants".into(),
					referenced_columns: vec!["name".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "app_run_reads_run_fkey".into(),
					columns: vec!["tenant".into(), "run_id".into()],
					referenced_table: "task_executions".into(),
					referenced_columns: vec!["tenant".into(), "id".into()],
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
			table: "app_run_reads".into(),
			name: "app_run_reads_unique_node".into(),
			columns: vec![
				"tenant".into(),
				"run_id".into(),
				"kind".into(),
				"source".into(),
				"node".into(),
			],
			unique: true,
			index_type: Some(IndexType::BTree),
			where_clause: Some("(node IS NOT NULL)".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "app_run_reads".into(),
			name: "app_run_reads_unique_tenant".into(),
			columns: vec![
				"tenant".into(),
				"run_id".into(),
				"kind".into(),
				"source".into(),
			],
			unique: true,
			index_type: Some(IndexType::BTree),
			where_clause: Some("(node IS NULL)".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "app_run_reads".into(),
			name: "app_run_reads_run_idx".into(),
			columns: vec!["tenant".into(), "run_id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateTable {
			name: "app_read_audit".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("policy_revision", FieldType::BigInteger).with_not_null(true),
				ColumnDefinition::new("viewer", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("app_version_id", FieldType::Uuid),
				ColumnDefinition::new("kind", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("node", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("allowed", FieldType::Boolean).with_not_null(true),
				ColumnDefinition::new("reason", FieldType::Text),
				ColumnDefinition::new("created_at", FieldType::TimestampTz).with_not_null(true),
			],
			constraints: vec![Constraint::ForeignKey {
				name: "app_read_audit_tenant_fkey".into(),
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
		.add_operation(Operation::CreateNamedIndex {
			table: "app_read_audit".into(),
			name: "app_read_audit_coalesced_app".into(),
			columns: vec![
				"tenant".into(),
				"policy_revision".into(),
				"viewer".into(),
				"app_version_id".into(),
				"kind".into(),
				"node".into(),
			],
			unique: true,
			index_type: Some(IndexType::BTree),
			where_clause: Some("(allowed AND app_version_id IS NOT NULL)".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "app_read_audit".into(),
			name: "app_read_audit_coalesced_direct".into(),
			columns: vec![
				"tenant".into(),
				"policy_revision".into(),
				"viewer".into(),
				"kind".into(),
				"node".into(),
			],
			unique: true,
			index_type: Some(IndexType::BTree),
			where_clause: Some("(allowed AND app_version_id IS NULL)".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "app_read_audit".into(),
			name: "app_read_audit_viewer_idx".into(),
			columns: vec!["tenant".into(), "viewer".into(), "created_at".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
}
