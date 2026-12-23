// reinhardt-migration-source: 1
// A call whose Run ended or moved on before its outcome was recorded ends UNRECORDED
// (#1195). The historical CHECK is database-only; 0247 tracks the typed ModelEnum.
use reinhardt::db::migrations::prelude::*;
pub(super) fn migration() -> Migration {
	Migration::new("0250_invocation_unrecorded", "execution")
		.add_dependency("execution", "0249_task_capacity_waits")
		.atomic(true)
		.database_only(true)
		.add_operation(Operation::DropConstraintDefinition {
			table: "invocations".into(),
			constraint: Constraint::Check {
				name: "invocations_status_check".into(),
				expression: "(status = ANY (ARRAY['STARTED'::text, 'COMPLETED'::text, 'UNCERTAIN'::text, 'REFUSED'::text]))".into(),
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "invocations".into(),
			constraint: Constraint::Check {
				name: "invocations_status_check".into(),
				expression: "(status = ANY (ARRAY['STARTED'::text, 'COMPLETED'::text, 'UNCERTAIN'::text, 'REFUSED'::text, 'UNRECORDED'::text]))".into(),
			},
		})
		// A data backfill across Tenants: the typed migration API has no row update,
		// and the rows are behind row-level security that only the deployment scope lifts.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0250_invocation_unrecorded.sql").into(),
			reverse_sql: Some(
				include_str!("sql/backward/0250_invocation_unrecorded.sql").into(),
			),
		})
}
