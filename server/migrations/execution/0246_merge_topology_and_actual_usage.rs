// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0246_merge_topology_and_actual_usage", "execution")
		.add_dependency("execution", "0239_merge_topology_and_task_layers")
		.add_dependency("execution", "0245_external_agent_sign_in_state")
		.atomic(true)
}
