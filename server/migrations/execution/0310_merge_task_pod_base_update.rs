// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0310_merge_task_pod_base_update", "execution")
		.add_dependency("execution", "0309_merge_placement_and_cache")
		.add_dependency("execution", "0303_task_pod_base_update")
		.atomic(true)
}
