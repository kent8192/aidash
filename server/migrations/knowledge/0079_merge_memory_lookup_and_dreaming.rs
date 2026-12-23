// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0079_merge_memory_lookup_and_dreaming", "knowledge")
		.add_dependency("knowledge", "0077_memory_lookup")
		.add_dependency("knowledge", "0078_dreaming_state")
		.atomic(true)
}
