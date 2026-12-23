// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0082_merge_drive_and_tenant_dreaming", "knowledge")
		.add_dependency("knowledge", "0078_drive_index_staging_state")
		.add_dependency("knowledge", "0081_tenant_dreaming_candidates_state")
		.atomic(true)
}
