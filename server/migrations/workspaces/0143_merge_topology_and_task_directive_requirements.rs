// reinhardt-migration-source: 1
// Both develop's workspaces/0076_task_directive_requirements and the branch's
// workspaces/0096_external_agent_findings_requirements drop and re-add the
// tasks_content CHECK constraint with different expressions, and either parent
// may run last. This merge migration restores one combined rule allowing both
// corrects_deliverable and extract_external_agent_findings directives.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new(
		"0143_merge_topology_and_task_directive_requirements",
		"workspaces",
	)
	.add_dependency("workspaces", "0142_merge_topology_and_model_relations")
	.add_dependency("workspaces", "0076_task_directive_requirements")
	.database_only(true)
	.atomic(true)
	.add_operation(Operation::DropConstraintDefinition {
		table: "tasks".into(),
		constraint: Constraint::Check {
			name: "tasks_content".into(),
			expression: r#"COALESCE(
					length(btrim(title, E'\u0009\u000a\u000b\u000c\u000d \u0085\u00a0\u1680\u2000\u2001\u2002\u2003\u2004\u2005\u2006\u2007\u2008\u2009\u200a\u2028\u2029\u202f\u205f\u3000')) > 0
					AND length(btrim(description, E'\u0009\u000a\u000b\u000c\u000d \u0085\u00a0\u1680\u2000\u2001\u2002\u2003\u2004\u2005\u2006\u2007\u2008\u2009\u200a\u2028\u2029\u202f\u205f\u3000')) > 0
					AND revision >= 0 AND revision < 9223372036854775807
					AND CASE WHEN jsonb_typeof(requirements) = 'object' THEN
						(requirements - ARRAY['kind', 'query', 'capability', 'language', 'skill', 'tag', 'model', 'extract_external_agent_findings']) = '{}'::jsonb
						AND NOT jsonb_path_exists(requirements - 'extract_external_agent_findings',
							'strict $.*?(@.type() != "string" && @.type() != "null")', '{}'::jsonb, true)
						AND CASE
							WHEN requirements->'extract_external_agent_findings' IS NULL THEN true
							WHEN jsonb_typeof(requirements->'extract_external_agent_findings') = 'object' THEN
								((requirements->'extract_external_agent_findings') - ARRAY['run_id', 'exchange_id']) = '{}'::jsonb
								AND jsonb_typeof(requirements->'extract_external_agent_findings'->'run_id') = 'string'
								AND jsonb_typeof(requirements->'extract_external_agent_findings'->'exchange_id') = 'string'
							ELSE false
						END
					ELSE false END,
					false)"#.into(),
		},
	})
	.add_operation(Operation::AddConstraintDefinition {
		table: "tasks".into(),
		constraint: Constraint::Check {
			name: "tasks_content".into(),
			expression: r#"COALESCE(
					length(btrim(title, E'\u0009\u000a\u000b\u000c\u000d \u0085\u00a0\u1680\u2000\u2001\u2002\u2003\u2004\u2005\u2006\u2007\u2008\u2009\u200a\u2028\u2029\u202f\u205f\u3000')) > 0
					AND length(btrim(description, E'\u0009\u000a\u000b\u000c\u000d \u0085\u00a0\u1680\u2000\u2001\u2002\u2003\u2004\u2005\u2006\u2007\u2008\u2009\u200a\u2028\u2029\u202f\u205f\u3000')) > 0
					AND revision >= 0 AND revision < 9223372036854775807
					AND CASE WHEN jsonb_typeof(requirements) = 'object' THEN
						(requirements - ARRAY['kind', 'query', 'capability', 'language', 'skill', 'tag', 'model', 'corrects_deliverable', 'extract_external_agent_findings']) = '{}'::jsonb
						AND NOT jsonb_path_exists(requirements - ARRAY['extract_external_agent_findings', 'corrects_deliverable'],
							'strict $.*?(@.type() != "string" && @.type() != "null")', '{}'::jsonb, true)
						AND COALESCE(jsonb_typeof(requirements->'corrects_deliverable'), 'object') = 'object'
						AND CASE
							WHEN requirements->'extract_external_agent_findings' IS NULL THEN true
							WHEN jsonb_typeof(requirements->'extract_external_agent_findings') = 'object' THEN
								((requirements->'extract_external_agent_findings') - ARRAY['run_id', 'exchange_id']) = '{}'::jsonb
								AND jsonb_typeof(requirements->'extract_external_agent_findings'->'run_id') = 'string'
								AND jsonb_typeof(requirements->'extract_external_agent_findings'->'exchange_id') = 'string'
							ELSE false
						END
					ELSE false END,
					false)"#.into(),
		},
	})
}
