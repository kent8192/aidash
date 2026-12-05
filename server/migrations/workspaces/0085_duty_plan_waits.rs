// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0085_duty_plan_waits", "workspaces")
		.add_dependency("workspaces", "0084_conducted_task_plan")
		.atomic(true)
		.add_operation(Operation::CreateTable {
			name: "duty_plan_waits".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid).with_primary_key(true).with_not_null(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("thread_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("root_task_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("run_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("duty_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("trigger_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("requester", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("matches", FieldType::Jsonb).with_not_null(true),
				ColumnDefinition::new("condition", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("event_id", FieldType::Uuid),
				ColumnDefinition::new("released_at", FieldType::TimestampTz),
				ColumnDefinition::new("observation_only", FieldType::Boolean).with_not_null(true),
			],
			constraints: vec![],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		// Reinhardt does not express PostgreSQL row security or partial indexes.
		.add_operation(Operation::RunSQL {
			sql: "
ALTER TABLE duty_plan_waits ENABLE ROW LEVEL SECURITY;
ALTER TABLE duty_plan_waits FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON duty_plan_waits
  USING ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()))
  WITH CHECK ((SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant()));
CREATE INDEX duty_plan_waits_pending ON duty_plan_waits (tenant, duty_id, trigger_id) WHERE event_id IS NULL AND released_at IS NULL;
CREATE INDEX duty_plan_waits_receiving_card ON duty_plan_waits (tenant, thread_id);
".into(),
			reverse_sql: Some("
DROP INDEX duty_plan_waits_receiving_card;
DROP INDEX duty_plan_waits_pending;
DROP POLICY tenant_isolation ON duty_plan_waits;
ALTER TABLE duty_plan_waits NO FORCE ROW LEVEL SECURITY;
ALTER TABLE duty_plan_waits DISABLE ROW LEVEL SECURITY;
".into()),
		})
}
