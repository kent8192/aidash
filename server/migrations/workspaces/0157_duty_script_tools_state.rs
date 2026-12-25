// reinhardt-migration-source: 1
// ORM state for the columns 0156_duty_script_tools added or relaxed (#1657).
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0157_duty_script_tools_state", "workspaces")
		.add_dependency("workspaces", "0156_duty_script_tools")
		.state_only(true)
		.atomic(true)
		.add_operation(Operation::AddColumn {
			table: "duties".into(),
			column: ColumnDefinition::new("router_tool", FieldType::Text),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "duties".into(),
			column: ColumnDefinition::new("watcher_tool", FieldType::Text),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "duties".into(),
			column: ColumnDefinition::new("allowed_script_tools", FieldType::Jsonb)
				.with_not_null(true),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "duty_script_versions".into(),
			column: ColumnDefinition::new("tool", FieldType::Text),
			mysql_options: None,
		})
		.add_operation(Operation::AlterColumn {
			table: "duty_script_versions".into(),
			column: "language".into(),
			old_definition: Some(
				ColumnDefinition::new("language", FieldType::Text).with_not_null(true),
			),
			new_definition: ColumnDefinition::new("language", FieldType::Text),
			mysql_options: None,
		})
		.add_operation(Operation::AlterColumn {
			table: "duty_script_versions".into(),
			column: "source".into(),
			old_definition: Some(
				ColumnDefinition::new("source", FieldType::Text).with_not_null(true),
			),
			new_definition: ColumnDefinition::new("source", FieldType::Text),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "duty_script_runs".into(),
			column: ColumnDefinition::new("tool", FieldType::Text),
			mysql_options: None,
		})
		.add_operation(Operation::AlterColumn {
			table: "duty_script_runs".into(),
			column: "language".into(),
			old_definition: Some(
				ColumnDefinition::new("language", FieldType::Text).with_not_null(true),
			),
			new_definition: ColumnDefinition::new("language", FieldType::Text),
			mysql_options: None,
		})
		.add_operation(Operation::AlterColumn {
			table: "duty_script_runs".into(),
			column: "source".into(),
			old_definition: Some(
				ColumnDefinition::new("source", FieldType::Text).with_not_null(true),
			),
			new_definition: ColumnDefinition::new("source", FieldType::Text),
			mysql_options: None,
		})
		.add_operation(Operation::AlterColumn {
			table: "duty_script_runs".into(),
			column: "stdin".into(),
			old_definition: Some(
				ColumnDefinition::new("stdin", FieldType::Text).with_not_null(true),
			),
			new_definition: ColumnDefinition::new("stdin", FieldType::Text),
			mysql_options: None,
		})
}
