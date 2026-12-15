// reinhardt-migration-source: 1
// Every Tenant-owned table references its Tenant root (#263); the External
// Agent history table (#1321) was created without that key.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0247_external_agent_exchange_tenant", "execution")
		.add_dependency("execution", "0246_model_relations")
		.database_only(true)
		.atomic(true)
		.add_operation(Operation::AddConstraintDefinition {
			table: "external_agent_exchanges".to_owned(),
			constraint: Constraint::ForeignKey {
				name: "external_agent_exchanges_tenant_fkey".into(),
				columns: vec!["tenant".into()],
				referenced_table: "tenants".into(),
				referenced_columns: vec!["name".into()],
				on_delete: ForeignKeyAction::NoAction,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
}
