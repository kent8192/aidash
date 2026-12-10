// reinhardt-migration-source: 1
// A Workload Certificate names its Cell for the lifetime of the Cell.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0157_cell_names", "identity")
		.add_dependency("identity", "0156_cell_directory")
		.database_only(true)
		.atomic(true)
		.add_operation(Operation::CreateTable {
			name: "cell_directory_cells".into(),
			columns: vec![ColumnDefinition::new("name", FieldType::Text)
				.with_not_null(true).with_primary_key(true)],
			constraints: vec![Constraint::Check {
				name: "cell_directory_dns_label".into(),
				expression: r#"octet_length(name) BETWEEN 1 AND 63 AND name COLLATE "C" ~ '^[a-z0-9]([a-z0-9-]*[a-z0-9])?$'"#.into(),
			}],
			without_rowid: None, interleave_in_parent: None, partition: None,
		})
		// A migration seed and PostgreSQL statement triggers for permanent
		// identity claims. Reinhardt has no statement-trigger operation.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0157_cell_names.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0157_cell_names.sql").into()),
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "tenants".into(),
			constraint: Constraint::ForeignKey {
				name: "tenants_home_cell_fk".into(),
				columns: vec!["home_cell".into()],
				referenced_table: "cell_directory_cells".into(),
				referenced_columns: vec!["name".into()],
				on_delete: ForeignKeyAction::Restrict, on_update: ForeignKeyAction::Restrict,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "node_names".into(),
			constraint: Constraint::ForeignKey {
				name: "node_names_cell_fk".into(),
				columns: vec!["cell".into()],
				referenced_table: "cell_directory_cells".into(),
				referenced_columns: vec!["name".into()],
				on_delete: ForeignKeyAction::Restrict, on_update: ForeignKeyAction::Restrict,
				deferrable: None,
			},
		})
}
