// reinhardt-migration-source: 1
// Joins the Journal and Cells line (0275) with the Workload Certificate line (0285).
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0286_merge_collaboration_execution_heads", "execution")
		.add_dependency("execution", "0275_merge_subnode_journal_and_cells")
		.add_dependency("execution", "0285_gateway_row_locks")
		.atomic(true)
}
