// reinhardt-migration-source: 1
// Add the `app` Registry kind and extend descriptor validation to allow
// `core.apps@1` Configurator tools (#1658).
// PostgreSQL NOT VALID checks and function bodies require SQL DDL.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0140_app_kind_and_tools", "registry")
		.add_dependency("registry", "0139_script_tools_state")
		.database_only(true)
		.atomic(true)
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0140_app_kind_and_tools.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0140_app_kind_and_tools.sql").into()),
		})
}
