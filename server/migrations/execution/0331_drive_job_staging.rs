// reinhardt-migration-source: 1
// Durable staging reservations for Drive publications (#2015, ADR 0234).
// Workers commit a claim-fenced reservation row before Runner/pod or blob
// upload I/O and close the transaction before calling out. Physical RLS
// policies require raw SQL because Reinhardt cannot express forced RLS.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0331_drive_job_staging", "execution")
		.add_dependency("execution", "0330_checkpoint_trees_state")
		.database_only(true)
		.atomic(true)
		.add_operation(Operation::AddColumn {
			table: "drive_jobs".into(),
			column: ColumnDefinition::new("owner_token", FieldType::Uuid).with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::CreateTable {
			name: "drive_job_staging".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("job_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("owner_token", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("digest", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("size", FieldType::BigInteger).with_not_null(true),
				ColumnDefinition::new("state", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("lease_until", FieldType::TimestampTz).with_not_null(true),
				ColumnDefinition::new("created_at", FieldType::TimestampTz).with_not_null(true),
			],
			constraints: vec![
				// Every Tenant-owned table references the Tenant root.
				Constraint::ForeignKey {
					name: "drive_job_staging_tenant_fkey".into(),
					columns: vec!["tenant".into()],
					referenced_table: "tenants".into(),
					referenced_columns: vec!["name".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "drive_job_staging_drive_jobs_fkey".into(),
					columns: vec!["tenant".into(), "job_id".into()],
					referenced_table: "drive_jobs".into(),
					referenced_columns: vec!["tenant".into(), "id".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Unique {
					name: "drive_job_staging_job_digest_key".into(),
					columns: vec!["job_id".into(), "digest".into()],
				},
				Constraint::Check {
					name: "drive_job_staging_size_check".into(),
					expression: "size >= 0".into(),
				},
				Constraint::Check {
					name: "drive_job_staging_state_check".into(),
					expression: "state IN ('reserved', 'uploaded')".into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "drive_job_staging".into(),
			name: "drive_job_staging_tenant_digest".into(),
			columns: vec!["tenant".into(), "digest".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "drive_job_staging".into(),
			name: "drive_job_staging_expiry".into(),
			columns: vec!["lease_until".into(), "id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		// A Drive job reserves its blob like the other staging owners (ADR 0255).
		.add_operation(Operation::DropConstraintDefinition {
			table: "core_blob_uploads".into(),
			constraint: Constraint::Check {
				name: "core_blob_uploads_purpose".into(),
				expression: "purpose IN ('object', 'tus', 'snapshot', 'checkpoint_tree', 'fold', \
					'stint_rebase', 'space_base')"
					.into(),
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "core_blob_uploads".into(),
			constraint: Constraint::Check {
				name: "core_blob_uploads_purpose".into(),
				expression: "purpose IN ('object', 'tus', 'snapshot', 'checkpoint_tree', 'fold', \
					'stint_rebase', 'space_base', 'drive_job')"
					.into(),
			},
		})
		// Reinhardt has no operations for forced PostgreSQL row-level security.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0331_drive_job_staging_rls.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0331_drive_job_staging_rls.sql").into()),
		})
}
