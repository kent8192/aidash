// reinhardt-migration-source: 1
// Actual usage replaces token reservations (#1210). The physical migration drops
// the reservation columns and adds the database-only `used_tokens` check; 0241
// records the matching ORM state. The check belongs to the database alone, so
// `makemigrations` must not replay it as model state (see 0185/0186).
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0240_generation_actual_usage", "execution")
		.add_dependency("execution", "0239_completion_attachment_limits")
		.database_only(true)
		.add_operation(Operation::DropConstraintDefinition {
			table: "generation_budgets".into(),
			constraint: Constraint::Check {
				name: "generation_budgets_token_limit_check".into(),
				expression: "(token_limit > 0)".into(),
			},
		})
		.add_operation(Operation::DropConstraintDefinition {
			table: "generation_budgets".into(),
			constraint: Constraint::Check {
				name: "generation_budgets_check".into(),
				expression: "((used_tokens >= 0) AND (used_tokens <= token_limit))".into(),
			},
		})
		.add_operation(Operation::DropColumn {
			table: "generation_budgets".into(),
			column: "token_limit".into(),
			old_definition: Some(
				ColumnDefinition::new("token_limit", FieldType::BigInteger).with_not_null(true),
			),
		})
		.add_operation(Operation::DropConstraintDefinition {
			table: "generation_requests".into(),
			constraint: Constraint::Check {
				name: "generation_requests_token_limit_check".into(),
				expression: "(token_limit > 0)".into(),
			},
		})
		.add_operation(Operation::DropColumn {
			table: "generation_requests".into(),
			column: "token_limit".into(),
			old_definition: Some(
				ColumnDefinition::new("token_limit", FieldType::BigInteger).with_not_null(true),
			),
		})
		.add_operation(Operation::DropConstraintDefinition {
			table: "generation_policies".into(),
			constraint: Constraint::Check {
				name: "generation_policies_allocated_tokens_check".into(),
				expression: "(allocated_tokens >= 0)".into(),
			},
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
		.add_operation(Operation::DropConstraintDefinition {
			table: "generation_embedding_usage".into(),
			constraint: Constraint::Check {
				name: "generation_embedding_usage_reserved_tokens_check".into(),
				expression: "(reserved_tokens > 0)".into(),
			},
		})
		.add_operation(Operation::DropColumn {
			table: "generation_embedding_usage".into(),
			column: "reserved_tokens".into(),
			old_definition: Some(
				ColumnDefinition::new("reserved_tokens", FieldType::BigInteger).with_not_null(true),
			),
		})
		.add_operation(Operation::DropConstraintDefinition {
			table: "generation_remote_usage".into(),
			constraint: Constraint::Check {
				name: "generation_remote_usage_reserved_tokens_check".into(),
				expression: "(reserved_tokens >= 0)".into(),
			},
		})
		.add_operation(Operation::DropColumn {
			table: "generation_remote_usage".into(),
			column: "reserved_tokens".into(),
			old_definition: Some(
				ColumnDefinition::new("reserved_tokens", FieldType::BigInteger).with_not_null(true),
			),
		})
		.add_operation(Operation::DropConstraintDefinition {
			table: "generation_usage".into(),
			constraint: Constraint::Check {
				name: "generation_usage_reserved_tokens_check".into(),
				expression: "(reserved_tokens > 0)".into(),
			},
		})
		.add_operation(Operation::DropColumn {
			table: "generation_usage".into(),
			column: "reserved_tokens".into(),
			old_definition: Some(
				ColumnDefinition::new("reserved_tokens", FieldType::BigInteger).with_not_null(true),
			),
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "generation_budgets".into(),
			constraint: Constraint::Check {
				name: "generation_budgets_used_tokens_check".into(),
				expression: "(used_tokens >= 0)".into(),
			},
		})
		.atomic(true)
}
