// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0087_memory_reconciliation_state", "knowledge")
		.add_dependency("knowledge", "0086_memory_reconciliation")
		.atomic(true)
		.state_only(true)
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
				ColumnDefinition::new("shadow", FieldType::Boolean).with_not_null(true),
				ColumnDefinition::new("undone_at", FieldType::TimestampTz).with_not_null(false),
				ColumnDefinition::new("undone_by", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("created_at", FieldType::TimestampTz).with_not_null(true),
			],
			constraints: vec![],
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
				ColumnDefinition::new("source_revision", FieldType::BigInteger).with_not_null(true),
				ColumnDefinition::new("grant_id", FieldType::Uuid).with_not_null(false),
			],
			constraints: vec![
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
			constraints: vec![],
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
				ColumnDefinition::new("evaluated_fingerprint", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("first_topic", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("second_topic", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("first_document_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("second_document_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("updated_at", FieldType::TimestampTz).with_not_null(true),
			],
			constraints: vec![],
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
				ColumnDefinition::new("shadow", FieldType::Boolean).with_not_null(true),
				ColumnDefinition::new("acknowledged_at", FieldType::TimestampTz)
					.with_not_null(false),
				ColumnDefinition::new("acknowledged_by", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("created_at", FieldType::TimestampTz).with_not_null(true),
			],
			constraints: vec![],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
}
