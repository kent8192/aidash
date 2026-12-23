// reinhardt-migration-source: 1
// #1403 made a Work Queue's `completion_criteria` required, so a Topology
// document saved before it no longer reads, and the Work Queue evaluation
// failed on it every pass (#1428). Nothing is deployed, so such documents are
// dropped rather than filled in: a guessed criterion could mark items done that
// no one judged. The Card keeps its Tasks and can be planned again.
// Reinhardt Query has no JSON path predicate, so this backfill is SQL.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0095_drop_unreadable_topologies", "workspaces")
		.add_dependency("workspaces", "0094_task_work_queue_item")
		.database_only(true)
		.atomic(true)
		// The dropped documents cannot be restored.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0095_drop_unreadable_topologies.sql").into(),
			reverse_sql: Some("".into()),
		})
}
