// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0181_merge_topology_and_model_relations", "identity")
		.add_dependency("identity", "0180_cell_generation")
		.add_dependency("identity", "0131_model_relations")
		.atomic(true)
}
