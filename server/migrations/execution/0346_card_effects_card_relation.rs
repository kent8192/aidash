// reinhardt-migration-source: 1
// Record the foreign key of 0316 in the ORM state without changing the database.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0346_card_effects_card_relation", "execution")
		.add_dependency("execution", "0345_declared_model_state")
		.atomic(true)
		.state_only(true)
		.add_operation(Operation::AddConstraintDefinition {
			table: "card_effects".into(),
			constraint: Constraint::ForeignKey {
				name: "card_effects_threads_fkey".into(),
				columns: vec!["tenant".into(), "card_id".into()],
				referenced_table: "threads".into(),
				referenced_columns: vec!["tenant".into(), "id".into()],
				on_delete: ForeignKeyAction::Cascade,
				on_update: ForeignKeyAction::Restrict,
				deferrable: None,
			},
		})
}
