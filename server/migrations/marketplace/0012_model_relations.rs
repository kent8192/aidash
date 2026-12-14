// reinhardt-migration-source: 1
// Record existing PostgreSQL foreign keys in the ORM state without changing the database.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0012_model_relations", "marketplace")
		.add_dependency("marketplace", "0011_tenant_owned_row_level_security")
		.atomic(true)
		.state_only(true)
		.add_operation(Operation::AddConstraintDefinition {
			table: "marketplace_revisions".into(),
			constraint: Constraint::ForeignKey {
				name: "marketplace_revisions_installation_fkey".into(),
				columns: vec!["tenant".into(), "installation".into()],
				referenced_table: "marketplace_installations".into(),
				referenced_columns: vec!["tenant".into(), "key".into()],
				on_delete: ForeignKeyAction::NoAction,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
}
