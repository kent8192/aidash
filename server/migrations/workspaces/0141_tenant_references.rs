// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0141_tenant_references", "workspaces")
		.add_dependency("workspaces", "0140_durable_event_intake_checks")
		.database_only(true)
		.atomic(true)
		// PostgreSQL validates the keys against existing rows under forced RLS.
		// Reinhardt has no typed migration operation for SET LOCAL.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0141_tenant_references.sql").into(),
			reverse_sql: Some("".into()),
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "duty_plan_waits".into(),
			constraint: Constraint::ForeignKey {
				name: "duty_plan_waits_tenant_fkey".into(),
				columns: vec!["tenant".into()],
				referenced_table: "tenants".into(),
				referenced_columns: vec!["name".into()],
				on_delete: ForeignKeyAction::NoAction,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "task_plan_node_stops".into(),
			constraint: Constraint::ForeignKey {
				name: "task_plan_node_stops_tenant_fkey".into(),
				columns: vec!["tenant".into()],
				referenced_table: "tenants".into(),
				referenced_columns: vec!["name".into()],
				on_delete: ForeignKeyAction::NoAction,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "task_plan_revisions".into(),
			constraint: Constraint::ForeignKey {
				name: "task_plan_revisions_tenant_fkey".into(),
				columns: vec!["tenant".into()],
				referenced_table: "tenants".into(),
				referenced_columns: vec!["name".into()],
				on_delete: ForeignKeyAction::NoAction,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
}
