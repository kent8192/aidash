// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0081_tenant_dreaming_candidates_state", "knowledge")
		.add_dependency("knowledge", "0080_tenant_dreaming_candidates")
		.atomic(true)
		.state_only(true)
		.add_operation(Operation::CreateTable {
			name: "memory_distilled_candidates".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("candidate_key", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("entry_kind", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("entry_id", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("entry_version", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("document_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("document_revision", FieldType::BigInteger)
					.with_not_null(true),
				ColumnDefinition::new("maturity", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("verification", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("state", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("revocation_kind", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("suspended_reason", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("admin_notice_required", FieldType::Boolean)
					.with_not_null(true),
				ColumnDefinition::new("notice", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("contributing_nodes", FieldType::Jsonb).with_not_null(true),
				ColumnDefinition::new("content_digest", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("created_at", FieldType::TimestampTz).with_not_null(true),
				ColumnDefinition::new("updated_at", FieldType::TimestampTz).with_not_null(true),
			],
			constraints: vec![Constraint::ForeignKey {
				name: "memory_distilled_candidates_document_fkey".into(),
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
			name: "memory_distilled_candidate_sources".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("candidate_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("source_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("source_revision", FieldType::BigInteger).with_not_null(true),
				ColumnDefinition::new("grant_id", FieldType::Uuid).with_not_null(false),
			],
			constraints: vec![
				Constraint::ForeignKey {
					name: "memory_distilled_candidate_sources_candidate_fkey".into(),
					columns: vec!["tenant".into(), "candidate_id".into()],
					referenced_table: "memory_distilled_candidates".into(),
					referenced_columns: vec!["tenant".into(), "id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "memory_distilled_candidate_sources_source_fkey".into(),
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
}
