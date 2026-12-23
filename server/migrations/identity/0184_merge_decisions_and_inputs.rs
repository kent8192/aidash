// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0184_merge_decisions_and_inputs", "identity")
		.add_dependency("identity", "0183_decision_count_guards")
		.add_dependency("identity", "0183_run_inputs_keys")
		.atomic(true)
}
