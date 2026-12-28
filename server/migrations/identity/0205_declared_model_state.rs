// reinhardt-migration-source: 1
// Model state only: the guards of 0187 to 0191 that the models leave to the database.
// The database keeps what it has (#2262).

use reinhardt::db::migrations::FieldType;
use reinhardt::db::migrations::prelude::*;
pub(super) fn migration() -> Migration {
	Migration::new("0205_declared_model_state", "identity")
		.add_operation(Operation::DropNamedIndex {
			table: "retired_secret_names".to_string(),
			name: "idx_retired_secret_names_sweep_at".to_string(),
			columns: vec!["sweep_at".to_string()],
			unique: false,
			index_type: None,
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::AlterColumn {
			table: "identity_restorations".to_string(),
			column: "withdrawing".to_string(),
			old_definition: None,
			new_definition: ColumnDefinition::new("withdrawing", FieldType::Boolean)
				.with_not_null(true)
				.with_unique(false)
				.with_primary_key(false)
				.with_auto_increment(false)
				.with_default(None)
				.with_generated(None)
				.with_domain_option(None),
			mysql_options: None,
		})
		.add_operation(Operation::DropConstraintDefinition {
			table: "oauth_clients".to_string(),
			constraint: Constraint::Check {
				name: "oauth_clients_change".to_string(),
				expression: "(change_id IS NULL) = (change_until IS NULL)".to_string(),
			},
		})
		.add_operation(Operation::DropConstraintDefinition {
			table: "oauth_connection_refresh_claims".to_string(),
			constraint: Constraint::ForeignKey {
				name: "oauth_connection_refresh_claims_connection_fkey".to_string(),
				columns: vec!["oauth_connection_id".to_string()],
				referenced_table: "oauth_connections".to_string(),
				referenced_columns: vec!["id".to_string()],
				on_delete: ForeignKeyAction::Cascade,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_operation(Operation::DropConstraintDefinition {
			table: "plan_connection_refresh_claims".to_string(),
			constraint: Constraint::ForeignKey {
				name: "plan_connection_refresh_claims_owner_target".to_string(),
				columns: vec![
					"tenant".to_string(),
					"subject".to_string(),
					"provider".to_string(),
					"plan_connection_id".to_string(),
				],
				referenced_table: "plan_connections".to_string(),
				referenced_columns: vec![
					"tenant".to_string(),
					"subject".to_string(),
					"provider".to_string(),
					"id".to_string(),
				],
				on_delete: ForeignKeyAction::Cascade,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_dependency("identity", "0204_relay_runs")
		.atomic(true)
		.state_only(true)
}
