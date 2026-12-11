// reinhardt-migration-source: 1
// A Thread's saved Topology becomes `threads.playbooks` (contract section 3)
// and a Duty's becomes `duties.playbook` (#1497, ADR 0205). A Thread that held
// one reference becomes `{"use":"as_written","items":[that reference]}`; the
// Tenant Configurator's fixed value stays as it was. The reference rewrite is
// JSON construction outside Reinhardt Query, so it is SQL.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0097_playbooks", "workspaces")
		.add_dependency("workspaces", "0096_external_agent_findings_requirements")
		.atomic(true)
		.add_operation(Operation::RenameColumn {
			table: "threads".into(),
			old_name: "saved_topology".into(),
			new_name: "playbooks".into(),
		})
		.add_operation(Operation::RenameColumn {
			table: "duties".into(),
			old_name: "saved_topology".into(),
			new_name: "playbook".into(),
		})
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0097_playbooks.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0097_playbooks.sql").into()),
		})
}
