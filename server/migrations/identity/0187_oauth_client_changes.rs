// reinhardt-migration-source: 1
// A change of an OAuth Client writes its secret without holding a transaction
// (#2015, ADR 0234). `change_id` and `change_until` reserve the client for one
// change meanwhile; `retiring` keeps later writes away from one being deleted.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0187_oauth_client_changes", "identity")
		.add_dependency("identity", "0186_plan_refresh_claims_state")
		.atomic(true)
		.add_operation(Operation::AddColumn {
			table: "oauth_clients".into(),
			column: ColumnDefinition::new("change_id", FieldType::Uuid),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "oauth_clients".into(),
			column: ColumnDefinition::new("change_until", FieldType::TimestampTz),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "oauth_clients".into(),
			column: ColumnDefinition::new("retiring", FieldType::Boolean)
				.with_not_null(true)
				.with_default(Some("false".into())),
			mysql_options: None,
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "oauth_clients".into(),
			constraint: Constraint::Check {
				name: "oauth_clients_change".into(),
				expression: "(change_id IS NULL) = (change_until IS NULL)".into(),
			},
		})
}
