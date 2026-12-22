// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0323_merge_external_agent_profile_holds", "execution")
		.add_dependency("execution", "0311_external_agent_profile_holds_state")
		.add_dependency("execution", "0322_merge_provider_usage")
		.atomic(true)
}
