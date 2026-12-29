// reinhardt-migration-source: 1
// PostgreSQL SECURITY DEFINER functions and their ACLs have no typed migration operation.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0206_node_name_row_lock", "identity")
		.add_dependency("identity", "0205_declared_model_state")
		.database_only(true)
		.atomic(true)
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0206_node_name_row_lock.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0206_node_name_row_lock.sql").into()),
		})
}
