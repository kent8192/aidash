// reinhardt-migration-source: 1
// The person-owned protective concurrency ceiling of one Work Queue in a
// Conducted Thread (ADR 0193). A person sets it from the queue limit control;
// the Conductor's Topology document never carries it. The row is keyed by
// (tenant, thread_id, queue) so a Topology replacement keeps the person's
// decision, and `revision` rejects a stale edit. 0084 is the Tenant row policy.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0091_thread_queue_limits", "workspaces")
		.add_dependency("workspaces", "0090_nested_task_plan_threads")
		.database_only(true)
		.atomic(true)
		.add_operation(Operation::CreateTable {
			name: "thread_queue_limits".into(),
			columns: vec![
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("thread_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("queue", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("max_concurrency", FieldType::BigInteger).with_not_null(true),
				ColumnDefinition::new("why_limit", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("revision", FieldType::BigInteger).with_not_null(true),
				ColumnDefinition::new("updated_by", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("updated_at", FieldType::TimestampTz).with_not_null(true),
			],
			constraints: vec![
				Constraint::ForeignKey {
					name: "thread_queue_limits_tenant_fkey".into(),
					columns: vec!["tenant".into()],
					referenced_table: "tenants".into(),
					referenced_columns: vec!["name".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::Restrict,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "thread_queue_limits_thread_fkey".into(),
					columns: vec!["tenant".into(), "thread_id".into()],
					referenced_table: "threads".into(),
					referenced_columns: vec!["tenant".into(), "id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::Restrict,
					deferrable: None,
				},
				Constraint::Check {
					name: "thread_queue_limits_check".into(),
					expression: "max_concurrency >= 1 AND char_length(why_limit) BETWEEN 1 AND 500"
						.into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "thread_queue_limits".into(),
			constraint: Constraint::PrimaryKey {
				name: "thread_queue_limits_pkey".into(),
				columns: vec!["tenant".into(), "thread_id".into(), "queue".into()],
			},
		})
}
