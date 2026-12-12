// reinhardt-migration-source: 1
// The physical Journal and Workload Egress migrations enforce these constraints.
// The ORM models do not describe them.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0289_journal_and_egress_constraint_state", "execution")
		.add_dependency("execution", "0288_subnode_journal_primary_key_state")
		.state_only(true)
		.add_operation(Operation::DropConstraint {
			table: "subnode_journal_events".into(),
			constraint_name: "subnode_journal_events_dedup".into(),
		})
		.add_operation(Operation::DropConstraint {
			table: "subnode_journal_events".into(),
			constraint_name: "subnode_journal_events_thread_fk".into(),
		})
		.add_operation(Operation::DropConstraint {
			table: "subnode_journal_items".into(),
			constraint_name: "subnode_journal_items_thread_fk".into(),
		})
		.add_operation(Operation::DropConstraint {
			table: "subnode_journal_participants".into(),
			constraint_name: "subnode_journal_participants_thread_fk".into(),
		})
		.add_operation(Operation::DropConstraint {
			table: "workload_egress_credentials".into(),
			constraint_name: "workload_egress_credentials_run_id_fkey".into(),
		})
		.add_operation(Operation::DropConstraint {
			table: "workload_egress_credentials".into(),
			constraint_name: "workload_egress_credentials_space_id_fkey".into(),
		})
		.add_operation(Operation::DropConstraint {
			table: "workload_egress_credentials".into(),
			constraint_name: "workload_egress_credentials_tenant_fkey".into(),
		})
}
