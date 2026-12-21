// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0319_merge_ask_delivery_and_settle_wait", "execution")
		.add_dependency("execution", "0310_ask_delivery")
		.add_dependency("execution", "0318_settle_wait_state")
		.atomic(true)
}
