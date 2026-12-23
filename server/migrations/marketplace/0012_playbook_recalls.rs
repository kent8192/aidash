// reinhardt-migration-source: 1
// Deployment-owned, append-only Playbook Recalls (#1499, contract section 8).
// A Recall stops one exact version of a Listing for every Tenant; no row is
// ever deleted. Like `marketplace_plugin_recalls`, the table belongs to the
// Deployment and carries no Tenant, so no row-level policy applies.
// package_id stores marketplace_versions.key, since a package slug is only
// unique for its repository and owner.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0012_playbook_recalls", "marketplace")
		.add_dependency("marketplace", "0011_tenant_owned_row_level_security")
		.database_only(true)
		.atomic(true)
		.add_operation(Operation::CreateTable {
			name: "marketplace_playbook_recalls".into(),
			columns: vec![
				ColumnDefinition::new("package_id", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("version", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("reason", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("recalled_by", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("recalled_at", FieldType::TimestampTz).with_not_null(true),
			],
			constraints: vec![],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "marketplace_playbook_recalls".into(),
			constraint: Constraint::PrimaryKey {
				name: "marketplace_playbook_recalls_pkey".into(),
				columns: vec!["package_id".into(), "version".into()],
			},
		})
}
