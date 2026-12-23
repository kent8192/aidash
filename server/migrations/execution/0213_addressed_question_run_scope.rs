// reinhardt-migration-source: 1
// A question addressed to a person may be published on the asking Run's Card.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0213_addressed_question_run_scope", "execution")
        .add_dependency("execution", "0212_conducted_members_state")
        .atomic(true)
        .database_only(true)
        .add_operation(Operation::DropConstraintDefinition {
            table: "human_requests".into(),
            constraint: Constraint::ForeignKey {
                name: "human_requests_run_thread".into(),
                columns: vec!["tenant".into(), "run_id".into(), "thread_id".into()],
                referenced_table: "task_executions".into(),
                referenced_columns: vec!["tenant".into(), "id".into(), "thread_id".into()],
                on_delete: ForeignKeyAction::Cascade,
                on_update: ForeignKeyAction::NoAction,
                deferrable: None,
            },
        })
        // A foreign key cannot express a conditional relationship through the Run's Thread.
        .add_operation(Operation::RunSQL {
            sql: include_str!("sql/forward/0213_addressed_question_run_scope.sql").into(),
            reverse_sql: Some(include_str!("sql/backward/0213_addressed_question_run_scope.sql").into()),
        })
}
