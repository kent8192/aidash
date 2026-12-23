// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0310_merge_placement_and_journals", "execution")
		.add_dependency("execution", "0309_merge_placement_and_cache")
		.add_dependency("execution", "0304_context_journals_state")
		.atomic(true)
}
