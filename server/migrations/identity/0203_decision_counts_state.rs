// reinhardt-migration-source: 1
// Reconcile ORM metadata only. PostgreSQL retains the original constraints.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0203_decision_counts_state", "identity")
		.add_dependency("identity", "0202_tenant_home_local")
		.atomic(true)
		.state_only(true)
		.add_operation(Operation::DropConstraintDefinition {
			table: "authorization_decision_counts".into(),
			constraint: Constraint::ForeignKey {
				name: "decision_counts_tenant_root_fkey".into(),
				columns: vec!["tenant".into()],
				referenced_table: "tenants".into(),
				referenced_columns: vec!["name".into()],
				on_delete: ForeignKeyAction::NoAction,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_operation(Operation::DropConstraintDefinition {
			table: "authorization_decision_counts".into(),
			constraint: Constraint::Unique {
				name: "decision_counts_increment_key".into(),
				columns: vec!["tenant".into(), "step_id".into(), "group_id".into(), "increment".into()],
			},
		})
		.add_operation(Operation::DropConstraintDefinition {
			table: "authorization_decision_counts".into(),
			constraint: Constraint::Check {
				name: "decision_counts_valid".into(),
				expression: "evaluations >= 0 AND reuses >= 0 AND total_evaluations >= evaluations AND total_reuses >= reuses AND ((increment = 0 AND sequence = decision_sequence AND evaluations = 1 AND reuses = 0 AND total_evaluations = 1 AND total_reuses = 0 AND NOT complete) OR (increment > 0 AND sequence > decision_sequence AND (evaluations > 0 OR reuses > 0 OR complete)))".into(),
			},
		})
}
