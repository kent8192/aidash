// reinhardt-migration-source: 1
// #1847: the right to change a Card's team state gets its own row, so Card
// writers wait for each other there instead of refusing on the Card's Thread
// row (ADR 0222). The tenant-scoped foreign key and row level security need
// RunSQL (see the SQL file).
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0313_card_heads", "execution")
		.add_dependency("execution", "0312_run_inbox_heads")
		.atomic(true)
		.add_operation(Operation::CreateTable {
			name: "card_heads".into(),
			columns: vec![
				ColumnDefinition::new("card_id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
			],
			constraints: vec![],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0313_card_heads.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0313_card_heads.sql").into()),
		})
}
