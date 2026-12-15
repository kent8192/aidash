// reinhardt-migration-source: 1
// Correction Requests and External Agent findings extractions (#1321) carry
// their directive as an object under `corrects_deliverable` or
// `extract_external_agent_findings` in Task requirements. The original check
// allowed only the registry search keys with string values, so creating such
// a Task failed. Allow those two keys with object values; every other key
// keeps the search-criteria rule. The check is database-only, as 0002
// created it.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0076_task_directive_requirements", "workspaces")
		.add_dependency("workspaces", "0075_model_relations")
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
				expression: r#"COALESCE(((length(btrim(title, E'\u0009\u000a\u000b\u000c\u000d \u0085\u00a0\u1680\u2000\u2001\u2002\u2003\u2004\u2005\u2006\u2007\u2008\u2009\u200a\u2028\u2029\u202f\u205f\u3000'::text)) > 0) AND (length(btrim(description, E'\u0009\u000a\u000b\u000c\u000d \u0085\u00a0\u1680\u2000\u2001\u2002\u2003\u2004\u2005\u2006\u2007\u2008\u2009\u200a\u2028\u2029\u202f\u205f\u3000'::text)) > 0) AND (jsonb_typeof(requirements) = 'object'::text) AND (revision >= 0) AND (revision < '9223372036854775807'::bigint) AND
						CASE
						WHEN (jsonb_typeof(requirements) = 'object'::text) THEN ((requirements - ARRAY['kind'::text, 'query'::text, 'capability'::text, 'language'::text, 'skill'::text, 'tag'::text, 'model'::text, 'corrects_deliverable'::text, 'extract_external_agent_findings'::text]) = '{}'::jsonb)
						ELSE false
						END AND (NOT jsonb_path_exists((requirements - ARRAY['corrects_deliverable'::text, 'extract_external_agent_findings'::text]), 'strict $.*?(@.type() != "string" && @.type() != "null")'::jsonpath, '{}'::jsonb, true)) AND (COALESCE(jsonb_typeof(requirements -> 'corrects_deliverable'::text), 'object'::text) = 'object'::text) AND (COALESCE(jsonb_typeof(requirements -> 'extract_external_agent_findings'::text), 'object'::text) = 'object'::text)), false)"#.into(),
			},
		})
}
