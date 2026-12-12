// reinhardt-migration-source: 1
// The Registry kind `topology` becomes `playbook` (#1497, ADR 0205). Existing
// saved Topologies become one-Task Playbooks through the same shape
// `Playbook::from_topology` builds: Task `main`, every Participant a filled
// seat, and a Work Queue declaration without its person-supplied source.
//
// The kind checks must allow both kinds while the data changes, and the JSONB
// aggregation needs function DDL. migrationseeds generates the Query backfill.
// `registry/0120_playbooks_state` records the model enum in the ORM state, as
// `registry/0107_saved_topology_state` did for `topology`.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0119_playbooks", "registry")
		.add_dependency("registry", "0118_external_agent_descriptor")
		.atomic(true)
		.database_only(true)
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0119_playbooks.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0119_playbooks_finish.sql").into()),
		})
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0119_playbooks_backfill.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0119_playbooks_backfill.sql").into()),
		})
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0119_playbooks_finish.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0119_playbooks.sql").into()),
		})
}
