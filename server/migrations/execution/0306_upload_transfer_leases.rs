// reinhardt-migration-source: 1
// Like 0118, this reservation ledger is physical state owned by the blob
// repository. Existing non-tus reservations keep their object-lock protocol.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0306_upload_transfer_leases", "execution")
		.add_dependency("execution", "0305_event_publication")
		.database_only(true)
		.atomic(true)
		.add_operation(Operation::AddColumn {
			table: "core_blob_uploads".into(),
			column: ColumnDefinition::new("tus_id", FieldType::Uuid),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "core_blob_uploads".into(),
			column: ColumnDefinition::new("lease_until", FieldType::TimestampTz),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "core_blob_uploads".into(),
			column: ColumnDefinition::new("assembling", FieldType::Boolean),
			mysql_options: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "core_blob_uploads".into(),
			name: "core_blob_uploads_expiry".into(),
			columns: vec!["lease_until".into(), "id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: Some("lease_until IS NOT NULL".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		// Run the reverse-only precondition before dropping any columns.
		// Reinhardt has no typed reverse precondition or column comment.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0306_upload_transfer_downgrade.sql").into(),
			reverse_sql: Some(
				include_str!("sql/backward/0306_upload_transfer_downgrade.sql").into(),
			),
		})
}
