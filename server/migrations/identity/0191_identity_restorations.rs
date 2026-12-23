// reinhardt-migration-source: 1
// A Deployment Administrator restores an External Identity in the common
// authentication service with a call that no transaction covers (#2015,
// ADR 0234). The row records the restoration before the call. It is deleted
// once the administrator's grant was checked again, or once the restoration was
// withdrawn.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0191_identity_restorations", "identity")
		.add_dependency("identity", "0190_retired_secret_resources")
		.atomic(true)
		.add_operation(Operation::CreateTable {
			name: "identity_restorations".into(),
			columns: vec![
				ColumnDefinition::new("identity_id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("restoration_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("withdrawing", FieldType::Boolean)
					.with_not_null(true)
					.with_default(Some("false".into())),
				ColumnDefinition::new("settle_at", FieldType::TimestampTz).with_not_null(true),
			],
			constraints: vec![],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
}
