// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0302_cache_retention", "execution")
		.add_dependency("execution", "0301_cache_diagnostics")
		.database_only(true)
		.atomic(true)
		.add_operation(Operation::CreateIndex {
			table: "inference_usage".into(),
			columns: vec!["tenant".into(), "attempt_id".into()],
			unique: true,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateIndex {
			table: "inference_usage".into(),
			columns: vec!["run_id".into(), "purpose".into(), "created_at".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateIndex {
			table: "cache_diagnostics".into(),
			columns: vec!["created_at".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateIndex {
			table: "cache_diagnostics".into(),
			columns: vec!["tenant".into(), "run_id".into(), "created_at".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "cache_diagnostics".into(),
			constraint: Constraint::ForeignKey {
				name: "cache_diagnostics_tenants_fkey".into(),
				columns: vec!["tenant".into()],
				referenced_table: "tenants".into(),
				referenced_columns: vec!["name".into()],
				on_delete: ForeignKeyAction::NoAction,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "cache_diagnostics".into(),
			constraint: Constraint::ForeignKey {
				name: "cache_diagnostics_inference_usage_fkey".into(),
				columns: vec!["tenant".into(), "attempt_id".into()],
				referenced_table: "inference_usage".into(),
				referenced_columns: vec!["tenant".into(), "attempt_id".into()],
				on_delete: ForeignKeyAction::Cascade,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_operation(Operation::CreateIndex {
			table: "cache_daily".into(),
			columns: vec!["created_at".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateIndex {
			table: "cache_daily".into(),
			columns: vec!["tenant".into(), "run_id".into(), "created_at".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "cache_daily".into(),
			constraint: Constraint::ForeignKey {
				name: "cache_daily_tenants_fkey".into(),
				columns: vec!["tenant".into()],
				referenced_table: "tenants".into(),
				referenced_columns: vec!["name".into()],
				on_delete: ForeignKeyAction::NoAction,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "cache_diagnostics".into(),
			constraint: Constraint::Check {
				name: "cache_diagnostics_one_owner".into(),
				expression: "(run_id IS NULL) <> (model_call_id IS NULL)".into(),
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "cache_daily".into(),
			constraint: Constraint::Check {
				name: "cache_daily_one_owner".into(),
				expression: "(run_id IS NULL) <> (model_call_id IS NULL)".into(),
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "cache_daily".into(),
			constraint: Constraint::ForeignKey {
				name: "cache_daily_model_call_fkey".into(),
				columns: vec!["tenant".into(), "model_call_id".into()],
				referenced_table: "model_calls".into(),
				referenced_columns: vec!["tenant".into(), "id".into()],
				on_delete: ForeignKeyAction::Cascade,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		// Forced RLS and Tenant policies require PostgreSQL-specific DDL.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0302_cache_retention.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0302_cache_retention.sql").into()),
		})
}
