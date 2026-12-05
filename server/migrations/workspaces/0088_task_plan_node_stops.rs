// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0088_task_plan_node_stops", "workspaces")
		.add_dependency("workspaces", "0087_node_handoff_cards")
		.atomic(true)
		.add_operation(Operation::CreateTable {
			name: "task_plan_node_stops".into(),
			columns: vec![
				ColumnDefinition::new("task_id", FieldType::Uuid).with_primary_key(true).with_not_null(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("card_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("conductor_run_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("retry_at", FieldType::TimestampTz).with_not_null(true),
				ColumnDefinition::new("confirmed_at", FieldType::TimestampTz),
			],
			// Enqueueing does not lock the child Task. Result settlement can
			// hold that Task while it writes the team's Card.
			constraints: vec![],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		// Reinhardt has no typed operation for PostgreSQL row security or partial indexes.
		.add_operation(Operation::RunSQL {
			sql: "
CREATE INDEX task_plan_node_stops_due ON task_plan_node_stops (retry_at, task_id) WHERE confirmed_at IS NULL;
ALTER TABLE task_plan_node_stops ENABLE ROW LEVEL SECURITY;
ALTER TABLE task_plan_node_stops FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON task_plan_node_stops
  USING ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()))
  WITH CHECK ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()));
".into(),
			reverse_sql: Some("
DROP INDEX task_plan_node_stops_due;
DROP POLICY tenant_isolation ON task_plan_node_stops;
ALTER TABLE task_plan_node_stops NO FORCE ROW LEVEL SECURITY;
ALTER TABLE task_plan_node_stops DISABLE ROW LEVEL SECURITY;
".into()),
		})
}
