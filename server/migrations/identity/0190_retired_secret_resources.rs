// reinhardt-migration-source: 1
// A Secret Store resource lives once (#2015, ADR 0234). `retired_at` keeps the
// name of a deleted resource, so a writer whose claim on the owning record has
// expired cannot bring the resource back. `retired_secret_names` keeps those of
// a Store outside this database, where a sweep deletes what arrives late.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0190_retired_secret_resources", "identity")
		.add_dependency("identity", "0189_oauth_client_changes")
		.atomic(true)
		.add_operation(Operation::AddColumn {
			table: "credential_store_resources".into(),
			column: ColumnDefinition::new("retired_at", FieldType::TimestampTz),
			mysql_options: None,
		})
		.add_operation(Operation::CreateTable {
			name: "retired_secret_names".into(),
			columns: vec![
				ColumnDefinition::new("resource", FieldType::Text)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("retired_at", FieldType::TimestampTz).with_not_null(true),
				ColumnDefinition::new("sweep_at", FieldType::TimestampTz).with_not_null(true),
			],
			constraints: vec![],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateIndex {
			table: "retired_secret_names".into(),
			columns: vec!["sweep_at".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
}
