// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0153_merge_heartbeats_and_app_data", "workspaces")
		.add_dependency("workspaces", "0146_scratch_space_heartbeats")
		.add_dependency("workspaces", "0152_app_aidash_data_state")
		.atomic(true)
}
