// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0131_merge_registry_tools_and_keyless_output", "registry")
		.add_dependency("registry", "0129_keyless_output")
		.add_dependency("registry", "0130_collection_tools")
		.atomic(true)
}
