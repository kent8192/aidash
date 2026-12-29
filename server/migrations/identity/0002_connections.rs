// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0002_connections", "identity")
		.add_dependency("identity", "0001_identities")
		.add_dependency("workspaces", "0002_workspaces")
		.database_only(true)
		.atomic(true)
		// A secret of the credential store. Version numbers come from `next_version`, so a
		// deleted number is never reused. A row with a `secret_id` is a Workspace Secret,
		// which a person can write and never read back, and which only its `hosts` receive.
		// It is pending until `pinned_version` is set and deleted once `retired_at` is.
		.add_operation(Operation::CreateTable {
			name: "credential_store_resources".into(),
			columns: vec![
				ColumnDefinition::new("resource", FieldType::Text)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("workspace_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("next_version", FieldType::BigInteger)
					.with_not_null(true)
					.with_default(Some("1".to_owned())),
				ColumnDefinition::new("secret_id", FieldType::Uuid).with_not_null(false),
				ColumnDefinition::new("name", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("hosts", FieldType::Array(Box::new(FieldType::Text)))
					.with_not_null(false),
				ColumnDefinition::new("fingerprint", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("last4", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("pinned_version", FieldType::Text).with_not_null(false),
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
				Constraint::Unique {
					name: "credential_store_resources_workspace_resource_key".into(),
					columns: vec!["workspace_id".into(), "resource".into()],
				},
				Constraint::Unique {
					name: "credential_store_resources_secret_id_key".into(),
					columns: vec!["secret_id".into()],
				},
				Constraint::ForeignKey {
					name: "credential_store_resources_workspace_fkey".into(),
					columns: vec!["workspace_id".into()],
					referenced_table: "workspaces".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "credential_store_resources_counter_check".into(),
					expression: "next_version > 0 AND revision > 0".into(),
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
				Constraint::Check {
					name: "credential_store_resources_pin_check".into(),
					expression:
						"pinned_version IS NULL OR (pinned_version ~ '/versions/[1-9][0-9]*$' \
							AND left(pinned_version, length(resource) + 10) = resource || \
							'/versions/')"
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
			columns: vec!["workspace_id".into(), "name".into()],
			unique: true,
			index_type: Some(IndexType::BTree),
			where_clause: Some("name IS NOT NULL AND retired_at IS NULL".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		// One AES-256-GCM sealed value. Its additional data names the Workspace, the
		// resource and the version, so a copied row does not open anywhere else.
		.add_operation(Operation::CreateTable {
			name: "credential_store_versions".into(),
			columns: vec![
				ColumnDefinition::new("resource", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("version", FieldType::BigInteger).with_not_null(true),
				ColumnDefinition::new("workspace_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("key_id", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("algorithm", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("nonce", FieldType::Bytea).with_not_null(true),
				ColumnDefinition::new("ciphertext", FieldType::Bytea).with_not_null(true),
				ColumnDefinition::new("state", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("created_at", FieldType::TimestampTz).with_not_null(true),
				ColumnDefinition::new("disabled_at", FieldType::TimestampTz).with_not_null(false),
			],
			constraints: vec![
				Constraint::PrimaryKey {
					name: "credential_store_versions_pkey".into(),
					columns: vec!["resource".into(), "version".into()],
				},
				Constraint::ForeignKey {
					name: "credential_store_versions_workspace_fkey".into(),
					columns: vec!["workspace_id".into()],
					referenced_table: "workspaces".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "credential_store_versions_resource_fkey".into(),
					columns: vec!["workspace_id".into(), "resource".into()],
					referenced_table: "credential_store_resources".into(),
					referenced_columns: vec!["workspace_id".into(), "resource".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "credential_store_versions_state_check".into(),
					expression: "version > 0 AND state IN ('enabled', 'disabled') \
						AND (state <> 'disabled' OR disabled_at IS NOT NULL) \
						AND octet_length(nonce) = 12"
						.into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "credential_store_versions".into(),
			name: "credential_store_versions_resource".into(),
			columns: vec!["workspace_id".into(), "resource".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		// A person's ChatGPT plan. The key through `workspaces(id, kind, owner)` admits it
		// only in that person's own Personal Workspace, so a Shared Workspace cannot fall
		// back to it. The refresh columns let one process at a time spend a refresh token.
		.add_operation(Operation::CreateTable {
			name: "plan_connections".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("workspace_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("workspace_kind", FieldType::Text)
					.with_not_null(true)
					.with_default(Some("'personal'::text".to_owned())),
				ColumnDefinition::new("owner_identity_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("provider", FieldType::Text)
					.with_not_null(true)
					.with_default(Some("'chatgpt'::text".to_owned())),
				ColumnDefinition::new("account", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("client_id", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("state", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("secret_resource", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("pinned_version", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("access_expires_at", FieldType::TimestampTz)
					.with_not_null(true),
				ColumnDefinition::new("refresh_expires_at", FieldType::TimestampTz)
					.with_not_null(true),
				ColumnDefinition::new("earliest_refresh_at", FieldType::TimestampTz)
					.with_not_null(false),
				ColumnDefinition::new("refreshed_at", FieldType::TimestampTz).with_not_null(false),
				ColumnDefinition::new("connected_at", FieldType::TimestampTz).with_not_null(true),
				ColumnDefinition::new("revision", FieldType::BigInteger)
					.with_not_null(true)
					.with_default(Some("1".to_owned())),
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
				ColumnDefinition::new("refresh_intent_version", FieldType::Text)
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
					name: "plan_connections_owner_provider_key".into(),
					columns: vec![
						"workspace_id".into(),
						"owner_identity_id".into(),
						"provider".into(),
					],
				},
				Constraint::ForeignKey {
					name: "plan_connections_workspace_fkey".into(),
					columns: vec!["workspace_id".into()],
					referenced_table: "workspaces".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "plan_connections_owner_fkey".into(),
					columns: vec![
						"workspace_id".into(),
						"workspace_kind".into(),
						"owner_identity_id".into(),
					],
					referenced_table: "workspaces".into(),
					referenced_columns: vec![
						"id".into(),
						"kind".into(),
						"owner_identity_id".into(),
					],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "plan_connections_secret_fkey".into(),
					columns: vec!["workspace_id".into(), "secret_resource".into()],
					referenced_table: "credential_store_resources".into(),
					referenced_columns: vec!["workspace_id".into(), "resource".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "plan_connections_personal_check".into(),
					expression: "workspace_kind = 'personal'".into(),
				},
				Constraint::Check {
					name: "plan_connections_provider_check".into(),
					expression: "provider = 'chatgpt'".into(),
				},
				Constraint::Check {
					name: "plan_connections_state_check".into(),
					expression: "state IN ('active', 'needs_reconnection', 'ineligible') \
						AND (state <> 'active' OR pinned_version IS NOT NULL) AND revision > 0"
						.into(),
				},
				Constraint::Check {
					name: "plan_connections_pin_check".into(),
					expression:
						"pinned_version IS NULL OR (pinned_version ~ '/versions/[1-9][0-9]*$' \
							AND left(pinned_version, length(secret_resource) + 10) = \
							secret_resource || '/versions/')"
							.into(),
				},
				Constraint::Check {
					name: "plan_connections_refresh_check".into(),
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
						WHEN 'ending' THEN num_nonnulls(refresh_owner, refresh_lease_until) = \
						2 AND coalesce(refresh_base_revision, 0) > 0 ELSE false END"
						.into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		// An outside service the Owner allows: where a call may go, as which account and
		// for which operations. Revocation keeps the row because operations name it. The
		// refresh columns are those of `plan_connections`.
		.add_operation(Operation::CreateTable {
			name: "workspace_connections".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("workspace_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("name", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("kind", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("account", FieldType::Text).with_not_null(false),
				ColumnDefinition::new(
					"allowed_destinations",
					FieldType::Array(Box::new(FieldType::Text)),
				)
				.with_not_null(true),
				ColumnDefinition::new(
					"allowed_operations",
					FieldType::Array(Box::new(FieldType::Text)),
				)
				.with_not_null(true),
				ColumnDefinition::new("secret_resource", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("pinned_version", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("settings", FieldType::Jsonb)
					.with_not_null(true)
					.with_default(Some("'{}'::jsonb".to_owned())),
				ColumnDefinition::new("state", FieldType::Text)
					.with_not_null(true)
					.with_default(Some("'pending'::text".to_owned())),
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
				ColumnDefinition::new("refresh_intent_version", FieldType::Text)
					.with_not_null(false),
				ColumnDefinition::new("created_by", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("created_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
				ColumnDefinition::new("updated_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
				ColumnDefinition::new("revoked_at", FieldType::TimestampTz).with_not_null(false),
			],
			constraints: vec![
				Constraint::Unique {
					name: "workspace_connections_workspace_id_key".into(),
					columns: vec!["workspace_id".into(), "id".into()],
				},
				Constraint::ForeignKey {
					name: "workspace_connections_workspace_fkey".into(),
					columns: vec!["workspace_id".into()],
					referenced_table: "workspaces".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "workspace_connections_secret_fkey".into(),
					columns: vec!["workspace_id".into(), "secret_resource".into()],
					referenced_table: "credential_store_resources".into(),
					referenced_columns: vec!["workspace_id".into(), "resource".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "workspace_connections_created_by_fkey".into(),
					columns: vec!["created_by".into()],
					referenced_table: "identities".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "workspace_connections_state_check".into(),
					expression: "state IN ('pending', 'active', 'needs_reconnection', 'revoked') \
						AND (state = 'revoked') = (revoked_at IS NOT NULL) AND revision > 0"
						.into(),
				},
				Constraint::Check {
					name: "workspace_connections_scope_check".into(),
					expression:
						"name <> '' AND kind <> '' AND cardinality(allowed_destinations) >= 1 \
							AND array_position(allowed_destinations, NULL) IS NULL \
							AND array_position(allowed_operations, NULL) IS NULL"
							.into(),
				},
				Constraint::Check {
					name: "workspace_connections_settings_check".into(),
					expression: "jsonb_typeof(settings) = 'object'".into(),
				},
				Constraint::Check {
					name: "workspace_connections_secret_check".into(),
					expression: "pinned_version IS NULL OR secret_resource IS NOT NULL".into(),
				},
				Constraint::Check {
					name: "workspace_connections_pin_check".into(),
					expression:
						"pinned_version IS NULL OR (pinned_version ~ '/versions/[1-9][0-9]*$' \
							AND left(pinned_version, length(secret_resource) + 10) = \
							secret_resource || '/versions/')"
							.into(),
				},
				Constraint::Check {
					name: "workspace_connections_refresh_check".into(),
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
			table: "workspace_connections".into(),
			name: "workspace_connections_live_name_key".into(),
			columns: vec!["workspace_id".into(), "name".into()],
			unique: true,
			index_type: Some(IndexType::BTree),
			where_clause: Some("revoked_at IS NULL".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "workspace_connections".into(),
			name: "workspace_connections_secret".into(),
			columns: vec!["workspace_id".into(), "secret_resource".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: Some("secret_resource IS NOT NULL".into()),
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
