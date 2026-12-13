// reinhardt-migration-source: 1
// Record existing PostgreSQL foreign keys in the ORM state without changing the database.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0073_model_relations", "knowledge")
		.add_dependency("knowledge", "0072_memory_deletion_replay_fences")
		.atomic(true)
		.state_only(true)
		.add_operation(Operation::AddConstraintDefinition {
			table: "drive_index_requests".into(),
			constraint: Constraint::ForeignKey {
				name: "drive_index_requests_drives_fkey".into(),
				columns: vec!["tenant".into(), "drive_id".into()],
				referenced_table: "drives".into(),
				referenced_columns: vec!["tenant".into(), "id".into()],
				on_delete: ForeignKeyAction::NoAction,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "memory_unit_origins".into(),
			constraint: Constraint::ForeignKey {
				name: "memory_origin_run".into(),
				columns: vec!["tenant".into(), "origin_run".into()],
				referenced_table: "task_executions".into(),
				referenced_columns: vec!["tenant".into(), "id".into()],
				on_delete: ForeignKeyAction::Restrict,
				on_update: ForeignKeyAction::Restrict,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "semantic_points".into(),
			constraint: Constraint::ForeignKey {
				name: "semantic_points_collection_fkey".into(),
				columns: vec!["tenant".into(), "collection".into()],
				referenced_table: "semantic_collections".into(),
				referenced_columns: vec!["tenant".into(), "collection".into()],
				on_delete: ForeignKeyAction::NoAction,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
}
