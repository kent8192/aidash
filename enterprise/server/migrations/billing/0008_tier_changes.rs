// reinhardt-migration-source: 1
// A Tier change in flight: the Tier asked for, which request asked for it and
// until when it narrows the limits. The revision counts what can change the
// account's limits, so a decision made from an earlier read can be refused.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0008_tier_changes", "billing")
		.add_dependency("billing", "0007_model_relations")
		.atomic(true)
		.add_operation(Operation::AddColumn {
			table: "billing_accounts".into(),
			column: ColumnDefinition::new("pending_tier", FieldType::Text),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "billing_accounts".into(),
			column: ColumnDefinition::new("pending_change", FieldType::Uuid),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "billing_accounts".into(),
			column: ColumnDefinition::new("pending_until", FieldType::TimestampTz),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "billing_accounts".into(),
			column: ColumnDefinition::new("limits_revision", FieldType::BigInteger)
				.with_not_null(true)
				.with_default(Some("0".into())),
			mysql_options: None,
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "billing_accounts".into(),
			constraint: Constraint::Check {
				name: "billing_accounts_pending_change".into(),
				expression: "(pending_tier IS NULL) = (pending_change IS NULL) \
					AND (pending_tier IS NULL) = (pending_until IS NULL) \
					AND limits_revision >= 0"
					.into(),
			},
		})
}
