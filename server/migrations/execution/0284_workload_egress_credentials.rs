// reinhardt-migration-source: 1
// Only the digest of a random credential is durable. The bound Run/Space owns its lifetime.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0284_workload_egress_credentials", "execution")
		.add_dependency("execution", "0253_inference_attempt_throttle")
		.atomic(true)
		.add_operation(Operation::CreateTable {
			name: "workload_egress_credentials".into(),
			columns: vec![
				ColumnDefinition::new("digest", FieldType::Text)
					.with_primary_key(true)
					.with_not_null(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("kind", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("space_id", FieldType::Uuid),
				ColumnDefinition::new("run_id", FieldType::Uuid),
				ColumnDefinition::new("owner_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("subject", FieldType::Text),
				ColumnDefinition::new("expires", FieldType::BigInteger),
			],
			constraints: vec![],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
        .add_operation(Operation::AddConstraintDefinition {
            table: "workload_egress_credentials".into(),
            constraint: Constraint::ForeignKey {
                name: "workload_egress_credentials_tenant_fkey".into(),
                columns: vec!["tenant".into()],
                referenced_table: "tenants".into(),
                referenced_columns: vec!["name".into()],
                on_delete: ForeignKeyAction::Cascade,
                on_update: ForeignKeyAction::NoAction,
                deferrable: None,
            },
        })
        .add_operation(Operation::AddConstraintDefinition {
            table: "workload_egress_credentials".into(),
            constraint: Constraint::ForeignKey {
                name: "workload_egress_credentials_space_id_fkey".into(),
                columns: vec!["tenant".into(), "space_id".into()],
                referenced_table: "scratch_spaces".into(),
                referenced_columns: vec!["tenant".into(), "id".into()],
                on_delete: ForeignKeyAction::Cascade,
                on_update: ForeignKeyAction::NoAction,
                deferrable: None,
            },
        })
        .add_operation(Operation::AddConstraintDefinition {
            table: "workload_egress_credentials".into(),
            constraint: Constraint::ForeignKey {
                name: "workload_egress_credentials_run_id_fkey".into(),
                columns: vec!["tenant".into(), "run_id".into()],
                referenced_table: "task_executions".into(),
                referenced_columns: vec!["tenant".into(), "id".into()],
                on_delete: ForeignKeyAction::Cascade,
                on_update: ForeignKeyAction::NoAction,
                deferrable: None,
            },
        })
	// Reinhardt has no row-level security policy operation.
	.add_operation(Operation::RunSQL {
		sql: include_str!("sql/forward/0284_workload_egress_credentials.sql").into(),
		reverse_sql: Some(include_str!("sql/backward/0284_workload_egress_credentials.sql").into()),
	})
}
