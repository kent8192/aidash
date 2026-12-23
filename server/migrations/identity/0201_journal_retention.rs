// reinhardt-migration-source: 1
// A Tenant's choice to archive Context Journals, and for how long (ADR 0243,
// #1972). Absent values read as disabled and 365 days.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0201_journal_retention", "identity")
		.add_dependency("identity", "0199_provider_credential_claims_state")
		.atomic(true)
		.add_operation(Operation::AddColumn {
			table: "tenant_execution_settings".into(),
			column: ColumnDefinition::new("journal_archive", FieldType::Text).with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "tenant_execution_settings".into(),
			column: ColumnDefinition::new("journal_archive_days", FieldType::Integer)
				.with_not_null(false),
			mysql_options: None,
		})
}
