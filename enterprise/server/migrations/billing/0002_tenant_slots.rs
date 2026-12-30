// reinhardt-migration-source: 1
// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0002_tenant_slots", "billing")
		.add_dependency("billing", "0001_tenant_billing")
		.add_dependency("execution", "0001_tasks")
		.database_only(true)
		.atomic(true)
		// A PostgreSQL function and its grants have no Reinhardt schema operation.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0002_tenant_slots.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0002_tenant_slots.sql").into()),
		})
}
