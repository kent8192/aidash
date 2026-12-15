// reinhardt-migration-source: 1
// Either parent may run first. Match 0076's directive objects here and
// let 0143 validate the findings fields once both histories have merged.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0096_external_agent_findings_requirements", "workspaces")
		.add_dependency("workspaces", "0095_drop_unreadable_topologies")
		.database_only(true)
		.atomic(true)
		.add_operation(Operation::DropConstraintDefinition {
			table: "tasks".into(),
			constraint: Constraint::Check {
				name: "tasks_content".into(),
				expression: r#"COALESCE(((length(btrim(title, E'\u0009\u000a\u000b\u000c\u000d \u0085\u00a0\u1680\u2000\u2001\u2002\u2003\u2004\u2005\u2006\u2007\u2008\u2009\u200a\u2028\u2029\u202f\u205f\u3000'::text)) > 0) AND (length(btrim(description, E'\u0009\u000a\u000b\u000c\u000d \u0085\u00a0\u1680\u2000\u2001\u2002\u2003\u2004\u2005\u2006\u2007\u2008\u2009\u200a\u2028\u2029\u202f\u205f\u3000'::text)) > 0) AND (jsonb_typeof(requirements) = 'object'::text) AND (revision >= 0) AND (revision < '9223372036854775807'::bigint) AND
					CASE
					WHEN (jsonb_typeof(requirements) = 'object'::text) THEN ((requirements - ARRAY['kind'::text, 'query'::text, 'capability'::text, 'language'::text, 'skill'::text, 'tag'::text, 'model'::text]) = '{}'::jsonb)
					ELSE false
					END AND (NOT jsonb_path_exists(requirements, 'strict $.*?(@.type() != "string" && @.type() != "null")'::jsonpath, '{}'::jsonb, true))), false)"#.into(),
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
						AND COALESCE(jsonb_typeof(requirements->'extract_external_agent_findings'), 'object') = 'object'
					ELSE false END,
					false)"#.into(),
			},
		})
}
