// reinhardt-migration-source: 1
// Model state of 0207: the reservation columns leave the ORM snapshots. The
// `generation_budgets_used_tokens_check` constraint stays database-only, so it
// is deliberately absent here and `makemigrations` detects no drift.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0241_generation_actual_usage_state", "execution")
		.add_dependency("execution", "0240_generation_actual_usage")
		.atomic(true)
		.state_only(true)
		.add_operation(Operation::DropColumn {
			table: "generation_budgets".into(),
			column: "token_limit".into(),
			old_definition: Some(
				ColumnDefinition::new("token_limit", FieldType::BigInteger).with_not_null(true),
			),
		})
		.add_operation(Operation::DropColumn {
			table: "generation_requests".into(),
			column: "token_limit".into(),
			old_definition: Some(
				ColumnDefinition::new("token_limit", FieldType::BigInteger).with_not_null(true),
			),
		})
		.add_operation(Operation::DropColumn {
			table: "generation_policies".into(),
			column: "allocated_tokens".into(),
			old_definition: Some(
				ColumnDefinition::new("allocated_tokens", FieldType::BigInteger)
					.with_not_null(true)
					.with_default(Some("0".into())),
			),
		})
		.add_operation(Operation::DropColumn {
			table: "generation_embedding_usage".into(),
			column: "reserved_tokens".into(),
			old_definition: Some(
				ColumnDefinition::new("reserved_tokens", FieldType::BigInteger).with_not_null(true),
			),
		})
		.add_operation(Operation::DropColumn {
			table: "generation_remote_usage".into(),
			column: "reserved_tokens".into(),
			old_definition: Some(
				ColumnDefinition::new("reserved_tokens", FieldType::BigInteger).with_not_null(true),
			),
		})
		.add_operation(Operation::DropColumn {
			table: "generation_usage".into(),
			column: "reserved_tokens".into(),
			old_definition: Some(
				ColumnDefinition::new("reserved_tokens", FieldType::BigInteger).with_not_null(true),
			),
		})
}
