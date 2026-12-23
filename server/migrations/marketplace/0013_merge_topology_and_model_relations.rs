// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0013_merge_topology_and_model_relations", "marketplace")
		.add_dependency("marketplace", "0012_playbook_recalls")
		.add_dependency("marketplace", "0012_model_relations")
		.atomic(true)
}
