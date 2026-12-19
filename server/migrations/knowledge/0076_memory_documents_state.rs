// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0076_memory_documents_state", "knowledge")
		.add_dependency("knowledge", "0075_memory_documents")
		.atomic(true)
		.state_only(true)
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
				ColumnDefinition::new("thread_generation", FieldType::BigInteger)
					.with_not_null(false),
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
			constraints: vec![],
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
			constraints: vec![Constraint::ForeignKey {
				name: "memory_document_versions_document_fkey".into(),
				columns: vec!["tenant".into(), "document_id".into()],
				referenced_table: "memory_documents".into(),
				referenced_columns: vec!["tenant".into(), "id".into()],
				on_delete: ForeignKeyAction::Cascade,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			}],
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
			constraints: vec![Constraint::ForeignKey {
				name: "memory_amendments_document_fkey".into(),
				columns: vec!["tenant".into(), "document_id".into()],
				referenced_table: "memory_documents".into(),
				referenced_columns: vec!["tenant".into(), "id".into()],
				on_delete: ForeignKeyAction::Cascade,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			}],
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
			constraints: vec![],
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
			constraints: vec![Constraint::ForeignKey {
				name: "memory_sharing_grants_source_fkey".into(),
				columns: vec!["tenant".into(), "source_id".into()],
				referenced_table: "memory_sources".into(),
				referenced_columns: vec!["tenant".into(), "id".into()],
				on_delete: ForeignKeyAction::NoAction,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			}],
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
				ColumnDefinition::new("document_revision", FieldType::BigInteger)
					.with_not_null(true),
				ColumnDefinition::new("index_entry_key", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("source_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("source_revision", FieldType::BigInteger).with_not_null(true),
				ColumnDefinition::new("grant_id", FieldType::Uuid).with_not_null(false),
			],
			constraints: vec![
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
			constraints: vec![],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
}
