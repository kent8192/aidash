// reinhardt-migration-source: 1
// Keep why preservation of a missing Task Layer volume is blocked, so the
// Scratch Space page and capacity waits can say so (#1710).
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0299_task_layer_preservation_blocked", "execution")
		.add_dependency("execution", "0298_merge_topology_and_model_relations")
		.atomic(true)
		.add_operation(Operation::AddColumn {
			table: "execution_task_layers".into(),
			column: ColumnDefinition::new("preservation_blocked", FieldType::Text)
				.with_not_null(false),
			mysql_options: None,
		})
}
