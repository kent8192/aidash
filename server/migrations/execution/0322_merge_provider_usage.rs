// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0322_merge_provider_usage", "execution")
		.add_dependency("execution", "0304_provider_usage_state")
		.add_dependency("execution", "0321_merge_context_journals")
		.atomic(true)
}
