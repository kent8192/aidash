// reinhardt-migration-source: 1
// Joins the per-trigger webhook secret versions (0136, #1467) with the
// External Agent findings requirements (0096) from the base branch.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0137_merge_webhook_secrets_and_findings", "workspaces")
		.add_dependency("workspaces", "0136_webhook_secret_version")
		.add_dependency("workspaces", "0096_external_agent_findings_requirements")
		.atomic(true)
}
