// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0255_tenant_references", "execution")
		.add_dependency("execution", "0253_inference_attempt_throttle")
		.database_only(true)
		.atomic(true)
		// PostgreSQL validates the keys against existing rows under forced RLS.
		// Reinhardt has no typed migration operation for SET LOCAL.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0255_tenant_references.sql").into(),
			reverse_sql: Some("".into()),
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "execution_task_capacity_waits".into(),
			constraint: Constraint::ForeignKey {
				name: "execution_task_capacity_waits_tenant_fkey".into(),
				columns: vec!["tenant".into()],
				referenced_table: "tenants".into(),
				referenced_columns: vec!["name".into()],
				on_delete: ForeignKeyAction::NoAction,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "execution_task_layer_sources".into(),
			constraint: Constraint::ForeignKey {
				name: "execution_task_layer_sources_tenant_fkey".into(),
				columns: vec!["tenant".into()],
				referenced_table: "tenants".into(),
				referenced_columns: vec!["name".into()],
				on_delete: ForeignKeyAction::NoAction,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "external_agent_exchanges".into(),
			constraint: Constraint::ForeignKey {
				name: "external_agent_exchanges_tenant_fkey".into(),
				columns: vec!["tenant".into()],
				referenced_table: "tenants".into(),
				referenced_columns: vec!["name".into()],
				on_delete: ForeignKeyAction::NoAction,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
}
