// reinhardt-migration-source: 1
// ADR 0227 §1: promote Settle Wait to WaitingState::Settle { request_id, resume },
// add settle_requests.request_id, migrate in-flight settle_requests rows, and
// keep Stints open across Settle Wait so no spurious Task Layer transition fires.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0326_settle_wait_state", "execution")
		.add_dependency("execution", "0325_external_agent_profile_holds_state")
		.atomic(true)
		.add_operation(Operation::AddColumn {
			table: "settle_requests".into(),
			column: ColumnDefinition::new("request_id", FieldType::Uuid)
				.with_not_null(true)
				.with_default(Some("gen_random_uuid()".to_owned())),
			mysql_options: None,
		})
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0326_settle_wait_state.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0326_settle_wait_state.sql").into()),
		})
}
