// reinhardt-migration-source: 1
// Joins the Cell names (0157, #1472) with the Deployment Administrator tokens (0176, #1467).
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0177_merge_cells_and_administrator_tokens", "identity")
		.add_dependency("identity", "0157_cell_names")
		.add_dependency("identity", "0176_deployment_administrator_tokens")
		.atomic(true)
}
