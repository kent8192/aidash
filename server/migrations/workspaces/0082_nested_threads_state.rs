// reinhardt-migration-source: 1
// The Card hierarchy FK and lookup index remain physical constraints from 0077. The scalar card_thread_id field does not declare an ORM relation.

use reinhardt::db::migrations::prelude::*;
pub(super) fn migration() -> Migration {
	Migration::new("0082_nested_threads_state", "workspaces")
		.add_operation(Operation::DropNamedIndex {
			table: "threads".to_string(),
			name: "idx_threads_card_thread_id".to_string(),
			columns: vec!["card_thread_id".to_string()],
			unique: false,
			index_type: None,
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::DropConstraintDefinition {
			table: "threads".to_string(),
			constraint: Constraint::ForeignKey {
				name: "threads_card_fkey".to_string(),
				columns: vec!["tenant".to_string(), "card_thread_id".to_string()],
				referenced_table: "threads".to_string(),
				referenced_columns: vec!["tenant".to_string(), "id".to_string()],
				on_delete: ForeignKeyAction::Cascade,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_dependency("workspaces", "0081_node_handoffs")
		.atomic(true)
		.with_initial(None)
		.state_only(true)
		.database_only(false)
}
