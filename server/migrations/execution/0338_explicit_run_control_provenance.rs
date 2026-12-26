// reinhardt-migration-source: 1
// ADR 0226 §3: strip implicit control_source = 'system' and silent
// control_revision increments from aidash_run_control_provenance(), keeping the
// trigger strictly as an invariant guard (monotonic control_revision and
// explicit provenance on every control change).
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0338_explicit_run_control_provenance", "execution")
		.add_dependency("execution", "0337_pod_heartbeats")
		.atomic(true)
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0338_explicit_run_control_provenance.sql").into(),
			reverse_sql: Some(
				include_str!("sql/backward/0338_explicit_run_control_provenance.sql").into(),
			),
		})
}
