// reinhardt-migration-source: 1
// ORM state for Drive job ownership tokens and durable staging reservations
// (#2015, ADR 0234). Physical constraints, indexes and forced RLS live in
// 0333_drive_job_staging.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0334_drive_job_staging_state", "execution")
		.add_dependency("execution", "0333_drive_job_staging")
		.state_only(true)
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
			constraints: vec![],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "drive_job_staging".into(),
			constraint: Constraint::ForeignKey {
				name: "drive_job_staging_drive_jobs_fkey".into(),
				columns: vec!["tenant".into(), "job_id".into()],
				referenced_table: "drive_jobs".into(),
				referenced_columns: vec!["tenant".into(), "id".into()],
				on_delete: ForeignKeyAction::NoAction,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
}
