// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0239_merge_topology_and_task_layers", "execution")
		.add_dependency("execution", "0213_addressed_question_run_scope")
		.add_dependency("execution", "0238_completion_fold_leftovers_state")
		.atomic(true)
}
