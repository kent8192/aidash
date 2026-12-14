// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0074_merge_topology_and_model_relations", "knowledge")
		.add_dependency("knowledge", "0073_merge_topology_and_memory_learning")
		.add_dependency("knowledge", "0073_model_relations")
		.atomic(true)
}
