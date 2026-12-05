// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0242_merge_topology_and_actual_usage", "execution")
		.add_dependency("execution", "0239_merge_topology_and_task_layers")
		.add_dependency("execution", "0241_generation_actual_usage_state")
		.atomic(true)
}
