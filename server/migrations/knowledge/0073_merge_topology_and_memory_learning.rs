// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0073_merge_topology_and_memory_learning", "knowledge")
		.add_dependency("knowledge", "0069_memory_request_scope")
		.add_dependency("knowledge", "0072_memory_deletion_replay_fences")
		.atomic(true)
}
