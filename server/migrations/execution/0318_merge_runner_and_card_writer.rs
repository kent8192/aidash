// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0318_merge_runner_and_card_writer", "execution")
		.add_dependency("execution", "0310_merge_task_pod_base_update")
		.add_dependency("execution", "0316_card_effects")
		.atomic(true)
}
