// reinhardt-migration-source: 1
// #2824: an `EnsurePod` command keeps the Runner refusal that only a person can
// end, so that a worker waiting for the first volume claim can read it.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0349_first_pod_refusals", "execution")
		.add_dependency("execution", "0348_drive_reads_by_run")
		.atomic(true)
		.add_operation(Operation::AddColumn {
			table: "execution_task_layer_commands".into(),
			column: ColumnDefinition::new("refusal", FieldType::Jsonb),
			mysql_options: None,
		})
}
