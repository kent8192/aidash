// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0080_merge_wave2_knowledge", "knowledge")
		.add_dependency("knowledge", "0079_merge_memory_lookup_and_dreaming")
		.add_dependency("knowledge", "0077_journal_erasure_fences")
		.add_dependency("knowledge", "0077_memory_verification")
		.atomic(true)
}
