// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0204_relay_runs", "identity")
		.add_dependency("identity", "0203_decision_counts_state")
		.atomic(true)
		.add_operation(Operation::AddColumn {
			table: "authorization_publications".into(),
			column: ColumnDefinition::new("relay_runs", FieldType::Jsonb).with_not_null(false),
			mysql_options: None,
		})
}
