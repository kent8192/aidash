// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0319_merge_interventions_and_runner", "execution")
		.add_dependency("execution", "0317_run_interventions")
		.add_dependency("execution", "0318_merge_runner_and_card_writer")
		.atomic(true)
}
