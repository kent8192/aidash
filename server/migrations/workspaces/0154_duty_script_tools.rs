// reinhardt-migration-source: 1
// Duty Script tool bindings (#1657): exact-version Router/Watcher Script tool
// pins, inline Script tool allowlist, and TypeScript (Deno) support in inline
// Router/Watcher script checks. A saved version and a run hold either code or
// the Script tool version they name. The ORM state is 0155.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0154_duty_script_tools", "workspaces")
		.add_dependency("workspaces", "0153_merge_heartbeats_and_app_data")
		.database_only(true)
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
				.with_not_null(true)
				.with_default(Some("'[]'::jsonb".into())),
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
		.add_operation(Operation::AddConstraintDefinition {
			table: "duties".into(),
			constraint: Constraint::Check {
				name: "duties_allowed_script_tools_check".into(),
				expression: "jsonb_typeof(allowed_script_tools) = 'array'".into(),
			},
		})
		.add_operation(Operation::DropConstraintDefinition {
			table: "duties".into(),
			constraint: Constraint::Check {
				name: "duties_router_check".into(),
				expression: "router IS NULL OR (jsonb_typeof(router) = 'object' AND router->>'language' IN ('python', 'shell') AND jsonb_typeof(router->'source') = 'string')".into(),
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "duties".into(),
			constraint: Constraint::Check {
				name: "duties_router_check".into(),
				expression: "(router IS NULL OR router_tool IS NULL) AND (router IS NULL OR (jsonb_typeof(router) = 'object' AND router->>'language' IN ('python', 'shell', 'typescript') AND jsonb_typeof(router->'source') = 'string'))".into(),
			},
		})
		.add_operation(Operation::DropConstraintDefinition {
			table: "duties".into(),
			constraint: Constraint::Check {
				name: "duties_watcher_check".into(),
				expression: "watcher IS NULL OR (jsonb_typeof(watcher) = 'object' AND watcher->'script'->>'language' IN ('python', 'shell') AND jsonb_typeof(watcher->'script'->'source') = 'string' AND jsonb_typeof(watcher->'every_seconds') = 'number')".into(),
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "duties".into(),
			constraint: Constraint::Check {
				name: "duties_watcher_check".into(),
				expression: "(watcher IS NOT NULL OR watcher_tool IS NULL) AND (watcher IS NULL OR (jsonb_typeof(watcher) = 'object' AND jsonb_typeof(watcher->'every_seconds') = 'number' AND (watcher_tool IS NOT NULL) = (watcher->'script' IS NULL) AND (watcher->'script' IS NULL OR (watcher->'script'->>'language' IN ('python', 'shell', 'typescript') AND jsonb_typeof(watcher->'script'->'source') = 'string'))))".into(),
			},
		})
		.add_operation(Operation::DropConstraintDefinition {
			table: "duty_script_versions".into(),
			constraint: Constraint::Check {
				name: "duty_script_versions_check".into(),
				expression: "role IN ('router', 'watcher') AND language IN ('python', 'shell') AND octet_length(source) <= 65536 AND (role = 'watcher') = (every_seconds IS NOT NULL)".into(),
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "duty_script_versions".into(),
			constraint: Constraint::Check {
				name: "duty_script_versions_check".into(),
				expression: "role IN ('router', 'watcher') AND (role = 'watcher') = (every_seconds IS NOT NULL) AND (tool IS NULL) = (language IS NOT NULL) AND (tool IS NULL) = (source IS NOT NULL) AND (language IS NULL OR language IN ('python', 'shell', 'typescript')) AND (source IS NULL OR octet_length(source) <= 65536)".into(),
			},
		})
		.add_operation(Operation::DropConstraintDefinition {
			table: "duty_script_runs".into(),
			constraint: Constraint::Check {
				name: "duty_script_runs_check".into(),
				expression: "role IN ('router', 'watcher') AND language IN ('python', 'shell') AND octet_length(source) <= 65536 AND (role = 'router') = (event_id IS NOT NULL)".into(),
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "duty_script_runs".into(),
			constraint: Constraint::Check {
				name: "duty_script_runs_check".into(),
				expression: "role IN ('router', 'watcher') AND (role = 'router') = (event_id IS NOT NULL) AND (tool IS NULL) = (stdin IS NOT NULL) AND (tool IS NULL) = (language IS NOT NULL) AND (tool IS NULL) = (source IS NOT NULL) AND (language IS NULL OR language IN ('python', 'shell', 'typescript')) AND (source IS NULL OR octet_length(source) <= 65536)".into(),
			},
		})
}
