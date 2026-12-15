// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0127_merge_topology_and_compaction_threshold", "registry")
		.add_dependency("registry", "0126_queue_wave_read")
		.add_dependency("registry", "0109_model_compaction_threshold")
		.atomic(true)
}
