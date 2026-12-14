// reinhardt-migration-source: 1
// Joins the Subnode Journal (#1469) and the Cell keys (#1472), which were
// built in parallel on the same parent.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0275_merge_subnode_journal_and_cells", "execution")
		.add_dependency("execution", "0256_subnode_journal")
		.add_dependency("execution", "0274_execution_cell_keys")
		.atomic(true)
}
