// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0309_merge_placement_and_cache", "execution")
		.add_dependency("execution", "0308_placement_wait_fence")
		.add_dependency("execution", "0304_cache_retention")
		.atomic(true)
}
