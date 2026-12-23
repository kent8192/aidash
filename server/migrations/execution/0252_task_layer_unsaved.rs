// reinhardt-migration-source: 1
// An ended Task Layer whose checkpoint was lost is saved again from its volume
// (#1402): `retake_attempts` counts the failed attempts and `retake_at` is the
// earliest next one. After the last failure `unsaved_at` marks the Layer as
// "could not be saved", and its volume stays until a person discards it;
// `discarded_at` and `discarded_by` then record who did.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0252_task_layer_unsaved", "execution")
		.add_dependency("execution", "0251_invocation_unrecorded_state")
		.atomic(true)
		.add_operation(Operation::AddColumn {
			table: "execution_task_layers".into(),
			column: ColumnDefinition::new("retake_attempts", FieldType::BigInteger),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_task_layers".into(),
			column: ColumnDefinition::new("retake_at", FieldType::TimestampTz),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_task_layers".into(),
			column: ColumnDefinition::new("unsaved_at", FieldType::TimestampTz),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_task_layers".into(),
			column: ColumnDefinition::new("discarded_at", FieldType::TimestampTz),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_task_layers".into(),
			column: ColumnDefinition::new("discarded_by", FieldType::Text),
			mysql_options: None,
		})
}
