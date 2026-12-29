// reinhardt-migration-source: 1
// Like 0183, these lookup indexes are physical only. The worker reads a
// single ledger by Run ID. Task producer lookups do not always know a Thread.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0207_read_recheck_indexes", "identity")
		.add_dependency("identity", "0206_node_name_row_lock")
		.database_only(true)
		.atomic(true)
		.add_operation(Operation::CreateNamedIndex {
			table: "authorization_run_inputs".into(),
			name: "authorization_run_inputs_run_idx".into(),
			columns: vec!["run_id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "authorization_run_outputs".into(),
			name: "authorization_run_outputs_resource_idx".into(),
			columns: vec!["resource_id".into(), "resource_kind".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "authorization_remote_outputs".into(),
			name: "authorization_remote_outputs_resource_idx".into(),
			columns: vec!["resource_id".into(), "resource_kind".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
}
