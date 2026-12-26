// reinhardt-migration-source: 1
// Reconcile ORM metadata only. PostgreSQL retains the original constraints.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0091_drive_index_relations", "knowledge")
		.add_dependency("knowledge", "0090_repair_retired_memory_provenance")
		.atomic(true)
		.state_only(true)
		.add_operation(Operation::AddConstraintDefinition {
			table: "drive_index_inputs".into(),
			constraint: Constraint::ForeignKey {
				name: "drive_index_inputs_build_id_fkey".into(),
				columns: vec!["tenant".into(), "build_id".into()],
				referenced_table: "drive_index_builds".into(),
				referenced_columns: vec!["tenant".into(), "id".into()],
				on_delete: ForeignKeyAction::Cascade,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "drive_index_parts".into(),
			constraint: Constraint::ForeignKey {
				name: "drive_index_parts_input_id_fkey".into(),
				columns: vec!["tenant".into(), "input_id".into()],
				referenced_table: "drive_index_inputs".into(),
				referenced_columns: vec!["tenant".into(), "id".into()],
				on_delete: ForeignKeyAction::Cascade,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
}
