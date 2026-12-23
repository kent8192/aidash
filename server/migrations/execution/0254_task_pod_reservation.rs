// reinhardt-migration-source: 1
// A Task Pod's requests start small and follow what the Pod uses, while its
// capacity stays the ceiling (#1503). The Scratch Space budget counts the
// starting requests, so each row keeps them along with the requests its Runner
// last reported, and the placement state the churn rules read: when the Pod
// first reported Ready, the backoff between consecutive placements, the
// earliest next placement, and when the Runner confirmed an old Pod gone. A
// Pod placed before this migration used its limits as requests. NULL preserves
// that accounting until it is replaced.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0254_task_pod_reservation", "execution")
		.add_dependency("execution", "0253_inference_attempt_throttle")
		.atomic(true)
		.add_operation(Operation::AddColumn {
			table: "execution_task_pods".into(),
			column: ColumnDefinition::new("start_cpu_millis", FieldType::Integer)
				.with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_task_pods".into(),
			column: ColumnDefinition::new("start_memory_bytes", FieldType::BigInteger)
				.with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_task_pods".into(),
			column: ColumnDefinition::new("floor_cpu_millis", FieldType::Integer)
				.with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_task_pods".into(),
			column: ColumnDefinition::new("floor_memory_bytes", FieldType::BigInteger)
				.with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_task_pods".into(),
			column: ColumnDefinition::new("reservation_cpu_millis", FieldType::Integer)
				.with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_task_pods".into(),
			column: ColumnDefinition::new("reservation_memory_bytes", FieldType::BigInteger)
				.with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_task_pods".into(),
			column: ColumnDefinition::new("ready_since", FieldType::TimestampTz)
				.with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_task_pods".into(),
			column: ColumnDefinition::new("placement_backoff_ms", FieldType::BigInteger)
				.with_not_null(true)
				.with_default(Some("0".into())),
			mysql_options: None,
		})
		// Use zero to backfill legacy rows. New placements supply their own
		// backoff, as declared by the model.
		.add_operation(Operation::AlterColumn {
			table: "execution_task_pods".into(),
			column: "placement_backoff_ms".into(),
			old_definition: Some(
				ColumnDefinition::new("placement_backoff_ms", FieldType::BigInteger)
					.with_not_null(true)
					.with_default(Some("0".into())),
			),
			new_definition: ColumnDefinition::new("placement_backoff_ms", FieldType::BigInteger)
				.with_not_null(true),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_task_pods".into(),
			column: ColumnDefinition::new("next_placement_at", FieldType::TimestampTz)
				.with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_task_pods".into(),
			column: ColumnDefinition::new("gone_at", FieldType::TimestampTz).with_not_null(false),
			mysql_options: None,
		})
}
