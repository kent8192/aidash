// reinhardt-migration-source: 1
// Model state only: the guards of 0155 and 0160 that the models leave to the database.
// The database keeps what it has (#2262).

use reinhardt::db::migrations::FieldType;
use reinhardt::db::migrations::prelude::*;
pub(super) fn migration() -> Migration {
	Migration::new("0171_declared_model_state", "workspaces")
		.add_operation(Operation::DropNamedIndex {
			table: "tasks".to_string(),
			name: "idx_tasks_abandoned_by_run_id_95fe7c2a4e6e8cbd".to_string(),
			columns: vec!["abandoned_by_run_id".to_string()],
			unique: false,
			index_type: None,
			where_clause: Some("abandoned_by_run_id IS NOT NULL".to_string()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::DropConstraintDefinition {
			table: "app_request_keys".to_string(),
			constraint: Constraint::ForeignKey {
				name: "app_request_keys_tenant_fkey".to_string(),
				columns: vec!["tenant".to_string()],
				referenced_table: "tenants".to_string(),
				referenced_columns: vec!["name".to_string()],
				on_delete: ForeignKeyAction::NoAction,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_operation(Operation::DropConstraintDefinition {
			table: "tasks".to_string(),
			constraint: Constraint::Check {
				name: "tasks_content".to_string(),
				expression: "COALESCE(\n\t\t\t\t\tlength(btrim(title, E'\\u0009\\u000a\\u000b\\u000c\\u000d \\u0085\\u00a0\\u1680\\u2000\\u2001\\u2002\\u2003\\u2004\\u2005\\u2006\\u2007\\u2008\\u2009\\u200a\\u2028\\u2029\\u202f\\u205f\\u3000')) > 0\n\t\t\t\t\tAND length(btrim(description, E'\\u0009\\u000a\\u000b\\u000c\\u000d \\u0085\\u00a0\\u1680\\u2000\\u2001\\u2002\\u2003\\u2004\\u2005\\u2006\\u2007\\u2008\\u2009\\u200a\\u2028\\u2029\\u202f\\u205f\\u3000')) > 0\n\t\t\t\t\tAND revision >= 0 AND revision < 9223372036854775807\n\t\t\t\t\tAND CASE WHEN jsonb_typeof(requirements) = 'object' THEN\n\t\t\t\t\t\t(requirements - ARRAY['kind', 'query', 'capability', 'language', 'skill', 'tag', 'model', 'corrects_deliverable', 'corrects_closed_root_deliverable', 'extract_external_agent_findings']) = '{}'::jsonb\n\t\t\t\t\t\tAND NOT jsonb_path_exists(requirements - ARRAY['extract_external_agent_findings', 'corrects_deliverable', 'corrects_closed_root_deliverable'],\n\t\t\t\t\t\t\t'strict $.*?(@.type() != \"string\" && @.type() != \"null\")', '{}'::jsonb, true)\n\t\t\t\t\t\tAND COALESCE(jsonb_typeof(requirements->'corrects_deliverable'), 'object') = 'object'\n\t\t\t\t\t\tAND COALESCE(jsonb_typeof(requirements->'corrects_closed_root_deliverable'), 'object') = 'object'\n\t\t\t\t\t\tAND CASE\n\t\t\t\t\t\t\tWHEN requirements->'extract_external_agent_findings' IS NULL THEN true\n\t\t\t\t\t\t\tWHEN jsonb_typeof(requirements->'extract_external_agent_findings') = 'object' THEN\n\t\t\t\t\t\t\t\t((requirements->'extract_external_agent_findings') - ARRAY['run_id', 'exchange_id']) = '{}'::jsonb\n\t\t\t\t\t\t\t\tAND jsonb_typeof(requirements->'extract_external_agent_findings'->'run_id') = 'string'\n\t\t\t\t\t\t\t\tAND jsonb_typeof(requirements->'extract_external_agent_findings'->'exchange_id') = 'string'\n\t\t\t\t\t\t\tELSE false\n\t\t\t\t\t\tEND\n\t\t\t\t\tELSE false END,\n\t\t\t\t\tfalse)"
					.to_string(),
			},
		})
		.add_operation(Operation::DropConstraintDefinition {
			table: "workspace_deliverable_lineage_events".to_string(),
			constraint: Constraint::ForeignKey {
				name: "workspace_deliverable_lineage_events_tenants_fkey".to_string(),
				columns: vec!["tenant".to_string()],
				referenced_table: "tenants".to_string(),
				referenced_columns: vec!["name".to_string()],
				on_delete: ForeignKeyAction::NoAction,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_dependency("workspaces", "0170_duty_seats_rules")
		.atomic(true)
		.state_only(true)
}
