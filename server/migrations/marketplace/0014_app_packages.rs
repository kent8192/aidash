// reinhardt-migration-source: 1
// The files of published app versions (#1658 decision 35). Browsing the
// Marketplace reads whole Listings, so a package's files stay beside them and
// are read only when a Tenant takes the version in. Like marketplace_versions,
// the table belongs to the Deployment; key is marketplace_versions.key, and a
// row is written once.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0014_app_packages", "marketplace")
		.add_dependency("marketplace", "0013_merge_topology_and_model_relations")
		.database_only(true)
		.atomic(true)
		.add_operation(Operation::CreateTable {
			name: "marketplace_app_packages".into(),
			columns: vec![
				ColumnDefinition::new("key", FieldType::Text)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("files", FieldType::Jsonb).with_not_null(true),
			],
			constraints: vec![],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
}
