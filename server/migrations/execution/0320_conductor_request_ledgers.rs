// reinhardt-migration-source: 1
// ADR 0240: the Card-scoped Conductor Request ledger. One row per Card, keyed
// by the local Card and never by a federation trace; the Card Writer is its
// only writer. The tenant-scoped foreign key, row level security and the
// partial sweep index need RunSQL (see the SQL file).
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0320_conductor_request_ledgers", "execution")
		.add_dependency("execution", "0319_merge_ask_delivery_and_settle_wait")
		.atomic(true)
		.add_operation(Operation::CreateTable {
			name: "conductor_request_ledgers".into(),
			columns: vec![
				ColumnDefinition::new("card_id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("ledger", FieldType::Jsonb).with_not_null(true),
				ColumnDefinition::new("open_requests", FieldType::Integer).with_not_null(true),
				ColumnDefinition::new("owes_delivery", FieldType::Boolean).with_not_null(true),
				ColumnDefinition::new("revision", FieldType::BigInteger).with_not_null(true),
				ColumnDefinition::new("updated_at", FieldType::TimestampTz).with_not_null(true),
			],
			constraints: vec![],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0320_conductor_request_ledgers.sql").into(),
			reverse_sql: Some(
				include_str!("sql/backward/0320_conductor_request_ledgers.sql").into(),
			),
		})
}
