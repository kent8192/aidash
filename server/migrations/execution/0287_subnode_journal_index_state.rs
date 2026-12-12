// reinhardt-migration-source: 1
// The Journal's partial indexes support lookup paths independently of the ORM
// model. Keep the physical indexes when reconstructing logical model state.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0287_subnode_journal_index_state", "execution")
		.add_dependency("execution", "0286_merge_collaboration_execution_heads")
		.state_only(true)
		.add_operation(Operation::DropNamedIndex {
			table: "subnode_journal_items".into(),
			name: "subnode_journal_items_child_task".into(),
			columns: vec!["child_task".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: Some("child_task IS NOT NULL".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::DropNamedIndex {
			table: "subnode_journal_participants".into(),
			name: "subnode_journal_participants_member_task".into(),
			columns: vec!["member_task".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: Some("member_task IS NOT NULL".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
}
