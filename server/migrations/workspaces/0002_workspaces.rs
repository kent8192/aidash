// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0002_workspaces", "workspaces")
		.add_dependency("workspaces", "0001_workspace_scope")
		.add_dependency("identity", "0001_identities")
		.database_only(true)
		.atomic(true)
		// `tenant_id` repeats `id` so the row policy reads the same on every table. The two
		// extra keys let other tables require a kind, or a Personal Tenant of exactly this
		// owner, with an ordinary foreign key. `owner_role` never varies. It is what lets the
		// key to `tenant_members` ask for a member with the Owner's role.
		.add_operation(Operation::CreateTable {
			name: "tenants".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("slug", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("label", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("kind", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("owner_identity_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("mcp_clients_enabled", FieldType::Boolean)
					.with_not_null(true)
					.with_default(Some("true".to_owned())),
				ColumnDefinition::new("separate_image_approver", FieldType::Boolean)
					.with_not_null(true)
					.with_default(Some("false".to_owned())),
				ColumnDefinition::new("owner_role", FieldType::Text)
					.with_not_null(true)
					.with_generated(Some(GeneratedColumnDefinition::raw_sql(
						"'owner'::text",
						GeneratedStorage::Stored,
					))),
				ColumnDefinition::new("created_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
				ColumnDefinition::new("updated_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
			],
			constraints: vec![
				Constraint::Unique {
					name: "tenants_slug_key".into(),
					columns: vec!["slug".into()],
				},
				Constraint::Unique {
					name: "tenants_id_kind_key".into(),
					columns: vec!["id".into(), "kind".into()],
				},
				Constraint::Unique {
					name: "tenants_id_kind_owner_key".into(),
					columns: vec!["id".into(), "kind".into(), "owner_identity_id".into()],
				},
				Constraint::ForeignKey {
					name: "tenants_owner_fkey".into(),
					columns: vec!["owner_identity_id".into()],
					referenced_table: "identities".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "tenants_scope_check".into(),
					expression: "tenant_id = id".into(),
				},
				Constraint::Check {
					name: "tenants_kind_check".into(),
					expression: "kind IN ('personal', 'shared') AND (kind = 'shared' OR (mcp_clients_enabled AND NOT separate_image_approver))"
						.into(),
				},
				Constraint::Check {
					name: "tenants_slug_check".into(),
					expression: "slug ~ '^[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?$' AND label <> ''"
						.into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "tenants".into(),
			name: "tenants_personal_owner_key".into(),
			columns: vec!["owner_identity_id".into()],
			unique: true,
			index_type: Some(IndexType::BTree),
			where_clause: Some("kind = 'personal'".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "tenants".into(),
			name: "tenants_scope".into(),
			columns: vec!["tenant_id".into()],
			unique: true,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateTable {
			name: "tenant_members".into(),
			columns: vec![
				ColumnDefinition::new("tenant_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("identity_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("role", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("joined_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
			],
			constraints: vec![
				Constraint::PrimaryKey {
					name: "tenant_members_pkey".into(),
					columns: vec!["tenant_id".into(), "identity_id".into()],
				},
				Constraint::Unique {
					name: "tenant_members_role_key".into(),
					columns: vec!["tenant_id".into(), "identity_id".into(), "role".into()],
				},
				Constraint::ForeignKey {
					name: "tenant_members_tenant_fkey".into(),
					columns: vec!["tenant_id".into()],
					referenced_table: "tenants".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "tenant_members_identity_fkey".into(),
					columns: vec!["identity_id".into()],
					referenced_table: "identities".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "tenant_members_role_check".into(),
					expression: "role IN ('owner', 'admin', 'member')".into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "tenant_members".into(),
			name: "tenant_members_identity".into(),
			columns: vec!["identity_id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		// The named Owner is always a member with that role, so a Tenant never loses its last
		// one. Checked at commit, because the two rows are written together.
		.add_operation(Operation::AddConstraintDefinition {
			table: "tenants".into(),
			constraint: Constraint::ForeignKey {
				name: "tenants_owner_member_fkey".into(),
				columns: vec!["id".into(), "owner_identity_id".into(), "owner_role".into()],
				referenced_table: "tenant_members".into(),
				referenced_columns: vec!["tenant_id".into(), "identity_id".into(), "role".into()],
				on_delete: ForeignKeyAction::NoAction,
				on_update: ForeignKeyAction::NoAction,
				deferrable: Some(DeferrableOption::Deferred),
			},
		})
		// Only a Shared Tenant can invite, and whoever invites accepts first that the whole
		// history becomes readable. `workspace_ids` are the Restricted Workspaces that the
		// invitation opens besides the Open ones.
		.add_operation(Operation::CreateTable {
			name: "tenant_invitations".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("tenant_kind", FieldType::Text)
					.with_not_null(true)
					.with_default(Some("'shared'::text".to_owned())),
				ColumnDefinition::new("token_hash", FieldType::Bytea).with_not_null(true),
				ColumnDefinition::new("role", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("workspace_ids", FieldType::Jsonb)
					.with_not_null(true)
					.with_default(Some("'[]'::jsonb".to_owned())),
				ColumnDefinition::new("invited_by", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("history_disclosure_accepted", FieldType::Boolean)
					.with_not_null(true),
				ColumnDefinition::new("expires_at", FieldType::TimestampTz).with_not_null(true),
				ColumnDefinition::new("accepted_by", FieldType::Uuid).with_not_null(false),
				ColumnDefinition::new("accepted_at", FieldType::TimestampTz).with_not_null(false),
				ColumnDefinition::new("revoked_at", FieldType::TimestampTz).with_not_null(false),
				ColumnDefinition::new("created_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
			],
			constraints: vec![
				Constraint::Unique {
					name: "tenant_invitations_token_hash_key".into(),
					columns: vec!["token_hash".into()],
				},
				Constraint::ForeignKey {
					name: "tenant_invitations_tenant_fkey".into(),
					columns: vec!["tenant_id".into()],
					referenced_table: "tenants".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "tenant_invitations_kind_fkey".into(),
					columns: vec!["tenant_id".into(), "tenant_kind".into()],
					referenced_table: "tenants".into(),
					referenced_columns: vec!["id".into(), "kind".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "tenant_invitations_invited_by_fkey".into(),
					columns: vec!["invited_by".into()],
					referenced_table: "identities".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "tenant_invitations_accepted_by_fkey".into(),
					columns: vec!["accepted_by".into()],
					referenced_table: "identities".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "tenant_invitations_shared_check".into(),
					expression: "tenant_kind = 'shared'".into(),
				},
				Constraint::Check {
					name: "tenant_invitations_role_check".into(),
					expression: "role IN ('admin', 'member')".into(),
				},
				Constraint::Check {
					name: "tenant_invitations_disclosure_check".into(),
					expression: "history_disclosure_accepted".into(),
				},
				Constraint::Check {
					name: "tenant_invitations_state_check".into(),
					expression:
						"(accepted_by IS NULL) = (accepted_at IS NULL) AND (accepted_at IS NULL \
							OR revoked_at IS NULL) AND expires_at > created_at \
							AND octet_length(token_hash) = 32 \
							AND jsonb_typeof(workspace_ids) = 'array'"
							.into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "tenant_invitations".into(),
			name: "tenant_invitations_recent".into(),
			columns: vec!["tenant_id".into(), "created_at".into(), "id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		// `workspace_id` repeats `id`, as `tenants.tenant_id` does. The key on both ids lets a
		// row of a Workspace name a row of the same Tenant and of no other.
		.add_operation(Operation::CreateTable {
			name: "workspaces".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("workspace_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("tenant_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("slug", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("label", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("access_mode", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("created_by", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("dreaming_enabled", FieldType::Boolean).with_not_null(true),
				ColumnDefinition::new("network", FieldType::Jsonb)
					.with_not_null(true)
					.with_default(Some(
						"'{\"allow_all\": true, \"hosts\": []}'::jsonb".to_owned(),
					)),
				ColumnDefinition::new("created_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
				ColumnDefinition::new("updated_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
			],
			constraints: vec![
				Constraint::Unique {
					name: "workspaces_slug_key".into(),
					columns: vec!["tenant_id".into(), "slug".into()],
				},
				Constraint::Unique {
					name: "workspaces_tenant_id_key".into(),
					columns: vec!["tenant_id".into(), "id".into()],
				},
				Constraint::ForeignKey {
					name: "workspaces_tenant_fkey".into(),
					columns: vec!["tenant_id".into()],
					referenced_table: "tenants".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "workspaces_created_by_fkey".into(),
					columns: vec!["created_by".into()],
					referenced_table: "identities".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "workspaces_scope_check".into(),
					expression: "workspace_id = id".into(),
				},
				Constraint::Check {
					name: "workspaces_access_mode_check".into(),
					expression: "access_mode IN ('open', 'restricted')".into(),
				},
				Constraint::Check {
					name: "workspaces_slug_check".into(),
					expression: "slug ~ '^[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?$' AND label <> ''"
						.into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "workspaces".into(),
			name: "workspaces_scope".into(),
			columns: vec!["workspace_id".into()],
			unique: true,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		// Who was added to a Workspace. Only a Restricted one asks this table: an Open one is
		// open to every member of its Tenant. The key to `tenant_members` ends a person's
		// memberships here together with the one in the Tenant.
		.add_operation(Operation::CreateTable {
			name: "workspace_members".into(),
			columns: vec![
				ColumnDefinition::new("workspace_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("tenant_id", FieldType::Uuid)
					.with_not_null(true)
					.with_default(Some("public.aidash_scope_tenant()".to_owned())),
				ColumnDefinition::new("identity_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("added_by", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("history_disclosure_accepted", FieldType::Boolean)
					.with_not_null(true),
				ColumnDefinition::new("admin_self_join", FieldType::Boolean)
					.with_not_null(true)
					.with_default(Some("false".to_owned())),
				ColumnDefinition::new("joined_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
			],
			constraints: vec![
				Constraint::PrimaryKey {
					name: "workspace_members_pkey".into(),
					columns: vec!["workspace_id".into(), "identity_id".into()],
				},
				Constraint::ForeignKey {
					name: "workspace_members_workspace_fkey".into(),
					columns: vec!["workspace_id".into()],
					referenced_table: "workspaces".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "workspace_members_workspace_tenant_fkey".into(),
					columns: vec!["tenant_id".into(), "workspace_id".into()],
					referenced_table: "workspaces".into(),
					referenced_columns: vec!["tenant_id".into(), "id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "workspace_members_tenant_member_fkey".into(),
					columns: vec!["tenant_id".into(), "identity_id".into()],
					referenced_table: "tenant_members".into(),
					referenced_columns: vec!["tenant_id".into(), "identity_id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "workspace_members_identity_fkey".into(),
					columns: vec!["identity_id".into()],
					referenced_table: "identities".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "workspace_members_added_by_fkey".into(),
					columns: vec!["added_by".into()],
					referenced_table: "identities".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "workspace_members_disclosure_check".into(),
					expression: "history_disclosure_accepted".into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "workspace_members".into(),
			name: "workspace_members_tenant_member".into(),
			columns: vec!["tenant_id".into(), "identity_id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		// Reinhardt has no operation for functions or triggers.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0002_workspaces_guards.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0002_workspaces_guards.sql").into()),
		})
		// Reinhardt has no operation for row security. The text is `policy::enable`.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0002_workspaces_policies.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0002_workspaces_policies.sql").into()),
		})
}
