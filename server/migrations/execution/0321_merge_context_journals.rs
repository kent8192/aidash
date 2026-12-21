// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0321_merge_context_journals", "execution")
		.add_dependency("execution", "0310_merge_placement_and_journals")
		.add_dependency("execution", "0320_merge_ask_delivery")
		.atomic(true)
}
