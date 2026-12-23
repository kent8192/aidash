// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0183_decision_count_guards", "identity")
		.add_dependency("identity", "0182_decision_counts")
		.database_only(true)
		.atomic(true)
		.add_operation(Operation::CreateNamedIndex {
			table: "authorization_decision_counts".into(),
			name: "decision_counts_tenant_cursor".into(),
			columns: vec!["tenant".into(), "sequence".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		// Reinhardt has no typed operation for forced PostgreSQL RLS or statement triggers.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0183_decision_count_guards.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0183_decision_count_guards.sql").into()),
		})
        // Match authorization_decisions' authority-only exemption without
        // changing the shared atomic_write_guard function for other tables.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0183_decision_count_trigger.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0183_decision_count_trigger.sql").into()),
		})
}
