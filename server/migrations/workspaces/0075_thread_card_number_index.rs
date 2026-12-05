// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0075_thread_card_number_index", "workspaces")
		.add_dependency("workspaces", "0074_conducted_threads")
		.database_only(true)
		.atomic(true)
		.add_operation(Operation::CreateIndex {
			table: "threads".into(),
			columns: vec!["tenant".into(), "node".into(), "card_number".into()],
			unique: true,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
}
