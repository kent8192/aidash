// reinhardt-migration-source: 1
// ORM state of the retired legacy Hindsight tables; 0081 changed the database.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0082_retire_legacy_hindsight_state", "knowledge")
		.add_dependency("knowledge", "0081_retire_legacy_hindsight")
		.state_only(true)
		.atomic(true)
		.add_operation(Operation::DropTable {
			name: "memory_unit_origins".into(),
		})
		.add_operation(Operation::DropTable {
			name: "memory_unit_run_origins".into(),
		})
		.add_operation(Operation::DropTable {
			name: "memory_unit_retention".into(),
		})
		.add_operation(Operation::DropTable {
			name: "memory_bank_decay".into(),
		})
		.add_operation(Operation::DropTable {
			name: "memory_bank_policy_changes".into(),
		})
		.add_operation(Operation::DropTable {
			name: "memory_bank_settings".into(),
		})
		.add_operation(Operation::DropTable {
			name: "memory_history".into(),
		})
		.add_operation(Operation::DropTable {
			name: "memory_dependencies".into(),
		})
		.add_operation(Operation::DropTable {
			name: "memory_publications".into(),
		})
		.add_operation(Operation::DropTable {
			name: "memory_purge_jobs".into(),
		})
		.add_operation(Operation::DropTable {
			name: "memory_candidate_reviews".into(),
		})
		.add_operation(Operation::DropTable {
			name: "memory_candidates".into(),
		})
		.add_operation(Operation::DropTable {
			name: "memory_receipts".into(),
		})
		.add_operation(Operation::DropTable {
			name: "memory_run_reads".into(),
		})
		.add_operation(Operation::DropTable {
			name: "memory_run_read_gates".into(),
		})
		.add_operation(Operation::DropTable {
			name: "memory_remote_reads".into(),
		})
		.add_operation(Operation::DropTable {
			name: "memory_remote_read_gates".into(),
		})
		.add_operation(Operation::DropTable {
			name: "memory_receiver_caches".into(),
		})
		.add_operation(Operation::DropTable {
			name: "memory_units".into(),
		})
}
