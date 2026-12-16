// reinhardt-migration-source: 1
// The models declare neither the Tenant reference nor the lookup indexes of the
// Run Input tables (ADR 0218), so they live in this database-only step.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0183_run_inputs_keys", "identity")
		.add_dependency("identity", "0182_run_inputs")
		.database_only(true)
		.atomic(true)
		.add_operation(Operation::AddConstraintDefinition {
			table: "authorization_run_inputs".to_owned(),
			constraint: Constraint::ForeignKey {
				name: "authorization_run_inputs_tenant_root_fkey".to_owned(),
				columns: vec!["tenant".to_owned()],
				referenced_table: "tenants".to_owned(),
				referenced_columns: vec!["name".to_owned()],
				on_delete: ForeignKeyAction::NoAction,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "authorization_publications".to_owned(),
			constraint: Constraint::ForeignKey {
				name: "authorization_publications_tenant_root_fkey".to_owned(),
				columns: vec!["tenant".to_owned()],
				referenced_table: "tenants".to_owned(),
				referenced_columns: vec!["name".to_owned()],
				on_delete: ForeignKeyAction::NoAction,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "authorization_run_inputs".to_owned(),
			name: "authorization_run_inputs_resource_idx".to_owned(),
			columns: vec![
				"tenant".to_owned(),
				"resource_kind".to_owned(),
				"resource_id".to_owned(),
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
			table: "authorization_publications".to_owned(),
			name: "authorization_publications_audience_idx".to_owned(),
			columns: vec![
				"tenant".to_owned(),
				"audience_scope".to_owned(),
				"audience_id".to_owned(),
				"created_at".to_owned(),
			],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
}
