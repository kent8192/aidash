// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0155_deliverable_lineage_taint", "workspaces")
		.add_dependency("workspaces", "0154_task_abandoned_by_run")
		.add_dependency("execution", "0323_task_settlements")
		.atomic(true)
		.add_operation(Operation::CreateTable {
			name: "workspace_deliverable_lineage_events".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("root_task_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("seq", FieldType::BigInteger).with_not_null(true),
				ColumnDefinition::new("event_kind", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("source_event_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("deliverable_id", FieldType::Uuid),
				ColumnDefinition::new("payload", FieldType::Jsonb).with_not_null(true),
				ColumnDefinition::new("created_at", FieldType::TimestampTz).with_not_null(true),
			],
			constraints: vec![Constraint::ForeignKey {
				name: "workspace_deliverable_lineage_events_tenants_fkey".into(),
				columns: vec!["tenant".into()],
				referenced_table: "tenants".into(),
				referenced_columns: vec!["name".into()],
				on_delete: ForeignKeyAction::NoAction,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			}],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		// Forced RLS, Tenant policies, identity seq, check constraint, a unique
		// index with NULLS NOT DISTINCT, partial index, and CURRENT_TIMESTAMP default require
		// PostgreSQL-specific DDL.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0155_deliverable_lineage_taint.sql").into(),
			reverse_sql: Some(
				include_str!("sql/backward/0155_deliverable_lineage_taint.sql").into(),
			),
		})
		// The Deliverable a Thread Attachment is a copy of (ADR 0253 Section 3).
		.add_operation(Operation::AddColumn {
			table: "channel_attachments".into(),
			column: ColumnDefinition::new("deliverable_id", FieldType::Uuid),
			mysql_options: None,
		})
		// Admit the closed-Root correction directive object alongside
		// `corrects_deliverable` (ADR 0173, ADR 0253, #1510).
		.add_operation(Operation::DropConstraintDefinition {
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
		.add_operation(Operation::AddConstraintDefinition {
			table: "tasks".into(),
			constraint: Constraint::Check {
				name: "tasks_content".into(),
				expression: r#"COALESCE(
					length(btrim(title, E'\u0009\u000a\u000b\u000c\u000d \u0085\u00a0\u1680\u2000\u2001\u2002\u2003\u2004\u2005\u2006\u2007\u2008\u2009\u200a\u2028\u2029\u202f\u205f\u3000')) > 0
					AND length(btrim(description, E'\u0009\u000a\u000b\u000c\u000d \u0085\u00a0\u1680\u2000\u2001\u2002\u2003\u2004\u2005\u2006\u2007\u2008\u2009\u200a\u2028\u2029\u202f\u205f\u3000')) > 0
					AND revision >= 0 AND revision < 9223372036854775807
					AND CASE WHEN jsonb_typeof(requirements) = 'object' THEN
						(requirements - ARRAY['kind', 'query', 'capability', 'language', 'skill', 'tag', 'model', 'corrects_deliverable', 'corrects_closed_root_deliverable', 'extract_external_agent_findings']) = '{}'::jsonb
						AND NOT jsonb_path_exists(requirements - ARRAY['extract_external_agent_findings', 'corrects_deliverable', 'corrects_closed_root_deliverable'],
							'strict $.*?(@.type() != "string" && @.type() != "null")', '{}'::jsonb, true)
						AND COALESCE(jsonb_typeof(requirements->'corrects_deliverable'), 'object') = 'object'
						AND COALESCE(jsonb_typeof(requirements->'corrects_closed_root_deliverable'), 'object') = 'object'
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
		// Reversal starts here, before any constraint is rebuilt. PostgreSQL
		// procedural blocks are outside Reinhardt's typed operations.
		.add_operation(Operation::RunSQL {
			sql: "SELECT 1".into(),
			reverse_sql: Some(
				include_str!("sql/backward/0155_deliverable_lineage_taint_preflight.sql").into(),
			),
		})
}
