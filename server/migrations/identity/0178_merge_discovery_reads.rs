// reinhardt-migration-source: 1
// Joins the Cells and administrator token line (0177) with the run-only
// discovery reads (0146, #1470).
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0178_merge_discovery_reads", "identity")
		.add_dependency("identity", "0177_merge_cells_and_administrator_tokens")
		.add_dependency("identity", "0146_run_only_discovery_reads")
		.atomic(true)
}
