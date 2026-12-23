// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0075_memory_documents", "knowledge")
		.add_dependency("knowledge", "0074_merge_topology_and_model_relations")
		.atomic(true)
		.database_only(true)
		.add_operation(Operation::CreateTable {
			name: "memory_documents".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("node", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("scope_kind", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("owner_kind", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("owner_id", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("home_node", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("thread_generation", FieldType::BigInteger).with_not_null(false),
				ColumnDefinition::new("virtual_path", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("doc_kind", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("title", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("body", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("categories", FieldType::Jsonb).with_not_null(false),
				ColumnDefinition::new("time_from", FieldType::TimestampTz).with_not_null(false),
				ColumnDefinition::new("time_through", FieldType::TimestampTz).with_not_null(false),
				ColumnDefinition::new("maturity", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("verification", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("revision", FieldType::BigInteger).with_not_null(true),
				ColumnDefinition::new("revoked", FieldType::Boolean).with_not_null(true),
				ColumnDefinition::new("metadata", FieldType::Jsonb).with_not_null(true),
				ColumnDefinition::new("created_at", FieldType::TimestampTz).with_not_null(true),
				ColumnDefinition::new("updated_at", FieldType::TimestampTz).with_not_null(true),
			],
			constraints: vec![
				Constraint::ForeignKey {
					name: "memory_documents_tenant_fkey".into(),
					columns: vec!["tenant".into()],
					referenced_table: "tenants".into(),
					referenced_columns: vec!["name".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "memory_documents_node_fkey".into(),
					columns: vec!["tenant".into(), "node".into()],
					referenced_table: "nodes".into(),
					referenced_columns: vec!["tenant".into(), "name".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Unique {
					name: "memory_documents_id_key".into(),
					columns: vec!["tenant".into(), "id".into()],
				},
				Constraint::Check {
					name: "memory_documents_scope_check".into(),
					expression: "(scope_kind = 'tenant' AND node IS NULL OR scope_kind = 'node' AND node IS NOT NULL OR scope_kind = 'personal' AND node IS NULL) AND (scope_kind = 'personal') = (owner_kind IS NOT NULL) AND (scope_kind = 'personal') = (owner_id IS NOT NULL) AND (owner_id IS NULL OR owner_id <> '') AND (owner_kind IS NULL OR owner_kind IN ('subject','duty','remote_participant')) AND (owner_kind IS NOT DISTINCT FROM 'duty') = (thread_generation IS NOT NULL) AND (owner_kind IS NOT DISTINCT FROM 'remote_participant') = (home_node IS NOT NULL) AND (home_node IS NULL OR home_node <> '')".into(),
				},
				Constraint::Check {
					name: "memory_documents_path_check".into(),
					expression: "octet_length(virtual_path) BETWEEN 1 AND 512 AND virtual_path !~ '(^|/)([.]{1,2})?(/|$)'".into(),
				},
				Constraint::Check {
					name: "memory_documents_kind_check".into(),
					expression: "doc_kind IN ('index','topic','episode') AND maturity IN ('episode','pattern','convention','candidate') AND verification IN ('unverified','recorded','supported','contradicted','verified')".into(),
				},
				Constraint::Check {
					name: "memory_documents_shape_check".into(),
					expression: "revision > 0 AND (time_from IS NULL OR time_through IS NULL OR time_from <= time_through) AND (categories IS NULL OR jsonb_typeof(categories) = 'array' AND categories <@ '[\"fact\",\"preference\",\"procedure\",\"failure\"]'::jsonb)".into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateTable {
			name: "memory_document_versions".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("document_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("revision", FieldType::BigInteger).with_not_null(true),
				ColumnDefinition::new("body", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("metadata", FieldType::Jsonb).with_not_null(true),
				ColumnDefinition::new("editor_kind", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("reason", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("idempotency_key", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("created_at", FieldType::TimestampTz).with_not_null(true),
			],
			constraints: vec![
				Constraint::ForeignKey {
					name: "memory_document_versions_tenant_fkey".into(),
					columns: vec!["tenant".into()],
					referenced_table: "tenants".into(),
					referenced_columns: vec!["name".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Unique {
					name: "memory_document_versions_revision_key".into(),
					columns: vec!["tenant".into(), "document_id".into(), "revision".into()],
				},
				Constraint::Unique {
					name: "memory_document_versions_idempotency_key_key".into(),
					columns: vec!["tenant".into(), "document_id".into(), "idempotency_key".into()],
				},
				Constraint::Check {
					name: "memory_document_versions_revision_check".into(),
					expression: "revision > 0 AND idempotency_key <> ''".into(),
				},
				Constraint::ForeignKey {
					name: "memory_document_versions_document_fkey".into(),
					columns: vec!["tenant".into(), "document_id".into()],
					referenced_table: "memory_documents".into(),
					referenced_columns: vec!["tenant".into(), "id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateTable {
			name: "memory_amendments".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("document_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("stable_section_id", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("exact_wording", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("applicability", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("author_subject", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("confirmed_by", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("confirmed_at", FieldType::TimestampTz).with_not_null(true),
				ColumnDefinition::new("superseded_by", FieldType::Uuid).with_not_null(false),
				ColumnDefinition::new("inherited_provenance", FieldType::Jsonb).with_not_null(true),
				ColumnDefinition::new("erased_at", FieldType::TimestampTz).with_not_null(false),
			],
			constraints: vec![
				Constraint::ForeignKey {
					name: "memory_amendments_tenant_fkey".into(),
					columns: vec!["tenant".into()],
					referenced_table: "tenants".into(),
					referenced_columns: vec!["name".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "memory_amendments_successor_fkey".into(),
					columns: vec!["tenant".into(), "document_id".into(), "superseded_by".into()],
					referenced_table: "memory_amendments".into(),
					referenced_columns: vec!["tenant".into(), "document_id".into(), "id".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Unique {
					name: "memory_amendments_id_key".into(),
					columns: vec!["tenant".into(), "document_id".into(), "id".into()],
				},
				Constraint::Check {
					name: "memory_amendments_confirmation_check".into(),
					expression: "stable_section_id <> '' AND author_subject <> '' AND confirmed_by <> '' AND (erased_at IS NOT NULL OR exact_wording <> '') AND jsonb_typeof(inherited_provenance) = 'array' AND superseded_by IS DISTINCT FROM id".into(),
				},
				Constraint::ForeignKey {
					name: "memory_amendments_document_fkey".into(),
					columns: vec!["tenant".into(), "document_id".into()],
					referenced_table: "memory_documents".into(),
					referenced_columns: vec!["tenant".into(), "id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateTable {
			name: "memory_sources".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("source_kind", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("source_key", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("source_revision", FieldType::BigInteger).with_not_null(true),
				ColumnDefinition::new("scope_kind", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("status", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("revocation_kind", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("grant_id", FieldType::Uuid).with_not_null(false),
				ColumnDefinition::new("do_not_relearn", FieldType::Boolean).with_not_null(true),
				ColumnDefinition::new("fence_epoch", FieldType::BigInteger).with_not_null(true),
				ColumnDefinition::new("metadata", FieldType::Jsonb).with_not_null(true),
			],
			constraints: vec![
				Constraint::ForeignKey {
					name: "memory_sources_tenant_fkey".into(),
					columns: vec!["tenant".into()],
					referenced_table: "tenants".into(),
					referenced_columns: vec!["name".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Unique {
					name: "memory_sources_id_key".into(),
					columns: vec!["tenant".into(), "id".into()],
				},
				Constraint::Unique {
					name: "memory_sources_source_key_key".into(),
					columns: vec!["tenant".into(), "source_kind".into(), "source_key".into()],
				},
				Constraint::Check {
					name: "memory_sources_identity_check".into(),
					expression: "source_kind <> '' AND source_key <> '' AND source_revision > 0 AND fence_epoch >= 0 AND scope_kind IN ('personal','node','tenant')".into(),
				},
				Constraint::Check {
					name: "memory_sources_status_check".into(),
					expression: "status IN ('pending','partial','complete_empty','complete','revoked') AND (revocation_kind IN ('unshare','access_loss','deletion','erasure') OR revocation_kind IS NULL) AND (revocation_kind NOT IN ('deletion','erasure') OR do_not_relearn)".into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateTable {
			name: "memory_sharing_grants".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("source_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("source_revision", FieldType::BigInteger).with_not_null(true),
				ColumnDefinition::new("scope_kind", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("node", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("granted_by", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("granted_at", FieldType::TimestampTz).with_not_null(true),
				ColumnDefinition::new("revoked_at", FieldType::TimestampTz).with_not_null(false),
			],
			constraints: vec![
				Constraint::ForeignKey {
					name: "memory_sharing_grants_tenant_fkey".into(),
					columns: vec!["tenant".into()],
					referenced_table: "tenants".into(),
					referenced_columns: vec!["name".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Unique {
					name: "memory_sharing_grants_id_key".into(),
					columns: vec!["tenant".into(), "source_id".into(), "source_revision".into(), "id".into()],
				},
				Constraint::Check {
					name: "memory_sharing_grants_target_check".into(),
					expression: "source_revision > 0 AND granted_by <> '' AND ((scope_kind = 'node' AND node IS NOT NULL) OR (scope_kind = 'tenant' AND node IS NULL))".into(),
				},
				Constraint::ForeignKey {
					name: "memory_sharing_grants_source_fkey".into(),
					columns: vec!["tenant".into(), "source_id".into()],
					referenced_table: "memory_sources".into(),
					referenced_columns: vec!["tenant".into(), "id".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateTable {
			name: "memory_document_sources".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("document_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("document_revision", FieldType::BigInteger).with_not_null(true),
				ColumnDefinition::new("index_entry_key", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("source_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("source_revision", FieldType::BigInteger).with_not_null(true),
				ColumnDefinition::new("grant_id", FieldType::Uuid).with_not_null(false),
			],
			constraints: vec![
				Constraint::ForeignKey {
					name: "memory_document_sources_tenant_fkey".into(),
					columns: vec!["tenant".into()],
					referenced_table: "tenants".into(),
					referenced_columns: vec!["name".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "memory_document_sources_grant_fkey".into(),
					columns: vec!["tenant".into(), "source_id".into(), "source_revision".into(), "grant_id".into()],
					referenced_table: "memory_sharing_grants".into(),
					referenced_columns: vec!["tenant".into(), "source_id".into(), "source_revision".into(), "id".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "memory_document_sources_revision_check".into(),
					expression: "document_revision > 0 AND source_revision > 0 AND (index_entry_key IS NULL OR index_entry_key <> '')".into(),
				},
				Constraint::ForeignKey {
					name: "memory_document_sources_document_fkey".into(),
					columns: vec!["tenant".into(), "document_id".into()],
					referenced_table: "memory_documents".into(),
					referenced_columns: vec!["tenant".into(), "id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "memory_document_sources_source_fkey".into(),
					columns: vec!["tenant".into(), "source_id".into()],
					referenced_table: "memory_sources".into(),
					referenced_columns: vec!["tenant".into(), "id".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateTable {
			name: "memory_revocation_fences".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("source_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("source_revision", FieldType::BigInteger).with_not_null(true),
				ColumnDefinition::new("revocation_kind", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("grant_id", FieldType::Uuid).with_not_null(false),
				ColumnDefinition::new("subject", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("fence_epoch", FieldType::BigInteger).with_not_null(true),
				ColumnDefinition::new("created_at", FieldType::TimestampTz).with_not_null(true),
			],
			constraints: vec![
				Constraint::ForeignKey {
					name: "memory_revocation_fences_tenant_fkey".into(),
					columns: vec!["tenant".into()],
					referenced_table: "tenants".into(),
					referenced_columns: vec!["name".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Unique {
					name: "memory_revocation_fences_fence_epoch_key".into(),
					columns: vec!["tenant".into(), "source_id".into(), "fence_epoch".into()],
				},
				Constraint::Check {
					name: "memory_revocation_fences_target_check".into(),
					expression: "revocation_kind IN ('unshare','access_loss','deletion','erasure') AND (revocation_kind = 'unshare') = (grant_id IS NOT NULL) AND (revocation_kind = 'access_loss') = (subject IS NOT NULL) AND (subject IS NULL OR subject <> '') AND fence_epoch > 0 AND source_revision > 0".into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "memory_document_sources".into(),
			name: "memory_document_sources_by_source".into(),
			columns: vec!["tenant".into(), "source_id".into(), "source_revision".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "memory_document_sources".into(),
			name: "memory_document_sources_by_grant".into(),
			columns: vec!["tenant".into(), "grant_id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0075_memory_documents_indexes.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0075_memory_documents_indexes.sql").into()),
		})
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0075_memory_documents_rls.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0075_memory_documents_rls.sql").into()),
		})
}
