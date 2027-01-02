// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0004_execution_environments", "registry")
		.add_dependency("registry", "0003_configurator")
		.add_dependency("workspaces", "0002_workspaces")
		.database_only(true)
		.atomic(true)
		// Deployment-wide minimum dependency policy (ADR 0295). Global singleton row managed via
		// Host Access CLI; read-only for Tenants.
		.add_operation(Operation::CreateTable {
			name: "deployment_dependency_policy".into(),
			columns: vec![
				ColumnDefinition::new("singleton", FieldType::Integer)
					.with_not_null(true)
					.with_primary_key(true)
					.with_default(Some("1".to_owned())),
				ColumnDefinition::new("policy", FieldType::Jsonb)
					.with_not_null(true)
					.with_default(Some("'{}'::jsonb".to_owned())),
				ColumnDefinition::new("revision", FieldType::BigInteger)
					.with_not_null(true)
					.with_default(Some("0".to_owned())),
				ColumnDefinition::new("updated_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
			],
			constraints: vec![Constraint::Check {
				name: "deployment_dependency_policy_check".into(),
				expression: "singleton = 1 AND revision >= 0 AND jsonb_typeof(policy) = 'object'"
					.into(),
			}],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		// Deployment-wide image withdrawals (official and custom digests). Malware withdrawals are
		// permanent and can never be reinstated.
		.add_operation(Operation::CreateTable {
			name: "image_withdrawals".into(),
			columns: vec![
				ColumnDefinition::new("digest", FieldType::Text)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("kind", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("reason", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("grace_until", FieldType::TimestampTz).with_not_null(false),
				ColumnDefinition::new("successor_digest", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("withdrawn_by", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("withdrawn_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
				ColumnDefinition::new("reinstated_at", FieldType::TimestampTz).with_not_null(false),
			],
			constraints: vec![Constraint::Check {
				name: "image_withdrawals_check".into(),
				expression: "digest ~ '^sha256:[0-9a-f]{64}$' AND kind IN ('retired', 'emergency', \
					'malware') AND reason <> '' AND withdrawn_by <> '' AND \
					(kind = 'retired') = (grace_until IS NOT NULL) AND \
					(kind <> 'malware' OR reinstated_at IS NULL)"
					.into(),
			}],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		// Shared policy-free inspection evidence for public OCI image digests (only when every
		// fetch succeeded anonymously without credentials).
		.add_operation(Operation::CreateTable {
			name: "public_image_inspections".into(),
			columns: vec![
				ColumnDefinition::new("digest", FieldType::Text)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("advisories_version", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("rules_version", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("scan_verdict", FieldType::Text)
					.with_not_null(true)
					.with_default(Some("'not_scanned'::text".to_owned())),
				ColumnDefinition::new("evidence", FieldType::Jsonb)
					.with_not_null(true)
					.with_default(Some("'{}'::jsonb".to_owned())),
				ColumnDefinition::new("sbom_keys", FieldType::Jsonb)
					.with_not_null(true)
					.with_default(Some("'{}'::jsonb".to_owned())),
				ColumnDefinition::new("matched_at", FieldType::TimestampTz).with_not_null(false),
				ColumnDefinition::new("scanned_at", FieldType::TimestampTz).with_not_null(false),
				ColumnDefinition::new("claimed_until", FieldType::TimestampTz).with_not_null(false),
				ColumnDefinition::new("created_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
				ColumnDefinition::new("updated_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
			],
			constraints: vec![Constraint::Check {
				name: "public_image_inspections_check".into(),
				expression: "digest ~ '^sha256:[0-9a-f]{64}$' AND scan_verdict IN ('not_scanned', \
					'clean', 'malware', 'incomplete') AND jsonb_typeof(evidence) = 'object' AND \
					jsonb_typeof(sbom_keys) = 'object'"
					.into(),
			}],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "public_image_inspections".into(),
			name: "public_image_inspections_due".into(),
			columns: vec!["matched_at".into(), "digest".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		// Per-Tenant tightening of the dependency policy.
		.add_operation(Operation::CreateTable {
			name: "tenant_dependency_policies".into(),
			columns: vec![
				ColumnDefinition::new("tenant_id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("policy", FieldType::Jsonb)
					.with_not_null(true)
					.with_default(Some("'{}'::jsonb".to_owned())),
				ColumnDefinition::new("revision", FieldType::BigInteger)
					.with_not_null(true)
					.with_default(Some("0".to_owned())),
				ColumnDefinition::new("updated_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
			],
			constraints: vec![
				Constraint::ForeignKey {
					name: "tenant_dependency_policies_tenant_fkey".into(),
					columns: vec!["tenant_id".into()],
					referenced_table: "tenants".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "tenant_dependency_policies_check".into(),
					expression: "revision >= 0 AND jsonb_typeof(policy) = 'object'".into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		// Scoped, expiring dependency policy exceptions (max 90 days).
		.add_operation(Operation::CreateTable {
			name: "tenant_dependency_exceptions".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("rule", FieldType::Jsonb).with_not_null(true),
				ColumnDefinition::new("scope", FieldType::Jsonb).with_not_null(true),
				ColumnDefinition::new("reason", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("approved_by", FieldType::Jsonb).with_not_null(true),
				ColumnDefinition::new("approved_at", FieldType::TimestampTz).with_not_null(true),
				ColumnDefinition::new("expires_at", FieldType::TimestampTz).with_not_null(true),
				ColumnDefinition::new("revoked_at", FieldType::TimestampTz).with_not_null(false),
				ColumnDefinition::new("revoked_by", FieldType::Jsonb).with_not_null(false),
			],
			constraints: vec![
				Constraint::ForeignKey {
					name: "tenant_dependency_exceptions_tenant_fkey".into(),
					columns: vec!["tenant_id".into()],
					referenced_table: "tenants".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "tenant_dependency_exceptions_check".into(),
					expression: "reason <> '' AND expires_at > approved_at AND \
						expires_at <= approved_at + interval '90 days' AND \
						jsonb_typeof(rule) = 'object' AND jsonb_typeof(scope) = 'object' AND \
						jsonb_typeof(approved_by) = 'object'"
						.into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "tenant_dependency_exceptions".into(),
			name: "tenant_dependency_exceptions_tenant".into(),
			columns: vec!["tenant_id".into(), "expires_at".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		// Custom OCI images registered in the Tenant Registry.
		.add_operation(Operation::CreateTable {
			name: "tenant_images".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("name", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("source", FieldType::Jsonb).with_not_null(true),
				ColumnDefinition::new("digest", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("stored_reference", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("platforms", FieldType::Jsonb)
					.with_not_null(true)
					.with_default(Some("'[]'::jsonb".to_owned())),
				ColumnDefinition::new("size_bytes", FieldType::BigInteger)
					.with_not_null(true)
					.with_default(Some("0".to_owned())),
				ColumnDefinition::new("is_public", FieldType::Boolean)
					.with_not_null(true)
					.with_default(Some("false".to_owned())),
				ColumnDefinition::new("status", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("status_detail", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("decision", FieldType::Jsonb).with_not_null(false),
				ColumnDefinition::new("evaluated_at", FieldType::TimestampTz).with_not_null(false),
				ColumnDefinition::new("withdrawal", FieldType::Jsonb).with_not_null(false),
				ColumnDefinition::new("approve_for", FieldType::Jsonb)
					.with_not_null(true)
					.with_default(Some("'[]'::jsonb".to_owned())),
				ColumnDefinition::new("registered_by", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("import_attempts", FieldType::Integer)
					.with_not_null(true)
					.with_default(Some("0".to_owned())),
				ColumnDefinition::new("import_lease_until", FieldType::TimestampTz)
					.with_not_null(false),
				ColumnDefinition::new("import_next_attempt_at", FieldType::TimestampTz)
					.with_not_null(false),
				ColumnDefinition::new("created_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
				ColumnDefinition::new("last_used_at", FieldType::TimestampTz).with_not_null(false),
				ColumnDefinition::new("removed_at", FieldType::TimestampTz).with_not_null(false),
				ColumnDefinition::new("bytes_deleted_at", FieldType::TimestampTz)
					.with_not_null(false),
			],
			constraints: vec![
				Constraint::Unique {
					name: "tenant_images_tenant_id_key".into(),
					columns: vec!["tenant_id".into(), "id".into()],
				},
				Constraint::ForeignKey {
					name: "tenant_images_tenant_fkey".into(),
					columns: vec!["tenant_id".into()],
					referenced_table: "tenants".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "tenant_images_registered_by_fkey".into(),
					columns: vec!["registered_by".into()],
					referenced_table: "identities".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "tenant_images_check".into(),
					expression: "name <> '' AND size_bytes >= 0 AND import_attempts >= 0 AND \
						status IN ('importing', 'held', 'inspecting', 'ready', 'failed', 'rejected') \
						AND (digest IS NULL OR digest ~ '^sha256:[0-9a-f]{64}$') AND \
						jsonb_typeof(source) = 'object' AND jsonb_typeof(platforms) = 'array' AND \
						jsonb_typeof(approve_for) = 'array'"
						.into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "tenant_images".into(),
			name: "tenant_images_active_name_digest_key".into(),
			columns: vec!["tenant_id".into(), "name".into(), "digest".into()],
			unique: true,
			index_type: Some(IndexType::BTree),
			where_clause: Some("removed_at IS NULL AND digest IS NOT NULL".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "tenant_images".into(),
			name: "tenant_images_import_due".into(),
			columns: vec![
				"status".into(),
				"import_next_attempt_at".into(),
				"id".into(),
			],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: Some("status IN ('importing', 'held') AND removed_at IS NULL".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "tenant_images".into(),
			name: "tenant_images_digest".into(),
			columns: vec!["digest".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: Some("digest IS NOT NULL".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "tenant_images".into(),
			name: "tenant_images_tenant".into(),
			columns: vec!["tenant_id".into(), "created_at".into(), "id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		// Per-Workspace approval of an exact custom image digest (WorkspaceOwned!).
		.add_operation(Operation::CreateTable {
			name: "workspace_image_approvals".into(),
			columns: vec![
				ColumnDefinition::new("workspace_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("tenant_id", FieldType::Uuid)
					.with_not_null(true)
					.with_default(Some("public.aidash_scope_tenant()".to_owned())),
				ColumnDefinition::new("image_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("digest", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("approved_by", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("acknowledged", FieldType::Jsonb)
					.with_not_null(true)
					.with_default(Some("'[]'::jsonb".to_owned())),
				ColumnDefinition::new("approved_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
				ColumnDefinition::new("withdrawn_at", FieldType::TimestampTz).with_not_null(false),
			],
			constraints: vec![
				Constraint::PrimaryKey {
					name: "workspace_image_approvals_pkey".into(),
					columns: vec!["workspace_id".into(), "image_id".into()],
				},
				Constraint::ForeignKey {
					name: "workspace_image_approvals_workspace_fkey".into(),
					columns: vec!["workspace_id".into()],
					referenced_table: "workspaces".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "workspace_image_approvals_workspace_tenant_fkey".into(),
					columns: vec!["tenant_id".into(), "workspace_id".into()],
					referenced_table: "workspaces".into(),
					referenced_columns: vec!["tenant_id".into(), "id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "workspace_image_approvals_image_fkey".into(),
					columns: vec!["tenant_id".into(), "image_id".into()],
					referenced_table: "tenant_images".into(),
					referenced_columns: vec!["tenant_id".into(), "id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: Some(DeferrableOption::Deferred),
				},
				Constraint::ForeignKey {
					name: "workspace_image_approvals_approved_by_fkey".into(),
					columns: vec!["approved_by".into()],
					referenced_table: "identities".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "workspace_image_approvals_check".into(),
					expression: "digest ~ '^sha256:[0-9a-f]{64}$' AND \
						jsonb_typeof(acknowledged) = 'array'"
						.into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "workspace_image_approvals".into(),
			name: "workspace_image_approvals_image".into(),
			columns: vec!["tenant_id".into(), "image_id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		// Policy evaluation evidence for Agent Plugins, runtime packages, scripts, and Marketplace items.
		.add_operation(Operation::CreateTable {
			name: "dependency_evidence".into(),
			columns: vec![
				ColumnDefinition::new("tenant_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("subject", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("sha256", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("evidence", FieldType::Jsonb).with_not_null(true),
				ColumnDefinition::new("decision", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("findings", FieldType::Jsonb)
					.with_not_null(true)
					.with_default(Some("'[]'::jsonb".to_owned())),
				ColumnDefinition::new("policy_sha256", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("evaluated_at", FieldType::TimestampTz).with_not_null(true),
				ColumnDefinition::new("valid_until", FieldType::TimestampTz).with_not_null(true),
				ColumnDefinition::new("claimed_until", FieldType::TimestampTz).with_not_null(false),
			],
			constraints: vec![
				Constraint::PrimaryKey {
					name: "dependency_evidence_pkey".into(),
					columns: vec!["tenant_id".into(), "subject".into(), "sha256".into()],
				},
				Constraint::ForeignKey {
					name: "dependency_evidence_tenant_fkey".into(),
					columns: vec!["tenant_id".into()],
					referenced_table: "tenants".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "dependency_evidence_check".into(),
					expression: "subject IN ('official_image', 'custom_image', 'agent_plugin', \
						'runtime_package', 'marketplace') AND sha256 <> '' AND \
						decision IN ('allow', 'approval_required', 'block', 'reject_malware') AND \
						jsonb_typeof(evidence) = 'object' AND jsonb_typeof(findings) = 'array'"
						.into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "dependency_evidence".into(),
			name: "dependency_evidence_due".into(),
			columns: vec![
				"evaluated_at".into(),
				"tenant_id".into(),
				"subject".into(),
				"sha256".into(),
			],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		// Tenant-private image inspection evidence (never shared across Tenants).
		.add_operation(Operation::CreateTable {
			name: "tenant_image_inspections".into(),
			columns: vec![
				ColumnDefinition::new("tenant_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("digest", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("advisories_version", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("rules_version", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("scan_verdict", FieldType::Text)
					.with_not_null(true)
					.with_default(Some("'not_scanned'::text".to_owned())),
				ColumnDefinition::new("evidence", FieldType::Jsonb)
					.with_not_null(true)
					.with_default(Some("'{}'::jsonb".to_owned())),
				ColumnDefinition::new("sbom_keys", FieldType::Jsonb)
					.with_not_null(true)
					.with_default(Some("'{}'::jsonb".to_owned())),
				ColumnDefinition::new("matched_at", FieldType::TimestampTz).with_not_null(false),
				ColumnDefinition::new("scanned_at", FieldType::TimestampTz).with_not_null(false),
				ColumnDefinition::new("claimed_until", FieldType::TimestampTz).with_not_null(false),
				ColumnDefinition::new("created_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
				ColumnDefinition::new("updated_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
			],
			constraints: vec![
				Constraint::PrimaryKey {
					name: "tenant_image_inspections_pkey".into(),
					columns: vec!["tenant_id".into(), "digest".into()],
				},
				Constraint::ForeignKey {
					name: "tenant_image_inspections_tenant_fkey".into(),
					columns: vec!["tenant_id".into()],
					referenced_table: "tenants".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "tenant_image_inspections_check".into(),
					expression: "digest ~ '^sha256:[0-9a-f]{64}$' AND scan_verdict IN ('not_scanned', \
						'clean', 'malware', 'incomplete') AND jsonb_typeof(evidence) = 'object' AND \
						jsonb_typeof(sbom_keys) = 'object'"
						.into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "tenant_image_inspections".into(),
			name: "tenant_image_inspections_due".into(),
			columns: vec!["matched_at".into(), "tenant_id".into(), "digest".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		// Per-Tenant policy evaluation decisions for registered custom images.
		.add_operation(Operation::CreateTable {
			name: "tenant_image_decisions".into(),
			columns: vec![
				ColumnDefinition::new("tenant_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("image_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("digest", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("decision", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("findings", FieldType::Jsonb)
					.with_not_null(true)
					.with_default(Some("'[]'::jsonb".to_owned())),
				ColumnDefinition::new("high_ids", FieldType::Jsonb)
					.with_not_null(true)
					.with_default(Some("'[]'::jsonb".to_owned())),
				ColumnDefinition::new("policy_sha256", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("evaluated_at", FieldType::TimestampTz).with_not_null(true),
				ColumnDefinition::new("valid_until", FieldType::TimestampTz).with_not_null(true),
			],
			constraints: vec![
				Constraint::PrimaryKey {
					name: "tenant_image_decisions_pkey".into(),
					columns: vec!["tenant_id".into(), "image_id".into(), "digest".into()],
				},
				Constraint::ForeignKey {
					name: "tenant_image_decisions_tenant_fkey".into(),
					columns: vec!["tenant_id".into()],
					referenced_table: "tenants".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "tenant_image_decisions_image_fkey".into(),
					columns: vec!["tenant_id".into(), "image_id".into()],
					referenced_table: "tenant_images".into(),
					referenced_columns: vec!["tenant_id".into(), "id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "tenant_image_decisions_check".into(),
					expression: "digest ~ '^sha256:[0-9a-f]{64}$' AND \
						decision IN ('allow', 'approval_required', 'block', 'reject_malware') AND \
						jsonb_typeof(findings) = 'array' AND jsonb_typeof(high_ids) = 'array'"
						.into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "tenant_image_decisions".into(),
			name: "tenant_image_decisions_image".into(),
			columns: vec!["tenant_id".into(), "image_id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		// Per-Tenant monthly inspection usage ledger (YYYY-MM).
		.add_operation(Operation::CreateTable {
			name: "tenant_inspection_usage".into(),
			columns: vec![
				ColumnDefinition::new("tenant_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("month", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("registrations", FieldType::Integer)
					.with_not_null(true)
					.with_default(Some("0".to_owned())),
				ColumnDefinition::new("bytes", FieldType::BigInteger)
					.with_not_null(true)
					.with_default(Some("0".to_owned())),
				ColumnDefinition::new("updated_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
			],
			constraints: vec![
				Constraint::PrimaryKey {
					name: "tenant_inspection_usage_pkey".into(),
					columns: vec!["tenant_id".into(), "month".into()],
				},
				Constraint::ForeignKey {
					name: "tenant_inspection_usage_tenant_fkey".into(),
					columns: vec!["tenant_id".into()],
					referenced_table: "tenants".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "tenant_inspection_usage_check".into(),
					expression: "month ~ '^[0-9]{4}-[0-9]{2}$' AND registrations >= 0 AND bytes >= 0"
						.into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		// Append-only Tenant audit trail (contracts.md #2): TenantOwned, rank 890, no Worker grants,
		// nullable about_workspace_id (no FK so deleted Workspace events remain readable).
		.add_operation(Operation::CreateTable {
			name: "tenant_audit_events".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("about_workspace_id", FieldType::Uuid).with_not_null(false),
				ColumnDefinition::new("actor", FieldType::Jsonb).with_not_null(true),
				ColumnDefinition::new("action", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("target", FieldType::Jsonb).with_not_null(true),
				ColumnDefinition::new("details", FieldType::Jsonb)
					.with_not_null(true)
					.with_default(Some("'{}'::jsonb".to_owned())),
				ColumnDefinition::new("created_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
			],
			constraints: vec![
				Constraint::ForeignKey {
					name: "tenant_audit_events_tenant_fkey".into(),
					columns: vec!["tenant_id".into()],
					referenced_table: "tenants".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "tenant_audit_events_check".into(),
					expression: "action <> '' AND jsonb_typeof(actor) = 'object' AND \
						jsonb_typeof(target) = 'object' AND jsonb_typeof(details) = 'object' AND \
						octet_length(details::text) <= 16384"
						.into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "tenant_audit_events".into(),
			name: "tenant_audit_events_recent".into(),
			columns: vec!["tenant_id".into(), "id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "tenant_audit_events".into(),
			name: "tenant_audit_events_workspace".into(),
			columns: vec!["tenant_id".into(), "about_workspace_id".into(), "id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: Some("about_workspace_id IS NOT NULL".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		// Reinhardt has no operation for triggers.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0004_execution_environments_guards.sql").into(),
			reverse_sql: Some(
				include_str!("sql/backward/0004_execution_environments_guards.sql").into(),
			),
		})
		// Reinhardt has no operation for row security. The text is `policy::enable`.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0004_execution_environments_policies.sql").into(),
			reverse_sql: Some(
				include_str!("sql/backward/0004_execution_environments_policies.sql").into(),
			),
		})
}
