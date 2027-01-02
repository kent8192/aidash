// reinhardt-migration-source: 1
// People and sign-in. These tables belong to no Workspace, so they carry no row
// policy and hold nothing a Workspace owns.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0001_identities", "identity")
		.add_dependency("workspaces", "0001_workspace_scope")
		.database_only(true)
		.atomic(true)
		// One person as the sign-in provider names them. `valid_since` refuses every
		// session signed in before it.
		.add_operation(Operation::CreateTable {
			name: "identities".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("issuer", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("subject", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("verified_email", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("display_name", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("valid_since", FieldType::TimestampTz).with_not_null(false),
				ColumnDefinition::new("last_valid_at", FieldType::TimestampTz).with_not_null(false),
				ColumnDefinition::new("disabled_at", FieldType::TimestampTz).with_not_null(false),
				ColumnDefinition::new("created_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
				ColumnDefinition::new("updated_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
			],
			constraints: vec![
				Constraint::Unique {
					name: "identities_issuer_subject_key".into(),
					columns: vec!["issuer".into(), "subject".into()],
				},
				Constraint::Check {
					name: "identities_names_check".into(),
					expression: "issuer <> '' AND subject <> ''".into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		// One sign-in of one browser: the pending exchange, then the session it opened.
		// `consumed_at` refuses a replayed callback. The session columns are set together
		// and only on a consumed exchange.
		.add_operation(Operation::CreateTable {
			name: "oidc_exchanges".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("state_hash", FieldType::Bytea).with_not_null(true),
				ColumnDefinition::new("browser_hash", FieldType::Bytea).with_not_null(true),
				ColumnDefinition::new("issuer", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("nonce", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("pkce_verifier", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("callback_uri", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("return_to", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("created_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
				ColumnDefinition::new("expires_at", FieldType::TimestampTz).with_not_null(true),
				ColumnDefinition::new("consumed_at", FieldType::TimestampTz).with_not_null(false),
				ColumnDefinition::new("identity_id", FieldType::Uuid).with_not_null(false),
				ColumnDefinition::new("auth_time", FieldType::TimestampTz).with_not_null(false),
				ColumnDefinition::new("provider_session", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("session_token_hash", FieldType::Bytea).with_not_null(false),
				ColumnDefinition::new("csrf_hash", FieldType::Bytea).with_not_null(false),
				ColumnDefinition::new("session_expires_at", FieldType::TimestampTz)
					.with_not_null(false),
				ColumnDefinition::new("session_last_seen_at", FieldType::TimestampTz)
					.with_not_null(false),
				ColumnDefinition::new("session_ended_at", FieldType::TimestampTz)
					.with_not_null(false),
			],
			constraints: vec![
				Constraint::Unique {
					name: "oidc_exchanges_state_hash_key".into(),
					columns: vec!["state_hash".into()],
				},
				Constraint::Unique {
					name: "oidc_exchanges_session_token_hash_key".into(),
					columns: vec!["session_token_hash".into()],
				},
				Constraint::ForeignKey {
					name: "oidc_exchanges_identity_fkey".into(),
					columns: vec!["identity_id".into()],
					referenced_table: "identities".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "oidc_exchanges_binding_check".into(),
					expression:
						"octet_length(state_hash) = 32 AND octet_length(browser_hash) = 32 \
							AND expires_at > created_at"
							.into(),
				},
				Constraint::Check {
					name: "oidc_exchanges_session_check".into(),
					expression:
						"CASE WHEN session_token_hash IS NULL THEN num_nonnulls(identity_id, \
							csrf_hash, session_expires_at, session_last_seen_at, session_ended_at) \
							= 0 ELSE consumed_at IS NOT NULL \
							AND octet_length(session_token_hash) = 32 \
							AND octet_length(csrf_hash) = 32 \
							AND num_nonnulls(identity_id, csrf_hash, session_expires_at) = 3 END"
							.into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "oidc_exchanges".into(),
			name: "oidc_exchanges_pending_expiry".into(),
			columns: vec!["expires_at".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: Some("consumed_at IS NULL".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "oidc_exchanges".into(),
			name: "oidc_exchanges_session_expiry".into(),
			columns: vec!["session_expires_at".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: Some("session_token_hash IS NOT NULL".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "oidc_exchanges".into(),
			name: "oidc_exchanges_identity".into(),
			columns: vec!["identity_id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: Some("identity_id IS NOT NULL".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "oidc_exchanges".into(),
			name: "oidc_exchanges_provider_session".into(),
			columns: vec!["provider_session".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: Some("provider_session IS NOT NULL".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		// Known root keys of the credential store. The check value is encrypted under the
		// key, so a wrong key is refused before it encrypts anything.
		.add_operation(Operation::CreateTable {
			name: "credential_store_keys".into(),
			columns: vec![
				ColumnDefinition::new("key_id", FieldType::Text)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("check_nonce", FieldType::Bytea).with_not_null(true),
				ColumnDefinition::new("check_ciphertext", FieldType::Bytea).with_not_null(true),
				ColumnDefinition::new("created_at", FieldType::TimestampTz).with_not_null(true),
			],
			constraints: vec![Constraint::Check {
				name: "credential_store_keys_nonce_check".into(),
				expression: "octet_length(check_nonce) = 12".into(),
			}],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		// Pending OAuth consent requests and active MCP client sign-in sessions across
		// selected Tenants (ADR 0297). Belongs to an Identity across Tenants, so it
		// holds no single `tenant_id`.
		.add_operation(Operation::CreateTable {
			name: "mcp_client_sessions".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("client_id", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("client_name", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("redirect_uri", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("state", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("code_challenge", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("origin", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("browser_exchange_id", FieldType::Uuid)
					.with_not_null(false),
				ColumnDefinition::new("code_hash", FieldType::Bytea).with_not_null(false),
				ColumnDefinition::new("consumed_at", FieldType::TimestampTz).with_not_null(false),
				ColumnDefinition::new("identity_id", FieldType::Uuid).with_not_null(false),
				ColumnDefinition::new("issuer", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("auth_time", FieldType::TimestampTz).with_not_null(false),
				ColumnDefinition::new("provider_session", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("selected_tenants", FieldType::Jsonb)
					.with_not_null(true)
					.with_default(Some("'[]'::jsonb".to_owned())),
				ColumnDefinition::new("access_token_hash", FieldType::Bytea).with_not_null(false),
				ColumnDefinition::new("access_expires_at", FieldType::TimestampTz)
					.with_not_null(false),
				ColumnDefinition::new("refresh_token_hash", FieldType::Bytea)
					.with_not_null(false),
				ColumnDefinition::new("previous_refresh_hash", FieldType::Bytea)
					.with_not_null(false),
				ColumnDefinition::new("successor_issued_at", FieldType::TimestampTz)
					.with_not_null(false),
				ColumnDefinition::new("successor_used_at", FieldType::TimestampTz)
					.with_not_null(false),
				ColumnDefinition::new("idle_seconds", FieldType::BigInteger)
					.with_not_null(true)
					.with_default(Some("2592000".to_owned())),
				ColumnDefinition::new("created_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
				ColumnDefinition::new("expires_at", FieldType::TimestampTz).with_not_null(true),
				ColumnDefinition::new("last_used_at", FieldType::TimestampTz).with_not_null(false),
				ColumnDefinition::new("revoked_at", FieldType::TimestampTz).with_not_null(false),
			],
			constraints: vec![
				Constraint::Unique {
					name: "mcp_client_sessions_code_hash_key".into(),
					columns: vec!["code_hash".into()],
				},
				Constraint::Unique {
					name: "mcp_client_sessions_access_token_hash_key".into(),
					columns: vec!["access_token_hash".into()],
				},
				Constraint::Unique {
					name: "mcp_client_sessions_refresh_token_hash_key".into(),
					columns: vec!["refresh_token_hash".into()],
				},
				Constraint::Unique {
					name: "mcp_client_sessions_previous_refresh_hash_key".into(),
					columns: vec!["previous_refresh_hash".into()],
				},
				Constraint::ForeignKey {
					name: "mcp_client_sessions_browser_exchange_fkey".into(),
					columns: vec!["browser_exchange_id".into()],
					referenced_table: "oidc_exchanges".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::SetNull,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "mcp_client_sessions_identity_fkey".into(),
					columns: vec!["identity_id".into()],
					referenced_table: "identities".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "mcp_client_sessions_token_check".into(),
					expression: "client_id <> '' AND client_name <> '' AND origin <> '' \
						AND idle_seconds >= 60 AND expires_at > created_at \
						AND (code_hash IS NULL OR octet_length(code_hash) = 32) \
						AND (access_token_hash IS NULL OR octet_length(access_token_hash) = 32) \
						AND (refresh_token_hash IS NULL OR octet_length(refresh_token_hash) = 32) \
						AND (previous_refresh_hash IS NULL OR octet_length(previous_refresh_hash) = 32)"
						.into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "mcp_client_sessions".into(),
			name: "mcp_client_sessions_identity".into(),
			columns: vec!["identity_id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: Some("identity_id IS NOT NULL".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "mcp_client_sessions".into(),
			name: "mcp_client_sessions_browser_exchange".into(),
			columns: vec!["browser_exchange_id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: Some("browser_exchange_id IS NOT NULL".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "mcp_client_sessions".into(),
			name: "mcp_client_sessions_expiry".into(),
			columns: vec!["expires_at".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "mcp_client_sessions".into(),
			name: "mcp_client_sessions_provider_session".into(),
			columns: vec!["provider_session".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: Some("provider_session IS NOT NULL".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		// Streamable HTTP `Mcp-Session-Id` negotiation and pending cross-Pod elicitation
		// or task state, bound to one MCP client sign-in session (ADR 0297).
		.add_operation(Operation::CreateTable {
			name: "mcp_protocol_sessions".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("client_session_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("protocol_version", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("elicitation_enabled", FieldType::Boolean)
					.with_not_null(true)
					.with_default(Some("false".to_owned())),
				ColumnDefinition::new("tasks_enabled", FieldType::Boolean)
					.with_not_null(true)
					.with_default(Some("false".to_owned())),
				ColumnDefinition::new("initialized", FieldType::Boolean)
					.with_not_null(true)
					.with_default(Some("false".to_owned())),
				ColumnDefinition::new("state_json", FieldType::Jsonb)
					.with_not_null(true)
					.with_default(Some("'{}'::jsonb".to_owned())),
				ColumnDefinition::new("created_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
				ColumnDefinition::new("updated_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
				ColumnDefinition::new("expires_at", FieldType::TimestampTz).with_not_null(true),
			],
			constraints: vec![
				Constraint::ForeignKey {
					name: "mcp_protocol_sessions_client_session_fkey".into(),
					columns: vec!["client_session_id".into()],
					referenced_table: "mcp_client_sessions".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "mcp_protocol_sessions_version_check".into(),
					expression: "protocol_version <> '' AND expires_at > created_at".into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "mcp_protocol_sessions".into(),
			name: "mcp_protocol_sessions_client_session".into(),
			columns: vec!["client_session_id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "mcp_protocol_sessions".into(),
			name: "mcp_protocol_sessions_expiry".into(),
			columns: vec!["expires_at".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
}
