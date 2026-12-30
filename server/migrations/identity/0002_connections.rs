// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0002_connections", "identity")
		.add_dependency("identity", "0001_identities")
		.add_dependency("workspaces", "0002_workspaces")
		.database_only(true)
		.atomic(true)
		// A secret of the credential store. `current_version` is the last number given out, so
		// a deleted number is never reused, and `pinned_version` is the one in use. A row with
		// a `secret_id` is a Tenant secret, which a person can write and never read back, and
		// which only its `hosts` receive. It is pending until `pinned_version` is set and
		// deleted once `retired_at` is.
		.add_operation(Operation::CreateTable {
			name: "credential_store_resources".into(),
			columns: vec![
				ColumnDefinition::new("tenant_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("resource", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("current_version", FieldType::BigInteger)
					.with_not_null(false),
				ColumnDefinition::new("pinned_version", FieldType::BigInteger).with_not_null(false),
				ColumnDefinition::new("secret_id", FieldType::Uuid).with_not_null(false),
				ColumnDefinition::new("name", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("hosts", FieldType::Array(Box::new(FieldType::Text)))
					.with_not_null(false),
				ColumnDefinition::new("fingerprint", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("last4", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("revision", FieldType::BigInteger)
					.with_not_null(true)
					.with_default(Some("1".to_owned())),
				ColumnDefinition::new("created_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
				ColumnDefinition::new("updated_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
				ColumnDefinition::new("retired_at", FieldType::TimestampTz).with_not_null(false),
			],
			constraints: vec![
				Constraint::PrimaryKey {
					name: "credential_store_resources_pkey".into(),
					columns: vec!["tenant_id".into(), "resource".into()],
				},
				Constraint::Unique {
					name: "credential_store_resources_secret_id_key".into(),
					columns: vec!["secret_id".into()],
				},
				Constraint::ForeignKey {
					name: "credential_store_resources_tenant_fkey".into(),
					columns: vec!["tenant_id".into()],
					referenced_table: "tenants".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "credential_store_resources_version_check".into(),
					expression: "current_version > 0 AND revision > 0 AND (pinned_version IS NULL \
						OR (current_version IS NOT NULL \
						AND pinned_version BETWEEN 1 AND current_version))"
						.into(),
				},
				Constraint::Check {
					name: "credential_store_resources_secret_check".into(),
					expression:
						"num_nonnulls(secret_id, name, hosts, fingerprint, last4) IN (0, 5) \
							AND (name IS NULL OR name ~ '^[a-z0-9][a-z0-9_-]{0,63}$') \
							AND (hosts IS NULL OR (cardinality(hosts) BETWEEN 1 AND 16 \
							AND array_position(hosts, NULL) IS NULL)) AND (fingerprint IS NULL \
							OR fingerprint ~ '^[0-9a-f]{16}$') AND length(last4) BETWEEN 1 AND 4"
							.into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "credential_store_resources".into(),
			name: "credential_store_resources_live_name_key".into(),
			columns: vec!["tenant_id".into(), "name".into()],
			unique: true,
			index_type: Some(IndexType::BTree),
			where_clause: Some("name IS NOT NULL AND retired_at IS NULL".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		// One AES-256-GCM sealed value. Its additional data names the Tenant, the resource
		// and the version, so a copied row does not open anywhere else. A value that must stop
		// working is deleted.
		.add_operation(Operation::CreateTable {
			name: "credential_store_versions".into(),
			columns: vec![
				ColumnDefinition::new("tenant_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("resource", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("version", FieldType::BigInteger).with_not_null(true),
				ColumnDefinition::new("key_id", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("nonce", FieldType::Bytea).with_not_null(true),
				ColumnDefinition::new("ciphertext", FieldType::Bytea).with_not_null(true),
				ColumnDefinition::new("created_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
			],
			constraints: vec![
				Constraint::PrimaryKey {
					name: "credential_store_versions_pkey".into(),
					columns: vec!["tenant_id".into(), "resource".into(), "version".into()],
				},
				Constraint::ForeignKey {
					name: "credential_store_versions_tenant_fkey".into(),
					columns: vec!["tenant_id".into()],
					referenced_table: "tenants".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "credential_store_versions_resource_fkey".into(),
					columns: vec!["tenant_id".into(), "resource".into()],
					referenced_table: "credential_store_resources".into(),
					referenced_columns: vec!["tenant_id".into(), "resource".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "credential_store_versions_sealed_check".into(),
					expression: "version > 0 AND octet_length(nonce) = 12".into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		// A person's ChatGPT plan. The key through `tenants(id, kind, owner)` admits it only in
		// that person's own Personal Tenant, so a Shared Tenant cannot fall back to it.
		// `claim_state` is the journal that lets one process at a time spend a refresh token.
		.add_operation(Operation::CreateTable {
			name: "plan_connections".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("tenant_kind", FieldType::Text)
					.with_not_null(true)
					.with_default(Some("'personal'::text".to_owned())),
				ColumnDefinition::new("owner_identity_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("provider", FieldType::Text)
					.with_not_null(true)
					.with_default(Some("'chatgpt'::text".to_owned())),
				ColumnDefinition::new("account_subject", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("account_email", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("state", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("revision", FieldType::BigInteger)
					.with_not_null(true)
					.with_default(Some("1".to_owned())),
				ColumnDefinition::new("claim_state", FieldType::Jsonb).with_not_null(true),
				ColumnDefinition::new("access_expires_at", FieldType::TimestampTz)
					.with_not_null(false),
				ColumnDefinition::new("created_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
				ColumnDefinition::new("updated_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
			],
			constraints: vec![
				Constraint::Unique {
					name: "plan_connections_provider_key".into(),
					columns: vec!["tenant_id".into(), "provider".into()],
				},
				Constraint::ForeignKey {
					name: "plan_connections_tenant_fkey".into(),
					columns: vec!["tenant_id".into()],
					referenced_table: "tenants".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "plan_connections_owner_fkey".into(),
					columns: vec![
						"tenant_id".into(),
						"tenant_kind".into(),
						"owner_identity_id".into(),
					],
					referenced_table: "tenants".into(),
					referenced_columns: vec![
						"id".into(),
						"kind".into(),
						"owner_identity_id".into(),
					],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "plan_connections_personal_check".into(),
					expression: "tenant_kind = 'personal'".into(),
				},
				Constraint::Check {
					name: "plan_connections_provider_check".into(),
					expression: "provider = 'chatgpt'".into(),
				},
				Constraint::Check {
					name: "plan_connections_state_check".into(),
					expression:
						"state IN ('pending', 'active', 'needs_reconnection', 'ineligible', \
							'revoked') AND revision > 0 AND jsonb_typeof(claim_state) = 'object'"
							.into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		// The sign-in of an external harness on a person's own subscription, kept as one
		// sealed bundle. Personal for the same reason as `plan_connections`.
		.add_operation(Operation::CreateTable {
			name: "external_agent_profiles".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("tenant_kind", FieldType::Text)
					.with_not_null(true)
					.with_default(Some("'personal'::text".to_owned())),
				ColumnDefinition::new("owner_identity_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("harness", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("state", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("credential_generation", FieldType::BigInteger)
					.with_not_null(true)
					.with_default(Some("1".to_owned())),
				ColumnDefinition::new("bundle_blob_key", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("bundle_sha256", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("account_label", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("hold_state", FieldType::Jsonb)
					.with_not_null(true)
					.with_default(Some("'{}'::jsonb".to_owned())),
				ColumnDefinition::new("created_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
				ColumnDefinition::new("updated_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
			],
			constraints: vec![
				Constraint::Unique {
					name: "external_agent_profiles_harness_key".into(),
					columns: vec!["tenant_id".into(), "harness".into()],
				},
				Constraint::ForeignKey {
					name: "external_agent_profiles_tenant_fkey".into(),
					columns: vec!["tenant_id".into()],
					referenced_table: "tenants".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "external_agent_profiles_owner_fkey".into(),
					columns: vec![
						"tenant_id".into(),
						"tenant_kind".into(),
						"owner_identity_id".into(),
					],
					referenced_table: "tenants".into(),
					referenced_columns: vec![
						"id".into(),
						"kind".into(),
						"owner_identity_id".into(),
					],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "external_agent_profiles_personal_check".into(),
					expression: "tenant_kind = 'personal'".into(),
				},
				Constraint::Check {
					name: "external_agent_profiles_harness_check".into(),
					expression: "harness IN ('claude_code', 'codex', 'antigravity')".into(),
				},
				Constraint::Check {
					name: "external_agent_profiles_state_check".into(),
					expression: "state IN ('pending', 'active', 'needs_reconnection', 'revoked') \
						AND credential_generation > 0 AND jsonb_typeof(hold_state) = 'object'"
						.into(),
				},
				Constraint::Check {
					name: "external_agent_profiles_bundle_check".into(),
					expression: "(bundle_blob_key IS NULL) = (bundle_sha256 IS NULL) \
						AND (state <> 'active' OR bundle_blob_key IS NOT NULL) \
						AND (bundle_sha256 IS NULL \
						OR bundle_sha256 ~ '^(sha256:)?[0-9a-f]{64}$')"
						.into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		// An outside service the Tenant allows: where a call may go, as which account, for
		// which operations and from which Workspaces. Revocation keeps the row because
		// operations name it. The refresh columns let one process at a time spend a refresh
		// token.
		.add_operation(Operation::CreateTable {
			name: "tenant_connections".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("name", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("provider", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("account", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("destinations", FieldType::Jsonb).with_not_null(true),
				ColumnDefinition::new("operations", FieldType::Jsonb).with_not_null(true),
				ColumnDefinition::new("workspace_scope", FieldType::Jsonb)
					.with_not_null(true)
					.with_default(Some("'{\"kind\": \"all\"}'::jsonb".to_owned())),
				ColumnDefinition::new("state", FieldType::Text)
					.with_not_null(true)
					.with_default(Some("'pending'::text".to_owned())),
				ColumnDefinition::new("credential_resource", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("settings", FieldType::Jsonb)
					.with_not_null(true)
					.with_default(Some("'{}'::jsonb".to_owned())),
				ColumnDefinition::new("revision", FieldType::BigInteger)
					.with_not_null(true)
					.with_default(Some("1".to_owned())),
				ColumnDefinition::new("access_expires_at", FieldType::TimestampTz)
					.with_not_null(false),
				ColumnDefinition::new("refresh_expires_at", FieldType::TimestampTz)
					.with_not_null(false),
				ColumnDefinition::new("refresh_state", FieldType::Text)
					.with_not_null(true)
					.with_default(Some("'idle'::text".to_owned())),
				ColumnDefinition::new("refresh_generation", FieldType::BigInteger)
					.with_not_null(true)
					.with_default(Some("1".to_owned())),
				ColumnDefinition::new("refresh_owner", FieldType::Uuid).with_not_null(false),
				ColumnDefinition::new("refresh_lease_until", FieldType::TimestampTz)
					.with_not_null(false),
				ColumnDefinition::new("refresh_base_revision", FieldType::BigInteger)
					.with_not_null(false),
				ColumnDefinition::new("refresh_intent_version", FieldType::BigInteger)
					.with_not_null(false),
				ColumnDefinition::new("revoked_at", FieldType::TimestampTz).with_not_null(false),
				ColumnDefinition::new("created_by", FieldType::Uuid).with_not_null(false),
				ColumnDefinition::new("created_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
				ColumnDefinition::new("updated_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
			],
			constraints: vec![
				Constraint::Unique {
					name: "tenant_connections_tenant_id_key".into(),
					columns: vec!["tenant_id".into(), "id".into()],
				},
				Constraint::ForeignKey {
					name: "tenant_connections_tenant_fkey".into(),
					columns: vec!["tenant_id".into()],
					referenced_table: "tenants".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "tenant_connections_credential_fkey".into(),
					columns: vec!["tenant_id".into(), "credential_resource".into()],
					referenced_table: "credential_store_resources".into(),
					referenced_columns: vec!["tenant_id".into(), "resource".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "tenant_connections_created_by_fkey".into(),
					columns: vec!["created_by".into()],
					referenced_table: "identities".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "tenant_connections_state_check".into(),
					expression: "state IN ('pending', 'active', 'needs_reconnection', 'revoked') \
						AND (state = 'revoked') = (revoked_at IS NOT NULL) AND revision > 0"
						.into(),
				},
				Constraint::Check {
					name: "tenant_connections_reach_check".into(),
					expression: "name <> '' AND provider <> '' \
						AND jsonb_typeof(destinations) = 'array' AND destinations <> '[]'::jsonb \
						AND jsonb_typeof(operations) = 'array' \
						AND jsonb_typeof(settings) = 'object'"
						.into(),
				},
				// `IS NOT DISTINCT FROM` because a check passes when it comes out as null.
				Constraint::Check {
					name: "tenant_connections_workspace_scope_check".into(),
					expression: "CASE workspace_scope ->> 'kind' WHEN 'all' THEN true \
						WHEN 'selected' THEN jsonb_typeof(workspace_scope -> 'workspace_ids') \
						IS NOT DISTINCT FROM 'array' ELSE false END"
						.into(),
				},
				Constraint::Check {
					name: "tenant_connections_refresh_check".into(),
					expression: "refresh_generation > 0 AND CASE refresh_state \
						WHEN 'idle' THEN num_nonnulls(refresh_owner, refresh_lease_until, \
						refresh_base_revision, refresh_intent_version) = 0 \
						WHEN 'claimed' THEN num_nonnulls(refresh_owner, refresh_lease_until) = \
						2 AND coalesce(refresh_base_revision, 0) > 0 \
						AND refresh_intent_version IS NULL \
						WHEN 'dispatched' THEN num_nonnulls(refresh_owner, \
						refresh_lease_until) = 2 AND coalesce(refresh_base_revision, 0) > 0 \
						AND refresh_intent_version IS NOT NULL \
						WHEN 'uncertain' THEN num_nonnulls(refresh_owner, refresh_lease_until) \
						= 0 AND coalesce(refresh_base_revision, 0) > 0 \
						WHEN 'disconnecting' THEN num_nonnulls(refresh_owner, \
						refresh_lease_until, refresh_base_revision, refresh_intent_version) = \
						0 ELSE false END"
						.into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "tenant_connections".into(),
			name: "tenant_connections_live_name_key".into(),
			columns: vec!["tenant_id".into(), "name".into()],
			unique: true,
			index_type: Some(IndexType::BTree),
			where_clause: Some("revoked_at IS NULL".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "tenant_connections".into(),
			name: "tenant_connections_credential".into(),
			columns: vec!["tenant_id".into(), "credential_resource".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: Some("credential_resource IS NOT NULL".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		// Reinhardt has no operation for row security. The text is `policy::enable`.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0002_connections_policies.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0002_connections_policies.sql").into()),
		})
}
