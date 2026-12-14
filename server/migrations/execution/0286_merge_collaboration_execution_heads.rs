// reinhardt-migration-source: 1
// Join Task Pod capacity, the Journal and Cells, and Workload Certificates.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0286_merge_collaboration_execution_heads", "execution")
		.add_dependency("execution", "0255_task_capacity_wait_kind")
		.add_dependency("execution", "0275_merge_subnode_journal_and_cells")
		.add_dependency("execution", "0285_gateway_row_locks")
		.atomic(true)
}
