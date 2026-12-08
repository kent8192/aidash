// reinhardt-migration-source: 1
// An ended Task Layer whose checkpoint was lost is saved again from its volume
// (#1402): `retake_attempts` counts the failed attempts and `retake_at` is the
// earliest next one. After the last failure `unsaved_at` marks the Layer as
// "could not be saved", and its volume stays until a person discards it;
// `discarded_at` and `discarded_by` then record who did.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	let column = |name: &str, field: FieldType| Operation::AddColumn {
		table: "execution_task_layers".into(),
		column: ColumnDefinition::new(name, field),
		mysql_options: None,
	};
	Migration::new("0248_task_layer_unsaved", "execution")
		.add_dependency("execution", "0247_invocation_unrecorded_state")
		.atomic(true)
		.add_operation(column("retake_attempts", FieldType::BigInteger))
		.add_operation(column("retake_at", FieldType::TimestampTz))
		.add_operation(column("unsaved_at", FieldType::TimestampTz))
		.add_operation(column("discarded_at", FieldType::TimestampTz))
		.add_operation(column("discarded_by", FieldType::Text))
}
