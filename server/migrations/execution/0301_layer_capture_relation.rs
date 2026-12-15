// reinhardt-migration-source: 1
// Record existing PostgreSQL foreign keys in the ORM state without changing the database.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0301_layer_capture_relation", "execution")
		.add_dependency("execution", "0300_merge_topology_and_external_agent_tenant")
		.atomic(true)
		.state_only(true)
		.add_operation(Operation::AddConstraintDefinition {
			table: "execution_layer_captures".into(),
			constraint: Constraint::ForeignKey {
				name: "execution_layer_captures_layer_id_fk".into(),
				columns: vec!["tenant".into(), "layer_id".into()],
				referenced_table: "execution_task_layers".into(),
				referenced_columns: vec!["tenant".into(), "id".into()],
				on_delete: ForeignKeyAction::Cascade,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
}
