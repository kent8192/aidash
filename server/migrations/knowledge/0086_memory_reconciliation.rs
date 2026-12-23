// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0086_memory_reconciliation", "knowledge")
		.add_dependency("knowledge", "0085_memory_hint_sources")
		.atomic(true)
		.database_only(true)
		.add_operation(Operation::AddColumn {
			table: "memory_dreaming_routes".into(),
			column: ColumnDefinition::new("configured_by", FieldType::Text).with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "memory_dreaming_routes".into(),
			column: ColumnDefinition::new("configured_node", FieldType::Text).with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "memory_dreaming_routes".into(),
			column: ColumnDefinition::new("reconciliation_mode", FieldType::Text)
				.with_not_null(true)
				.with_default(Some("'enforce'".into())),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "memory_dreaming_routes".into(),
			column: ColumnDefinition::new("next_reconciliation", FieldType::TimestampTz)
				.with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "memory_sources".into(),
			column: ColumnDefinition::new("canonical_source_key", FieldType::Text)
				.with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "memory_sources".into(),
			column: ColumnDefinition::new("effective_at", FieldType::TimestampTz)
				.with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::CreateTable {
			name: "memory_fact_supersessions".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("scope_kind", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("node", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("owner_kind", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("owner_id", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("home_node", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("thread_generation", FieldType::BigInteger)
					.with_not_null(false),
				ColumnDefinition::new("winner_fact_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("winner_document_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("winner_topic", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("loser_fact_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("loser_document_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("loser_topic", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("verdict_kind", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("reason_code", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("stage", FieldType::Integer).with_not_null(true),
				ColumnDefinition::new("confidence_millionths", FieldType::Integer)
					.with_not_null(true),
				ColumnDefinition::new("shadow", FieldType::Boolean)
					.with_not_null(true)
					.with_default(Some("false".into())),
				ColumnDefinition::new("undone_at", FieldType::TimestampTz).with_not_null(false),
				ColumnDefinition::new("undone_by", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("created_at", FieldType::TimestampTz).with_not_null(true),
			],
			constraints: vec![
				Constraint::ForeignKey {
					name: "memory_fact_supersessions_tenant_fkey".into(),
					columns: vec!["tenant".into()],
					referenced_table: "tenants".into(),
					referenced_columns: vec!["name".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "memory_fact_supersessions_winner_doc_fkey".into(),
					columns: vec!["tenant".into(), "winner_document_id".into()],
					referenced_table: "memory_documents".into(),
					referenced_columns: vec!["tenant".into(), "id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "memory_fact_supersessions_loser_doc_fkey".into(),
					columns: vec!["tenant".into(), "loser_document_id".into()],
					referenced_table: "memory_documents".into(),
					referenced_columns: vec!["tenant".into(), "id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Unique {
					name: "memory_fact_supersessions_id_key".into(),
					columns: vec!["tenant".into(), "id".into()],
				},
				Constraint::Check {
					name: "memory_fact_supersessions_shape_check".into(),
					expression: "scope_kind IN ('personal','node','tenant') AND winner_fact_id <> loser_fact_id AND verdict_kind IN ('supersede','duplicate') AND reason_code <> '' AND stage >= 1 AND confidence_millionths >= 1 AND confidence_millionths <= 1000000".into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateTable {
			name: "memory_fact_supersession_sources".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("supersession_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("role", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("source_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("source_revision", FieldType::BigInteger)
					.with_not_null(true),
				ColumnDefinition::new("grant_id", FieldType::Uuid).with_not_null(false),
			],
			constraints: vec![
				Constraint::ForeignKey {
					name: "memory_fact_supersession_sources_tenant_fkey".into(),
					columns: vec!["tenant".into()],
					referenced_table: "tenants".into(),
					referenced_columns: vec!["name".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "memory_fact_supersession_sources_parent_fkey".into(),
					columns: vec!["tenant".into(), "supersession_id".into()],
					referenced_table: "memory_fact_supersessions".into(),
					referenced_columns: vec!["tenant".into(), "id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "memory_fact_supersession_sources_source_fkey".into(),
					columns: vec!["tenant".into(), "source_id".into()],
					referenced_table: "memory_sources".into(),
					referenced_columns: vec!["tenant".into(), "id".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "memory_fact_supersession_sources_shape_check".into(),
					expression: "role IN ('winner','loser','support') AND source_revision > 0"
						.into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateTable {
			name: "memory_fact_undo_pins".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("scope_kind", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("node", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("owner_kind", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("owner_id", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("home_node", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("thread_generation", FieldType::BigInteger)
					.with_not_null(false),
				ColumnDefinition::new("fact_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("document_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("topic", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("pinned_by", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("pinned_at", FieldType::TimestampTz).with_not_null(true),
				ColumnDefinition::new("cleared_at", FieldType::TimestampTz).with_not_null(false),
			],
			constraints: vec![
				Constraint::ForeignKey {
					name: "memory_fact_undo_pins_tenant_fkey".into(),
					columns: vec!["tenant".into()],
					referenced_table: "tenants".into(),
					referenced_columns: vec!["name".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "memory_fact_undo_pins_doc_fkey".into(),
					columns: vec!["tenant".into(), "document_id".into()],
					referenced_table: "memory_documents".into(),
					referenced_columns: vec!["tenant".into(), "id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "memory_fact_undo_pins_shape_check".into(),
					expression: "scope_kind IN ('personal','node','tenant') AND pinned_by <> ''"
						.into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateTable {
			name: "memory_reconciliation_states".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("scope_kind", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("node", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("owner_kind", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("owner_id", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("home_node", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("thread_generation", FieldType::BigInteger)
					.with_not_null(false),
				ColumnDefinition::new("pair_key", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("state", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("reason_code", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("max_stage", FieldType::Integer).with_not_null(true),
				ColumnDefinition::new("evaluated_fingerprint", FieldType::Text)
					.with_not_null(true),
				ColumnDefinition::new("first_topic", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("second_topic", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("first_document_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("second_document_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("updated_at", FieldType::TimestampTz).with_not_null(true),
			],
			constraints: vec![
				Constraint::ForeignKey {
					name: "memory_reconciliation_states_tenant_fkey".into(),
					columns: vec!["tenant".into()],
					referenced_table: "tenants".into(),
					referenced_columns: vec!["name".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "memory_reconciliation_states_first_doc_fkey".into(),
					columns: vec!["tenant".into(), "first_document_id".into()],
					referenced_table: "memory_documents".into(),
					referenced_columns: vec!["tenant".into(), "id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "memory_reconciliation_states_second_doc_fkey".into(),
					columns: vec!["tenant".into(), "second_document_id".into()],
					referenced_table: "memory_documents".into(),
					referenced_columns: vec!["tenant".into(), "id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "memory_reconciliation_states_shape_check".into(),
					expression: "scope_kind IN ('personal','node','tenant') AND state IN ('unresolved','deferred') AND pair_key <> '' AND max_stage >= 1".into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateTable {
			name: "memory_verified_counter_evidence".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("amendment_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("document_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("fact_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("fact_document_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("reason_code", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("stage", FieldType::Integer).with_not_null(true),
				ColumnDefinition::new("confidence_millionths", FieldType::Integer)
					.with_not_null(true),
				ColumnDefinition::new("shadow", FieldType::Boolean)
					.with_not_null(true)
					.with_default(Some("false".into())),
				ColumnDefinition::new("acknowledged_at", FieldType::TimestampTz)
					.with_not_null(false),
				ColumnDefinition::new("acknowledged_by", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("created_at", FieldType::TimestampTz).with_not_null(true),
			],
			constraints: vec![
				Constraint::ForeignKey {
					name: "memory_verified_counter_evidence_tenant_fkey".into(),
					columns: vec!["tenant".into()],
					referenced_table: "tenants".into(),
					referenced_columns: vec!["name".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "memory_verified_counter_evidence_doc_fkey".into(),
					columns: vec!["tenant".into(), "document_id".into()],
					referenced_table: "memory_documents".into(),
					referenced_columns: vec!["tenant".into(), "id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "memory_verified_counter_evidence_fact_doc_fkey".into(),
					columns: vec!["tenant".into(), "fact_document_id".into()],
					referenced_table: "memory_documents".into(),
					referenced_columns: vec!["tenant".into(), "id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Unique {
					name: "memory_verified_counter_evidence_pair_key".into(),
					columns: vec!["tenant".into(), "amendment_id".into(), "fact_id".into()],
				},
				Constraint::Check {
					name: "memory_verified_counter_evidence_shape_check".into(),
					expression: "reason_code <> '' AND stage >= 1 AND confidence_millionths >= 1 AND confidence_millionths <= 1000000".into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "memory_sources".into(),
			name: "memory_sources_by_canonical_key".into(),
			columns: vec!["tenant".into(), "canonical_source_key".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "memory_fact_supersessions".into(),
			name: "memory_fact_supersessions_by_loser".into(),
			columns: vec![
				"tenant".into(),
				"scope_kind".into(),
				"loser_fact_id".into(),
			],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "memory_fact_supersession_sources".into(),
			name: "memory_fact_supersession_sources_by_source".into(),
			columns: vec!["tenant".into(), "source_id".into(), "role".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "memory_fact_undo_pins".into(),
			name: "memory_fact_undo_pins_by_fact".into(),
			columns: vec!["tenant".into(), "fact_id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "memory_reconciliation_states".into(),
			name: "memory_reconciliation_states_by_pair".into(),
			columns: vec!["tenant".into(), "scope_kind".into(), "pair_key".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "memory_verified_counter_evidence".into(),
			name: "memory_verified_counter_evidence_by_amendment".into(),
			columns: vec!["tenant".into(), "amendment_id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		// Reinhardt cannot express forced PostgreSQL row-level security.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0086_memory_reconciliation_rls.sql").into(),
			reverse_sql: Some(
				include_str!("sql/backward/0086_memory_reconciliation_rls.sql").into(),
			),
		})
}
