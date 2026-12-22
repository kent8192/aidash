// reinhardt-migration-source: 1
// Durable reclamation claim token on core_blobs (#2015, ADR 0234).
// Reclamation claims a row in TX 1, deletes bytes from blob storage outside any
// database transaction, and deletes the catalog row and quota charge in TX 2.
// Publication locks reject rows with a non-null reclaiming_token.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0312_core_blob_reclaiming", "execution")
		.add_dependency("execution", "0311_drive_job_staging_state")
		.database_only(true)
		.atomic(true)
		.add_operation(Operation::AddColumn {
			table: "core_blobs".into(),
			column: ColumnDefinition::new("reclaiming_token", FieldType::Uuid).with_not_null(false),
			mysql_options: None,
		})
}
