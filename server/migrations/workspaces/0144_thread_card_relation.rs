// reinhardt-migration-source: 1
// Record existing PostgreSQL foreign keys in the ORM state without changing the database.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0144_thread_card_relation", "workspaces")
		.add_dependency(
			"workspaces",
			"0143_merge_topology_and_task_directive_requirements",
		)
		.atomic(true)
		.state_only(true)
		.add_operation(Operation::AddConstraintDefinition {
			table: "threads".into(),
			constraint: Constraint::ForeignKey {
				name: "threads_card_fkey".into(),
				columns: vec!["tenant".into(), "card_thread_id".into()],
				referenced_table: "threads".into(),
				referenced_columns: vec!["tenant".into(), "id".into()],
				on_delete: ForeignKeyAction::Cascade,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
}
