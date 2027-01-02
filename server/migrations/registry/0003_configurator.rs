// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0003_configurator", "registry")
		.add_dependency("registry", "0002_agents_and_plugins")
		.database_only(true)
		.atomic(true)
		// A conversation with the Tenant Configurator. It belongs to the Tenant and never to a
		// Workspace, so no Workspace shows it (ADR 0292).
		.add_operation(Operation::CreateTable {
			name: "configurator_sessions".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("title", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("created_by", FieldType::Uuid).with_not_null(true),
				// Who may pay in this conversation when whoever comes before them cannot.
				ColumnDefinition::new("approved_payers", FieldType::Jsonb)
					.with_not_null(true)
					.with_default(Some("'[]'::jsonb".to_owned())),
				ColumnDefinition::new("created_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
				ColumnDefinition::new("updated_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
			],
			constraints: vec![
				Constraint::Unique {
					name: "configurator_sessions_tenant_id_key".into(),
					columns: vec!["tenant_id".into(), "id".into()],
				},
				Constraint::ForeignKey {
					name: "configurator_sessions_tenant_fkey".into(),
					columns: vec!["tenant_id".into()],
					referenced_table: "tenants".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "configurator_sessions_created_by_fkey".into(),
					columns: vec!["created_by".into()],
					referenced_table: "identities".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "configurator_sessions_approved_payers_check".into(),
					expression: "jsonb_typeof(approved_payers) = 'array'".into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "configurator_sessions".into(),
			name: "configurator_sessions_recent".into(),
			columns: vec!["tenant_id".into(), "updated_at".into(), "id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateTable {
			name: "configurator_messages".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("session_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("sequence", FieldType::BigInteger).with_not_null(true),
				ColumnDefinition::new("author_kind", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("author_id", FieldType::Uuid).with_not_null(false),
				ColumnDefinition::new("body", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("tool_calls", FieldType::Jsonb)
					.with_not_null(true)
					.with_default(Some("'[]'::jsonb".to_owned())),
				ColumnDefinition::new("diffs", FieldType::Jsonb)
					.with_not_null(true)
					.with_default(Some("'[]'::jsonb".to_owned())),
				ColumnDefinition::new("action_cards", FieldType::Jsonb)
					.with_not_null(true)
					.with_default(Some("'[]'::jsonb".to_owned())),
				// How an answer came about, and what its model calls cost the Tenant. The message
				// of a person has none of it.
				ColumnDefinition::new("ended_at", FieldType::TimestampTz).with_not_null(false),
				// The model that answered last, as people call it, and who paid for it.
				ColumnDefinition::new("engine", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("payer", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("spent_nanocredits", FieldType::BigInteger)
					.with_not_null(false),
				ColumnDefinition::new("unknown_cost_calls", FieldType::BigInteger)
					.with_not_null(false),
				ColumnDefinition::new("included_calls", FieldType::BigInteger).with_not_null(false),
				ColumnDefinition::new("input_tokens", FieldType::BigInteger).with_not_null(false),
				ColumnDefinition::new("output_tokens", FieldType::BigInteger).with_not_null(false),
				ColumnDefinition::new("created_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
			],
			constraints: vec![
				Constraint::Unique {
					name: "configurator_messages_sequence_key".into(),
					columns: vec!["session_id".into(), "sequence".into()],
				},
				Constraint::ForeignKey {
					name: "configurator_messages_tenant_fkey".into(),
					columns: vec!["tenant_id".into()],
					referenced_table: "tenants".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "configurator_messages_session_fkey".into(),
					columns: vec!["tenant_id".into(), "session_id".into()],
					referenced_table: "configurator_sessions".into(),
					referenced_columns: vec!["tenant_id".into(), "id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "configurator_messages_author_check".into(),
					expression: "author_kind IN ('person', 'configurator', 'system') AND \
						(author_kind <> 'person' OR author_id IS NOT NULL)"
						.into(),
				},
				Constraint::Check {
					name: "configurator_messages_content_check".into(),
					expression: "sequence >= 0 AND jsonb_typeof(tool_calls) = 'array' AND \
						jsonb_typeof(diffs) = 'array' AND jsonb_typeof(action_cards) = 'array'"
						.into(),
				},
				Constraint::Check {
					name: "configurator_messages_turn_check".into(),
					expression: "num_nonnulls(spent_nanocredits, unknown_cost_calls, \
						included_calls, input_tokens, output_tokens) = \
						CASE author_kind WHEN 'person' THEN 0 ELSE 5 END \
						AND (author_kind <> 'person' OR (ended_at IS NULL AND engine IS NULL)) \
						AND (engine IS NULL) = (payer IS NULL) \
						AND spent_nanocredits >= 0 AND unknown_cost_calls >= 0 \
						AND included_calls >= 0 AND input_tokens >= 0 AND output_tokens >= 0"
						.into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "configurator_messages".into(),
			name: "configurator_messages_session".into(),
			columns: vec!["tenant_id".into(), "session_id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "configurator_messages".into(),
			name: "configurator_messages_spending".into(),
			columns: vec!["tenant_id".into(), "created_at".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: Some("spent_nanocredits IS NOT NULL".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		// The models that operators set for the Configurator of a Tenant. The deployment's operator
		// writes theirs with Host Access, and its key is sealed in the credential store. The other is
		// a Model of the Tenant, which an administrator chooses.
		.add_operation(Operation::CreateTable {
			name: "configurator_models".into(),
			columns: vec![
				ColumnDefinition::new("tenant_id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant_model_id", FieldType::Uuid).with_not_null(false),
				ColumnDefinition::new("deployment_label", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("deployment_provider", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("deployment_model", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("updated_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
			],
			constraints: vec![
				Constraint::ForeignKey {
					name: "configurator_models_tenant_fkey".into(),
					columns: vec!["tenant_id".into()],
					referenced_table: "tenants".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "configurator_models_model_fkey".into(),
					columns: vec!["tenant_id".into(), "tenant_model_id".into()],
					referenced_table: "tenant_models".into(),
					referenced_columns: vec!["tenant_id".into(), "id".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "configurator_models_deployment_check".into(),
					expression: "num_nonnulls(deployment_label, deployment_provider, \
						deployment_model) IN (0, 3)"
						.into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		// Reinhardt has no operation for row security. The text is `policy::enable`.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0003_configurator_policies.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0003_configurator_policies.sql").into()),
		})
}
