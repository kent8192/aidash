// reinhardt-migration-source: 1
// Model state only: the check that keeps the columns of a pending Tier change together.
// The database keeps what it has (#2262).

use reinhardt::db::migrations::FieldType;
use reinhardt::db::migrations::prelude::*;
pub(super) fn migration() -> Migration {
	Migration::new("0009_declared_model_state", "billing")
		.add_operation(Operation::DropConstraintDefinition {
			table: "billing_accounts".to_string(),
			constraint: Constraint::Check {
				name: "billing_accounts_pending_change".to_string(),
				expression: "(pending_tier IS NULL) = (pending_change IS NULL) AND (pending_tier IS NULL) = (pending_until IS NULL) AND (pending_sent_at IS NULL OR pending_tier IS NOT NULL) AND (pending_sent_at IS NULL) = (pending_sender IS NULL) AND limits_revision >= 0"
					.to_string(),
			},
		})
		.add_dependency("billing", "0008_tier_changes")
		.atomic(true)
		.state_only(true)
}
