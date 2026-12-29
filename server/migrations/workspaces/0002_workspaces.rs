// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0002_workspaces", "workspaces")
		.add_dependency("workspaces", "0001_workspace_scope")
		.add_dependency("identity", "0001_identities")
		.database_only(true)
		.atomic(true)
		// `workspace_id` repeats `id` so the row policy reads the same on every table.
		// The two extra keys let other tables require a kind, or a Personal Workspace of
		// exactly this owner, with an ordinary foreign key.
		.add_operation(Operation::CreateTable {
			name: "workspaces".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("workspace_id", FieldType::Uuid)
					.with_not_null(true)
					.with_generated(Some(GeneratedColumnDefinition::raw_sql(
						"id",
						GeneratedStorage::Stored,
					))),
				ColumnDefinition::new("slug", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("label", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("kind", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("owner_identity_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("dreaming_enabled", FieldType::Boolean).with_not_null(true),
				ColumnDefinition::new("monthly_budget_nanocredits", FieldType::BigInteger)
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
					name: "workspaces_slug_key".into(),
					columns: vec!["slug".into()],
				},
				Constraint::Unique {
					name: "workspaces_id_kind_key".into(),
					columns: vec!["id".into(), "kind".into()],
				},
				Constraint::Unique {
					name: "workspaces_id_kind_owner_key".into(),
					columns: vec!["id".into(), "kind".into(), "owner_identity_id".into()],
				},
				Constraint::ForeignKey {
					name: "workspaces_owner_fkey".into(),
					columns: vec!["owner_identity_id".into()],
					referenced_table: "identities".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "workspaces_kind_check".into(),
					expression: "kind IN ('personal', 'shared')".into(),
				},
				Constraint::Check {
					name: "workspaces_slug_check".into(),
					expression: "slug ~ '^[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?$' AND label <> ''"
						.into(),
				},
				Constraint::Check {
					name: "workspaces_budget_check".into(),
					expression: "monthly_budget_nanocredits >= 0".into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "workspaces".into(),
			name: "workspaces_personal_owner_key".into(),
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
		// A Personal Workspace holds its Owner and nobody else, and every Workspace has
		// at most one Owner.
		.add_operation(Operation::CreateTable {
			name: "workspace_members".into(),
			columns: vec![
				ColumnDefinition::new("workspace_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("identity_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("workspace_kind", FieldType::Text)
					.with_not_null(true)
					.with_default(Some("'shared'::text".to_owned())),
				ColumnDefinition::new("role", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("created_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
				ColumnDefinition::new("updated_at", FieldType::TimestampTz)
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
					name: "workspace_members_kind_fkey".into(),
					columns: vec!["workspace_id".into(), "workspace_kind".into()],
					referenced_table: "workspaces".into(),
					referenced_columns: vec!["id".into(), "kind".into()],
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
				Constraint::Check {
					name: "workspace_members_role_check".into(),
					expression: "role IN ('owner', 'member')".into(),
				},
				Constraint::Check {
					name: "workspace_members_personal_check".into(),
					expression: "workspace_kind = 'shared' OR role = 'owner'".into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "workspace_members".into(),
			name: "workspace_members_one_owner".into(),
			columns: vec!["workspace_id".into()],
			unique: true,
			index_type: Some(IndexType::BTree),
			where_clause: Some("role = 'owner'".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "workspace_members".into(),
			name: "workspace_members_identity".into(),
			columns: vec!["identity_id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		// The Owner is always a member. Checked at commit, because the two rows are
		// written together.
		.add_operation(Operation::AddConstraintDefinition {
			table: "workspaces".into(),
			constraint: Constraint::ForeignKey {
				name: "workspaces_owner_member_fkey".into(),
				columns: vec!["id".into(), "owner_identity_id".into()],
				referenced_table: "workspace_members".into(),
				referenced_columns: vec!["workspace_id".into(), "identity_id".into()],
				on_delete: ForeignKeyAction::NoAction,
				on_update: ForeignKeyAction::NoAction,
				deferrable: Some(DeferrableOption::Deferred),
			},
		})
		// Only a Shared Workspace can invite. Both people accept that the whole history
		// becomes readable: the Owner before the row exists, the invitee before it is used.
		.add_operation(Operation::CreateTable {
			name: "workspace_invitations".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("workspace_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("workspace_kind", FieldType::Text)
					.with_not_null(true)
					.with_default(Some("'shared'::text".to_owned())),
				ColumnDefinition::new("invited_by", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("invitee_email_or_subject", FieldType::Text)
					.with_not_null(true),
				ColumnDefinition::new("token_hash", FieldType::Bytea).with_not_null(true),
				ColumnDefinition::new("owner_history_disclosure_accepted", FieldType::Boolean)
					.with_not_null(true),
				ColumnDefinition::new("invitee_history_disclosure_accepted", FieldType::Boolean)
					.with_not_null(true)
					.with_default(Some("false".to_owned())),
				ColumnDefinition::new("accepted_by", FieldType::Uuid).with_not_null(false),
				ColumnDefinition::new("accepted_at", FieldType::TimestampTz).with_not_null(false),
				ColumnDefinition::new("expires_at", FieldType::TimestampTz).with_not_null(true),
				ColumnDefinition::new("revoked_at", FieldType::TimestampTz).with_not_null(false),
				ColumnDefinition::new("created_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
				ColumnDefinition::new("updated_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
			],
			constraints: vec![
				Constraint::Unique {
					name: "workspace_invitations_token_hash_key".into(),
					columns: vec!["token_hash".into()],
				},
				Constraint::ForeignKey {
					name: "workspace_invitations_workspace_fkey".into(),
					columns: vec!["workspace_id".into()],
					referenced_table: "workspaces".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "workspace_invitations_kind_fkey".into(),
					columns: vec!["workspace_id".into(), "workspace_kind".into()],
					referenced_table: "workspaces".into(),
					referenced_columns: vec!["id".into(), "kind".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "workspace_invitations_invited_by_fkey".into(),
					columns: vec!["invited_by".into()],
					referenced_table: "identities".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "workspace_invitations_accepted_by_fkey".into(),
					columns: vec!["accepted_by".into()],
					referenced_table: "identities".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "workspace_invitations_shared_check".into(),
					expression: "workspace_kind = 'shared'".into(),
				},
				Constraint::Check {
					name: "workspace_invitations_owner_disclosure_check".into(),
					expression: "owner_history_disclosure_accepted".into(),
				},
				Constraint::Check {
					name: "workspace_invitations_invitee_disclosure_check".into(),
					expression: "accepted_by IS NULL OR invitee_history_disclosure_accepted".into(),
				},
				Constraint::Check {
					name: "workspace_invitations_state_check".into(),
					expression:
						"(accepted_by IS NULL) = (accepted_at IS NULL) AND (accepted_at IS NULL \
							OR revoked_at IS NULL) AND expires_at > created_at \
							AND octet_length(token_hash) = 32 AND invitee_email_or_subject <> ''"
							.into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "workspace_invitations".into(),
			name: "workspace_invitations_recent".into(),
			columns: vec!["workspace_id".into(), "created_at".into(), "id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		// Reinhardt has no operation for triggers.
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
