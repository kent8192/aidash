// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0142_merge_topology_and_model_relations", "workspaces")
		.add_dependency("workspaces", "0141_tenant_references")
		.add_dependency("workspaces", "0075_model_relations")
		.atomic(true)
}
