// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0077_nested_threads", "workspaces")
        .add_dependency("workspaces", "0076_thread_topology")
        // Retire legacy targets before a trigger depends on deleted_at.
        .add_dependency("registry", "0099_thread_target_kinds")
        .atomic(true)
        .add_operation(Operation::AddColumn {
            table: "threads".into(),
            column: ColumnDefinition::new("card_thread_id", FieldType::Uuid),
            mysql_options: None,
        })
        .add_operation(Operation::AlterColumn {
            table: "threads".into(),
            column: "card_number".into(),
            old_definition: Some(ColumnDefinition::new("card_number", FieldType::BigInteger).with_not_null(true).with_default(Some("0".into()))),
            new_definition: ColumnDefinition::new("card_number", FieldType::BigInteger),
            mysql_options: None,
        })
        .add_operation(Operation::CreateIndex {
            table:"threads".into(),columns:vec!["card_thread_id".into()],unique:false,index_type:Some(IndexType::BTree),
            where_clause:None,concurrently:false,expressions:None,mysql_options:None,operator_class:None,
        })
        .add_operation(Operation::AddConstraintDefinition {
            table:"threads".into(),
            constraint:Constraint::ForeignKey{name:"threads_card_fkey".into(),columns:vec!["tenant".into(),"card_thread_id".into()],referenced_table:"threads".into(),
                referenced_columns:vec!["tenant".into(),"id".into()],on_delete:ForeignKeyAction::Cascade,on_update:ForeignKeyAction::NoAction,deferrable:None},
        })
        .add_operation(Operation::RunSQL {
            sql:include_str!("sql/forward/0077_existing_card_links.sql").into(),
            reverse_sql:Some("".into()),
        })
        // Reinhardt has no PostgreSQL trigger operation.
        .add_operation(Operation::RunSQL {
            sql: include_str!("sql/forward/0077_nested_threads.sql").into(),
            reverse_sql: Some(include_str!("sql/backward/0077_nested_threads.sql").into()),
        })
}
