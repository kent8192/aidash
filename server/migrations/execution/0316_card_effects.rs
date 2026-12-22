// reinhardt-migration-source: 1
// #1847 (ADR 0222): a team-wide stop no longer needs every member at once.
// Its effects are queued one per row; those that meet a busy member wait
// for the Card Writer. The tenant-scoped foreign key and row level security
// need RunSQL (see the SQL file).
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0316_card_effects", "execution")
		.add_dependency("execution", "0315_trigger_locks")
		.atomic(true)
		.add_operation(Operation::CreateTable {
			name: "card_effects".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("card_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("position", FieldType::Integer).with_not_null(true),
				ColumnDefinition::new("effect", FieldType::Jsonb).with_not_null(true),
				ColumnDefinition::new("attempts", FieldType::Integer)
					.with_not_null(true)
					.with_default(Some("0".to_owned())),
				ColumnDefinition::new("failures", FieldType::Integer)
					.with_not_null(true)
					.with_default(Some("0".to_owned())),
				ColumnDefinition::new("last_error", FieldType::Text),
				ColumnDefinition::new("failed_at", FieldType::TimestampTz),
				// The DB default is set in the SQL file; the model has none.
				ColumnDefinition::new("created_at", FieldType::TimestampTz).with_not_null(true),
			],
			constraints: vec![],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0316_card_effects.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0316_card_effects.sql").into()),
		})
}
