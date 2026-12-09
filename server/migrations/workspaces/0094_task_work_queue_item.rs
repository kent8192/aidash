// reinhardt-migration-source: 1
// The Work Queue item a Task belongs to (#1403): the item's own Task points at
// itself and every Task a Run in that tree creates inherits it, so the queue
// can read the signals of its item Task trees. Database-only, like
// `tasks.duty_id`: the ORM model never sets it and the writers use Reinhardt
// Query. No foreign key: the marker only names a tree.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0094_task_work_queue_item", "workspaces")
		.add_dependency("workspaces", "0093_duty_scratch_space_halt")
		.database_only(true)
		.atomic(true)
		.add_operation(Operation::AddColumn {
			table: "tasks".into(),
			column: ColumnDefinition::new("work_queue_item_task_id", FieldType::Uuid),
			mysql_options: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "tasks".into(),
			name: "tasks_work_queue_item".into(),
			columns: vec!["tenant".into(), "work_queue_item_task_id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: Some("work_queue_item_task_id IS NOT NULL".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
}
