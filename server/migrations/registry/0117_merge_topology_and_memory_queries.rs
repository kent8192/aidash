// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0117_merge_topology_and_memory_queries", "registry")
		.add_dependency("registry", "0116_team_stop_tool")
		.add_dependency("registry", "0108_memory_query_descriptors")
		.atomic(true)
}
