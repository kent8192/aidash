// reinhardt-migration-source: 1
// Reinhardt has no temporary ON COMMIT buffer or PostgreSQL trigger function DDL.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0305_event_publication", "execution")
		.add_dependency("execution", "0302_egress_credential_relations")
		.add_dependency("execution", "0304_task_layer_copy_and_fold_state")
		.atomic(true)
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0305_event_publication.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0305_event_publication.sql").into()),
		})
}
