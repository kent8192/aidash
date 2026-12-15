// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0256_subnode_journal", "execution")
		.add_dependency("execution", "0253_inference_attempt_throttle")
		.atomic(true)
		.add_operation(Operation::CreateTable {
			name: "subnode_journal_events".into(),
			columns: vec![
				ColumnDefinition::new("subnode", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("node", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("card", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("management_subnode", FieldType::Uuid),
				ColumnDefinition::new("sequence", FieldType::BigInteger).with_not_null(true),
				ColumnDefinition::new("dedup_key", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("event", FieldType::Jsonb).with_not_null(true),
			],
			constraints: vec![
				Constraint::PrimaryKey {
					name: "subnode_journal_events_pk".into(),
					columns: vec!["subnode".into(), "sequence".into()],
				},
				Constraint::Unique {
					name: "subnode_journal_events_dedup".into(),
					columns: vec!["subnode".into(), "dedup_key".into()],
				},
				Constraint::ForeignKey {
					name: "subnode_journal_events_thread_fk".into(),
					columns: vec!["tenant".into(), "subnode".into()],
					referenced_table: "threads".into(),
					referenced_columns: vec!["tenant".into(), "id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateTable {
			name: "subnode_journal_items".into(),
			columns: vec![
				ColumnDefinition::new("subnode", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("node", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("card", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("child_task", FieldType::Uuid),
				ColumnDefinition::new("participant", FieldType::Text),
				ColumnDefinition::new("queue", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("item", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("status", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("record", FieldType::Jsonb).with_not_null(true),
			],
			constraints: vec![
				Constraint::PrimaryKey {
					name: "subnode_journal_items_pk".into(),
					columns: vec!["subnode".into(), "queue".into(), "item".into()],
				},
				Constraint::ForeignKey {
					name: "subnode_journal_items_thread_fk".into(),
					columns: vec!["tenant".into(), "subnode".into()],
					referenced_table: "threads".into(),
					referenced_columns: vec!["tenant".into(), "id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateTable {
			name: "subnode_journal_participants".into(),
			columns: vec![
				ColumnDefinition::new("subnode", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("node", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("card", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("member_task", FieldType::Uuid),
				ColumnDefinition::new("participant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("record", FieldType::Jsonb).with_not_null(true),
			],
			constraints: vec![
				Constraint::PrimaryKey {
					name: "subnode_journal_participants_pk".into(),
					columns: vec!["subnode".into(), "participant".into()],
				},
				Constraint::ForeignKey {
					name: "subnode_journal_participants_thread_fk".into(),
					columns: vec!["tenant".into(), "subnode".into()],
					referenced_table: "threads".into(),
					referenced_columns: vec!["tenant".into(), "id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::AddColumn {
			table: "messages".into(),
			column: ColumnDefinition::new("causing_event", FieldType::BigInteger),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "messages".into(),
			column: ColumnDefinition::new("dedup_key", FieldType::Text),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "messages".into(),
			column: ColumnDefinition::new("trace_id", FieldType::Uuid),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "inference_usage".into(),
			column: ColumnDefinition::new("subnode_cost", FieldType::Jsonb),
			mysql_options: None,
		})
		.add_operation(Operation::CreateNamedIndex {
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
		.add_operation(Operation::CreateNamedIndex {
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
		// PostgreSQL forced row-level policies require DDL.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0256_subnode_journal.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0256_subnode_journal.sql").into()),
		})
}
