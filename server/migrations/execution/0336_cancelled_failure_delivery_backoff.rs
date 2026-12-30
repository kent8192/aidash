// reinhardt-migration-source: 1
// #2268 (ADR 0227 §2, ADR 0228 §1.2, ADR 0257): align persisted SQL wake
// classification with `derive_scheduling`, `wake_schedule`, and
// `claim_failure_delivery` so cancelled `FailureDelivery` retries with a saved
// `last_delivery_error` wait for `wake_at` instead of spinning as `immediate`,
// and malformed cancelled rows classify as `repair`.
// Raw SQL handles DDL Reinhardt cannot express: replacing the PL/pgSQL wake
// helper function and backfilling affected `task_executions` rows under
// Deployment Scope.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0336_cancelled_failure_delivery_backoff", "execution")
		.add_dependency("execution", "0335_journal_maintenance")
		.atomic(true)
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0336_cancelled_failure_delivery_backoff.sql").into(),
			reverse_sql: Some(
				include_str!("sql/backward/0336_cancelled_failure_delivery_backoff.sql").into(),
			),
		})
}
