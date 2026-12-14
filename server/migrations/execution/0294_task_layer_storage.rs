// reinhardt-migration-source: 1
// Adaptive Task Layer storage (#1578, ADR 0210): record each Layer's storage
// ceiling, restore target, adaptive runtime state, physical pool identity,
// pending expansion increment (`NULL` when none is in flight), and per-queue
// Participant usage history. Existing rows keep `NULL` until application
// startup pins their ceiling from Deployment policy.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0294_task_layer_storage", "execution")
		.add_dependency("execution", "0293_egress_attachment_deadline")
		.atomic(true)
		.add_operation(Operation::AddColumn {
			table: "execution_task_layers".into(),
			column: ColumnDefinition::new("storage_ceiling_bytes", FieldType::BigInteger)
				.with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_task_layers".into(),
			column: ColumnDefinition::new("restore_bytes", FieldType::BigInteger)
				.with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_task_layers".into(),
			column: ColumnDefinition::new("storage_state", FieldType::Jsonb).with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_task_layers".into(),
			column: ColumnDefinition::new("storage_pool", FieldType::Text).with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_task_layers".into(),
			column: ColumnDefinition::new("pending_bytes", FieldType::BigInteger)
				.with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_task_layers".into(),
			column: ColumnDefinition::new("storage_history", FieldType::Jsonb).with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_task_layers".into(),
			column: ColumnDefinition::new("history_key", FieldType::Text).with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::CreateIndex {
			table: "execution_task_layers".into(),
			columns: vec!["history_key".into()],
			unique: false,
			index_type: None,
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateIndex {
			table: "execution_task_layers".into(),
			columns: vec!["storage_pool".into()],
			unique: false,
			index_type: None,
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
}
