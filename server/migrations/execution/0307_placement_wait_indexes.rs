// reinhardt-migration-source: 1
// Scheduling metadata lives with the admitted Run or prepared command. Both
// already enforce tenant RLS. No Space reference or new lock is required.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0307_placement_wait_indexes", "execution")
		.add_dependency("execution", "0302_egress_credential_relations")
		.database_only(true)
		.atomic(true)
		.add_operation(Operation::CreateNamedIndex {
			table: "task_executions".into(),
			name: "execution_placement_waiters".into(),
			columns: vec!["tenant".into(), "task_id".into(), "id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: Some("pending #> '{recovery,placement}' IS NOT NULL".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "core_operations".into(),
			name: "execution_prepared_placement_waiters".into(),
			columns: vec!["tenant".into(), "run_id".into(), "id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: Some(
				"state = 'prepared' AND result->'placement_wait' IS NOT NULL".into(),
			),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
}
