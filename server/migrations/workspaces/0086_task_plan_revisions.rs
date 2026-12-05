// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0086_task_plan_revisions", "workspaces")
		.add_dependency("workspaces", "0085_duty_plan_waits")
		.atomic(true)
		.add_operation(Operation::CreateTable {
			name: "task_plan_revisions".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid).with_primary_key(true).with_not_null(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("thread_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("snapshot", FieldType::Jsonb).with_not_null(true),
			],
			constraints: vec![Constraint::ForeignKey {
				name: "task_plan_revisions_thread_id_fkey".into(),
				columns: vec!["tenant".into(), "thread_id".into()],
				referenced_table: "threads".into(),
				referenced_columns: vec!["tenant".into(), "id".into()],
				on_delete: ForeignKeyAction::Cascade,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			}],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		// Reinhardt has no typed operation for PostgreSQL row security.
		.add_operation(Operation::RunSQL {
			sql: "
ALTER TABLE task_plan_revisions ENABLE ROW LEVEL SECURITY;
ALTER TABLE task_plan_revisions FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON task_plan_revisions
  USING ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()))
  WITH CHECK ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()));
".into(),
			reverse_sql: Some("
DROP POLICY tenant_isolation ON task_plan_revisions;
ALTER TABLE task_plan_revisions NO FORCE ROW LEVEL SECURITY;
ALTER TABLE task_plan_revisions DISABLE ROW LEVEL SECURITY;
".into()),
		})
}
