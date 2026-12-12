// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0123_merge_playbooks_and_model_image_cap", "registry")
		.add_dependency("registry", "0122_playbook_draft_tool")
		.add_dependency("registry", "0122_model_image_cap")
		.atomic(true)
}
