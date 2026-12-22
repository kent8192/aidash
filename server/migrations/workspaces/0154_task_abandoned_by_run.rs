// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0154_task_abandoned_by_run", "workspaces")
		.add_dependency("workspaces", "0153_merge_heartbeats_and_app_data")
		.atomic(true)
		.add_operation(Operation::AddColumn {
			table: "tasks".into(),
			column: ColumnDefinition::new("abandoned_by_run_id", FieldType::Uuid),
			mysql_options: None,
		})
		.add_operation(Operation::CreateIndex {
			table: "tasks".into(),
			columns: vec!["abandoned_by_run_id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: Some("abandoned_by_run_id IS NOT NULL".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
}
