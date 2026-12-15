// reinhardt-migration-source: 1
// ORM state for `TaskLayer.fold_pending` (#1735). The physical default and
// updated checkpoint CHECK constraint live in `0302_task_layer_copy_and_fold`.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0303_task_layer_copy_and_fold_state", "execution")
		.add_dependency("execution", "0302_task_layer_copy_and_fold")
		.state_only(true)
		.atomic(true)
		.add_operation(Operation::AddColumn {
			table: "execution_task_layers".into(),
			column: ColumnDefinition::new("fold_pending", FieldType::Boolean).with_not_null(true),
			mysql_options: None,
		})
}
