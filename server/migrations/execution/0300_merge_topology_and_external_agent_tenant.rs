// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0300_merge_topology_and_external_agent_tenant", "execution")
		.add_dependency("execution", "0299_task_layer_preservation_blocked")
		.add_dependency("execution", "0247_external_agent_exchange_tenant")
		.atomic(true)
}
