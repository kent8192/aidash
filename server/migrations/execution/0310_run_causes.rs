// reinhardt-migration-source: 1
// #1848: a Run records why it waits, why it last tried again and why it
// ended, in place of one `error` text that held whichever came last. A Run
// that is paused or ended keeps its text as its wait or its end, so a resumed
// Deployment still finds the Runs a Budget, a deletion or an identity check
// paused. The Stint trigger read the dropped column; its function body needs
// RunSQL.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0310_run_causes", "execution")
		.add_dependency("execution", "0309_merge_placement_and_cache")
		.atomic(true)
		.add_operation(Operation::AddColumn {
			table: "task_executions".into(),
			column: ColumnDefinition::new("causes", FieldType::Jsonb)
				.with_not_null(true)
				.with_default(Some("'{}'".into())),
			mysql_options: None,
		})
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0310_run_causes_stints.sql").into(),
			reverse_sql: Some(include_str!("sql/forward/0154_worker_stints.sql").into()),
		})
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0310_run_causes_backfill.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0310_run_causes_backfill.sql").into()),
		})
		// `null` is valid JSON; the Run's causes must decode as an object.
		// The model cannot declare a check, so it is RunSQL like the other
		// execution checks and stays out of the model state.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0310_run_causes_check.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0310_run_causes_check.sql").into()),
		})
		.add_operation(Operation::DropColumn {
			table: "task_executions".into(),
			column: "error".into(),
			old_definition: Some(ColumnDefinition::new("error", FieldType::Text)),
		})
		// Dropping `error` drops the partial index of Runs paused for an
		// identity check, which matched on its text. The index comes back on
		// the wait's kind; reversing it drops this one, and the backfill's
		// reverse restores the old one once `error` is back. A partial index
		// needs RunSQL.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0310_run_causes_index.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0310_run_causes_index.sql").into()),
		})
}
