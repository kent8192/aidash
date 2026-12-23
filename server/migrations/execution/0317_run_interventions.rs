// reinhardt-migration-source: 1
// ADR 0227. Run-owned history and independent Card Writer handoffs.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0317_run_interventions", "execution")
		.add_dependency("execution", "0316_card_effects")
		.atomic(true)
		.add_operation(Operation::CreateTable {
			name: "run_interventions".into(),
			columns: vec![
				ColumnDefinition::new("intervention_id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("run_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("generation", FieldType::BigInteger).with_not_null(true),
				ColumnDefinition::new("state", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("kind", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("origin", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("protection", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("resolvers", FieldType::Jsonb).with_not_null(true),
				ColumnDefinition::new("detail", FieldType::Text).with_not_null(true),
			],
			constraints: vec![],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateTable {
			name: "card_intervention_requests".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("run_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("intervention_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("generation", FieldType::BigInteger).with_not_null(true),
				ColumnDefinition::new("change_kind", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("card_id", FieldType::Uuid),
				ColumnDefinition::new("obsolete", FieldType::Boolean).with_not_null(true),
				ColumnDefinition::new("delivered_to", FieldType::Uuid),
			],
			constraints: vec![],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0317_run_interventions.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0317_run_interventions.sql").into()),
		})
}
