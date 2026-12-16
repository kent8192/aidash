// reinhardt-migration-source: 1
// Record existing PostgreSQL foreign keys in the ORM state without changing the database.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0302_egress_credential_relations", "execution")
		.add_dependency("execution", "0301_layer_capture_relation")
		.atomic(true)
		.state_only(true)
		.add_operation(Operation::AddConstraintDefinition {
			table: "workload_egress_credentials".into(),
			constraint: Constraint::ForeignKey {
				name: "workload_egress_credentials_run_id_fkey".into(),
				columns: vec!["tenant".into(), "run_id".into()],
				referenced_table: "task_executions".into(),
				referenced_columns: vec!["tenant".into(), "id".into()],
				on_delete: ForeignKeyAction::Cascade,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "workload_egress_credentials".into(),
			constraint: Constraint::ForeignKey {
				name: "workload_egress_credentials_space_id_fkey".into(),
				columns: vec!["tenant".into(), "space_id".into()],
				referenced_table: "scratch_spaces".into(),
				referenced_columns: vec!["tenant".into(), "id".into()],
				on_delete: ForeignKeyAction::Cascade,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
}
