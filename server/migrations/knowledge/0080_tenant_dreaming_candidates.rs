// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0080_tenant_dreaming_candidates", "knowledge")
		.add_dependency("knowledge", "0079_merge_memory_lookup_and_dreaming")
		.atomic(true)
		.database_only(true)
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
				ColumnDefinition::new("document_revision", FieldType::BigInteger).with_not_null(true),
				ColumnDefinition::new("maturity", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("verification", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("state", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("revocation_kind", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("suspended_reason", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("admin_notice_required", FieldType::Boolean).with_not_null(true),
				ColumnDefinition::new("notice", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("contributing_nodes", FieldType::Jsonb).with_not_null(true),
				ColumnDefinition::new("content_digest", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("created_at", FieldType::TimestampTz).with_not_null(true),
				ColumnDefinition::new("updated_at", FieldType::TimestampTz).with_not_null(true),
			],
			constraints: vec![
				Constraint::ForeignKey {
					name: "memory_distilled_candidates_tenant_fkey".into(),
					columns: vec!["tenant".into()],
					referenced_table: "tenants".into(),
					referenced_columns: vec!["name".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "memory_distilled_candidates_document_fkey".into(),
					columns: vec!["tenant".into(), "document_id".into()],
					referenced_table: "memory_documents".into(),
					referenced_columns: vec!["tenant".into(), "id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Unique {
					name: "memory_distilled_candidates_id_key".into(),
					columns: vec!["tenant".into(), "id".into()],
				},
				Constraint::Unique {
					name: "memory_distilled_candidates_entry_key".into(),
					columns: vec!["tenant".into(), "entry_id".into(), "entry_version".into()],
				},
				Constraint::Check {
					name: "memory_distilled_candidates_shape_check".into(),
					expression: "candidate_key <> '' AND entry_kind IN ('skill','playbook') AND entry_id <> '' AND entry_version <> '' AND document_revision > 0 AND maturity = 'candidate' AND verification IN ('unverified','recorded','supported','contradicted') AND state IN ('drafted','withdrawn','suspended') AND (revocation_kind IS NULL OR revocation_kind IN ('unshare','deletion','erasure')) AND content_digest <> '' AND jsonb_typeof(contributing_nodes) = 'array'".into(),
				},
			],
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
					name: "memory_distilled_candidate_sources_tenant_fkey".into(),
					columns: vec!["tenant".into()],
					referenced_table: "tenants".into(),
					referenced_columns: vec!["name".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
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
				Constraint::ForeignKey {
					name: "memory_distilled_candidate_sources_grant_fkey".into(),
					columns: vec!["tenant".into(), "source_id".into(), "source_revision".into(), "grant_id".into()],
					referenced_table: "memory_sharing_grants".into(),
					referenced_columns: vec!["tenant".into(), "source_id".into(), "source_revision".into(), "id".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "memory_distilled_candidate_sources_revision_check".into(),
					expression: "source_revision > 0".into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "memory_distilled_candidates".into(),
			name: "memory_distilled_candidates_by_key".into(),
			columns: vec!["tenant".into(), "candidate_key".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "memory_distilled_candidate_sources".into(),
			name: "memory_distilled_candidate_sources_by_candidate".into(),
			columns: vec!["tenant".into(), "candidate_id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "memory_distilled_candidate_sources".into(),
			name: "memory_distilled_candidate_sources_by_source".into(),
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
			table: "memory_distilled_candidate_sources".into(),
			name: "memory_distilled_candidate_sources_by_grant".into(),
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
			sql: include_str!("sql/forward/0080_tenant_dreaming_candidates_rls.sql").into(),
			reverse_sql: Some(
				include_str!("sql/backward/0080_tenant_dreaming_candidates_rls.sql").into(),
			),
		})
}
