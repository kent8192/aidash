// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0187_merge_cache_placement_and_time_zones", "identity")
		.add_dependency("identity", "0185_cache_placement")
		.add_dependency("identity", "0186_time_zones")
		.atomic(true)
}
