// reinhardt-migration-source: 1
// A Secret Store resource lives once (#2015, ADR 0234). `retired_at` keeps the
// name of a deleted resource, so a writer whose claim on the owning record has
// expired cannot bring the resource back.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0188_retired_secret_resources", "identity")
		.add_dependency("identity", "0187_oauth_client_changes")
		.atomic(true)
		.add_operation(Operation::AddColumn {
			table: "credential_store_resources".into(),
			column: ColumnDefinition::new("retired_at", FieldType::TimestampTz),
			mysql_options: None,
		})
}
