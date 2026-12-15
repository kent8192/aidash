// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new(
		"0128_merge_topology_and_external_agent_descriptor",
		"registry",
	)
	.add_dependency("registry", "0127_merge_topology_and_compaction_threshold")
	.add_dependency("registry", "0110_external_agent_descriptor")
	.atomic(true)
}
