// reinhardt-migration-source: 1
// Execution placement is database-maintained so imports, work queues and ORM
// writers all retain the same keys. Work outside a Card has no card_id.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0274_execution_cell_keys", "execution")
		.add_dependency("execution", "0253_inference_attempt_throttle")
		.add_dependency("workspaces", "0095_drop_unreadable_topologies")
		.database_only(true)
		.atomic(true)
		.add_operation(Operation::AddColumn {
			table: "tasks".into(),
			column: ColumnDefinition::new("card_id", FieldType::Uuid),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "tasks".into(),
			column: ColumnDefinition::new("node", FieldType::Text),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "task_executions".into(),
			column: ColumnDefinition::new("card_id", FieldType::Uuid),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "generation_requests".into(),
			column: ColumnDefinition::new("card_id", FieldType::Uuid),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "events".into(),
			column: ColumnDefinition::new("card_id", FieldType::Uuid),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "model_calls".into(),
			column: ColumnDefinition::new("card_id", FieldType::Uuid),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "stints".into(),
			column: ColumnDefinition::new("card_id", FieldType::Uuid),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "run_inputs".into(),
			column: ColumnDefinition::new("card_id", FieldType::Uuid),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "run_inputs".into(),
			column: ColumnDefinition::new("node", FieldType::Text),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "run_context_events".into(),
			column: ColumnDefinition::new("card_id", FieldType::Uuid),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "run_context_events".into(),
			column: ColumnDefinition::new("node", FieldType::Text),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "run_task_snapshots".into(),
			column: ColumnDefinition::new("card_id", FieldType::Uuid),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "run_task_snapshots".into(),
			column: ColumnDefinition::new("node", FieldType::Text),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "inference_progress".into(),
			column: ColumnDefinition::new("card_id", FieldType::Uuid),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "inference_progress".into(),
			column: ColumnDefinition::new("node", FieldType::Text),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "run_activations".into(),
			column: ColumnDefinition::new("card_id", FieldType::Uuid),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "run_activations".into(),
			column: ColumnDefinition::new("node", FieldType::Text),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "invocations".into(),
			column: ColumnDefinition::new("card_id", FieldType::Uuid),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "invocations".into(),
			column: ColumnDefinition::new("node", FieldType::Text),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "human_requests".into(),
			column: ColumnDefinition::new("card_id", FieldType::Uuid),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "human_requests".into(),
			column: ColumnDefinition::new("node", FieldType::Text),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "decision_evidence".into(),
			column: ColumnDefinition::new("card_id", FieldType::Uuid),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "decision_evidence".into(),
			column: ColumnDefinition::new("node", FieldType::Text),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "decision_attempts".into(),
			column: ColumnDefinition::new("card_id", FieldType::Uuid),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "generation_usage".into(),
			column: ColumnDefinition::new("card_id", FieldType::Uuid),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "generation_usage".into(),
			column: ColumnDefinition::new("node", FieldType::Text),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "core_runs".into(),
			column: ColumnDefinition::new("card_id", FieldType::Uuid),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "core_runs".into(),
			column: ColumnDefinition::new("node", FieldType::Text),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "egress_requests".into(),
			column: ColumnDefinition::new("card_id", FieldType::Uuid),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "egress_requests".into(),
			column: ColumnDefinition::new("node", FieldType::Text),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "egress_run_revocations".into(),
			column: ColumnDefinition::new("card_id", FieldType::Uuid),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "egress_run_revocations".into(),
			column: ColumnDefinition::new("node", FieldType::Text),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "subnode_operation_receipts".into(),
			column: ColumnDefinition::new("card_id", FieldType::Uuid),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "subnode_operation_receipts".into(),
			column: ColumnDefinition::new("node", FieldType::Text),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "context_compaction_attempts".into(),
			column: ColumnDefinition::new("card_id", FieldType::Uuid),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "context_compaction_attempts".into(),
			column: ColumnDefinition::new("node", FieldType::Text),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "inference_attempts".into(),
			column: ColumnDefinition::new("card_id", FieldType::Uuid),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "inference_attempts".into(),
			column: ColumnDefinition::new("node", FieldType::Text),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "inference_usage".into(),
			column: ColumnDefinition::new("card_id", FieldType::Uuid),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "inference_usage".into(),
			column: ColumnDefinition::new("node", FieldType::Text),
			mysql_options: None,
		})
		// PostgreSQL row types, USING expressions and row triggers have no
		// Reinhardt operation. USING backfills without firing business UPDATE
		// triggers on historical executions (including activation and billing).
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0274_execution_cell_keys.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0274_execution_cell_keys.sql").into()),
		})
}
