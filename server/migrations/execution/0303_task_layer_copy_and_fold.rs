// reinhardt-migration-source: 1
// Admit on-demand `copy` checkpoints (for child placement and Stint rebase)
// and track pending completion Fold (`fold_pending`) so Runner snapshots run
// outside Space locks (#1735). The ORM state is recorded in
// `0304_task_layer_copy_and_fold_state`.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0303_task_layer_copy_and_fold", "execution")
		.add_dependency("execution", "0302_task_layer_state_machines_state")
		.database_only(true)
		.atomic(true)
		.add_operation(Operation::AddColumn {
			table: "execution_task_layers".into(),
			column: ColumnDefinition::new("fold_pending", FieldType::Boolean)
				.with_not_null(true)
				.with_default(Some("false".into())),
			mysql_options: None,
		})
		.add_operation(Operation::DropConstraintDefinition {
			table: "execution_layer_checkpoints".into(),
			constraint: Constraint::Check {
				name: "execution_layer_checkpoints_state".into(),
				expression: "state IN ('pending','saved','lost','missing') AND (digest IS NOT NULL) = (state = 'saved') AND (NOT requested OR state = 'pending') AND attempts >= 0 AND kind IN ('stint','final') AND (kind = 'stint') = (stint_id IS NOT NULL) AND (kind = 'final') = (final_generation IS NOT NULL) AND (kind <> 'stint' OR id = stint_id) AND (final_generation IS NULL OR final_generation > 0)".into(),
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "execution_layer_checkpoints".into(),
			constraint: Constraint::Check {
				name: "execution_layer_checkpoints_state".into(),
				expression: "state IN ('pending','saved','lost','missing') AND (digest IS NOT NULL) = (state = 'saved') AND (NOT requested OR state = 'pending') AND attempts >= 0 AND kind IN ('stint','copy','final') AND (kind = 'stint') = (stint_id IS NOT NULL) AND (kind = 'final') = (final_generation IS NOT NULL) AND (kind <> 'stint' OR id = stint_id) AND (final_generation IS NULL OR final_generation > 0)".into(),
			},
		})
}
