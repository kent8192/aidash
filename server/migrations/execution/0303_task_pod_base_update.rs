// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0303_task_pod_base_update", "execution")
		.add_dependency("execution", "0302_egress_credential_relations")
		.atomic(true)
		.add_operation(Operation::AddColumn {
			table: "execution_task_pods".into(),
			column: ColumnDefinition::new("base_update", FieldType::Jsonb).with_not_null(false),
			mysql_options: None,
		})
}
