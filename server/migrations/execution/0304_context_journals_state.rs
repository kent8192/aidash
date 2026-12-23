// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0304_context_journals_state", "execution")
		.add_dependency("execution", "0303_context_journals")
		.state_only(true)
		.atomic(true)
		.add_operation(Operation::CreateTable {
			name: "run_context_journals".into(),
			columns: vec![
				ColumnDefinition::new("run_id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("journal_state", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("extraction_outcome", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("last_seq", FieldType::BigInteger).with_not_null(true),
				ColumnDefinition::new("closed_at", FieldType::TimestampTz).with_not_null(false),
				ColumnDefinition::new("grace_until", FieldType::TimestampTz).with_not_null(false),
				ColumnDefinition::new("hard_ttl_at", FieldType::TimestampTz).with_not_null(false),
				ColumnDefinition::new("archived_at", FieldType::TimestampTz).with_not_null(false),
				ColumnDefinition::new("archive_location", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("archive_digest", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("archive_bytes", FieldType::BigInteger).with_not_null(false),
				ColumnDefinition::new("expired_at", FieldType::TimestampTz).with_not_null(false),
				ColumnDefinition::new("erased_at", FieldType::TimestampTz).with_not_null(false),
				ColumnDefinition::new("provider_activity_summary", FieldType::Jsonb)
					.with_not_null(false),
			],
			constraints: vec![],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
}
