// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0298_merge_topology_and_model_relations", "execution")
		.add_dependency("execution", "0297_task_layer_storage")
		.add_dependency("execution", "0246_model_relations")
		.atomic(true)
}
