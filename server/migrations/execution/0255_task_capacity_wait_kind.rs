// reinhardt-migration-source: 1
// Why a Task waits for room for its Task Pod (#1503): the placement budget, the
// cluster's storage refusal, and the node's own report (`unschedulable`,
// `resize_deferred`, `evicted`). `returned` marks a Work Queue item whose Task
// waited out the deadline: the item goes back to its queue and the row waits
// for the completion that settles it. No ORM model maps this table, so the
// migration is database-only.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0255_task_capacity_wait_kind", "execution")
		.add_dependency("execution", "0254_task_pod_reservation")
		.database_only(true)
		.atomic(true)
		.add_operation(Operation::AddColumn {
			table: "execution_task_capacity_waits".into(),
			column: ColumnDefinition::new("kind", FieldType::Text)
				.with_not_null(true)
				.with_default(Some("'budget'::text".into())),
			mysql_options: None,
		})
}
