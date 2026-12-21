// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0320_merge_ask_delivery", "execution")
		.add_dependency("execution", "0310_ask_delivery")
		.add_dependency("execution", "0319_merge_interventions_and_runner")
		.atomic(true)
}
