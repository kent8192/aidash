// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0004_effects_and_spending", "execution")
		.add_dependency("execution", "0003_judgment")
		.add_dependency("identity", "0002_connections")
		.database_only(true)
		.atomic(true)
		// One model dispatch, written before it is sent. A receipt settles it, whoever holds
		// the Run by then. One that is `completed` without an amount has a price that nobody
		// told, and an `unknown` one may still get its receipt. A `rejected` one was never
		// sent and costs nothing. `payment` says what a missing amount means: a `metered` call
		// costs something, an `included` one is part of a subscription or has no price, and the
		// requests of a `per_request` turn are attempts of their own. What `dreaming` costs
		// counts for the Workspace and the Tenant, not for the Task.
		// Keys to a Tenant's own tables are checked at commit, because purging the Tenant
		// deletes those before what its Workspaces hold.
		.add_operation(Operation::CreateTable {
			name: "inference_attempts".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("workspace_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("tenant_id", FieldType::Uuid)
					.with_not_null(true)
					.with_default(Some("public.aidash_scope_tenant()".to_owned())),
				ColumnDefinition::new("task_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("run_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("execution_generation", FieldType::BigInteger)
					.with_not_null(true),
				ColumnDefinition::new("purpose", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("payment", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("model", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("connection_id", FieldType::Uuid).with_not_null(false),
				ColumnDefinition::new("request_digest", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("settled_nanocredits", FieldType::BigInteger)
					.with_not_null(false),
				ColumnDefinition::new("input_tokens", FieldType::BigInteger).with_not_null(false),
				ColumnDefinition::new("output_tokens", FieldType::BigInteger).with_not_null(false),
				ColumnDefinition::new("cache_read_tokens", FieldType::BigInteger)
					.with_not_null(false),
				ColumnDefinition::new("outcome", FieldType::Text)
					.with_not_null(true)
					.with_default(Some("'dispatched'::text".to_owned())),
				ColumnDefinition::new("created_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
				ColumnDefinition::new("settled_at", FieldType::TimestampTz).with_not_null(false),
			],
			constraints: vec![
				Constraint::Unique {
					name: "inference_attempts_workspace_id_key".into(),
					columns: vec!["workspace_id".into(), "id".into()],
				},
				Constraint::ForeignKey {
					name: "inference_attempts_workspace_fkey".into(),
					columns: vec!["workspace_id".into()],
					referenced_table: "workspaces".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "inference_attempts_workspace_tenant_fkey".into(),
					columns: vec!["tenant_id".into(), "workspace_id".into()],
					referenced_table: "workspaces".into(),
					referenced_columns: vec!["tenant_id".into(), "id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "inference_attempts_tenant_fkey".into(),
					columns: vec!["tenant_id".into()],
					referenced_table: "tenants".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: Some(DeferrableOption::Deferred),
				},
				Constraint::ForeignKey {
					name: "inference_attempts_run_fkey".into(),
					columns: vec!["workspace_id".into(), "task_id".into(), "run_id".into()],
					referenced_table: "task_runs".into(),
					referenced_columns: vec!["workspace_id".into(), "task_id".into(), "id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "inference_attempts_connection_fkey".into(),
					columns: vec!["tenant_id".into(), "connection_id".into()],
					referenced_table: "tenant_connections".into(),
					referenced_columns: vec!["tenant_id".into(), "id".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: Some(DeferrableOption::Deferred),
				},
				Constraint::Check {
					name: "inference_attempts_outcome_check".into(),
					expression: "outcome IN ('dispatched', 'unknown', 'completed', 'rejected') \
						AND (outcome IN ('dispatched', 'unknown')) = (settled_at IS NULL) \
						AND (settled_at IS NOT NULL OR settled_nanocredits IS NULL) \
						AND (outcome <> 'rejected' OR settled_nanocredits IS NOT DISTINCT FROM 0)"
						.into(),
				},
				Constraint::Check {
					name: "inference_attempts_purpose_check".into(),
					expression: "purpose IN ('work', 'judgment', 'dreaming')".into(),
				},
				Constraint::Check {
					name: "inference_attempts_payment_check".into(),
					expression: "payment IN ('metered', 'included', 'per_request')".into(),
				},
				Constraint::Check {
					name: "inference_attempts_amounts_check".into(),
					expression: "settled_nanocredits >= 0 \
						AND input_tokens >= 0 AND output_tokens >= 0 \
						AND cache_read_tokens >= 0 AND model <> '' \
						AND execution_generation >= 1 \
						AND request_digest ~ '^(sha256:)?[0-9a-f]{64}$'"
						.into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "inference_attempts".into(),
			name: "inference_attempts_spending".into(),
			columns: vec!["workspace_id".into(), "created_at".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "inference_attempts".into(),
			name: "inference_attempts_tenant_spending".into(),
			columns: vec!["tenant_id".into(), "created_at".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "inference_attempts".into(),
			name: "inference_attempts_run".into(),
			columns: vec!["workspace_id".into(), "task_id".into(), "run_id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "inference_attempts".into(),
			name: "inference_attempts_connection".into(),
			columns: vec!["tenant_id".into(), "connection_id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: Some("connection_id IS NOT NULL".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "inference_attempts".into(),
			name: "inference_attempts_unsettled".into(),
			columns: vec!["created_at".into(), "workspace_id".into(), "id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: Some("settled_at IS NULL".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		// The one record of an outside action, found by what caused it rather than by who
		// sent it. `arguments_json` keeps the exact canonical text that was hashed. What a
		// second Run would send instead stays beside it until a person picks one.
		// `receipts_json` holds evidence of the outcome and `reports_json` what a person only
		// said about it.
		.add_operation(Operation::CreateTable {
			name: "external_operations".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("workspace_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("tenant_id", FieldType::Uuid)
					.with_not_null(true)
					.with_default(Some("public.aidash_scope_tenant()".to_owned())),
				ColumnDefinition::new("task_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("initiating_event_key", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("connection_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("operation_name", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("target_key", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("destination", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("arguments_json", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("arguments_sha256", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("conflicting_destination", FieldType::Text)
					.with_not_null(false),
				ColumnDefinition::new("conflicting_arguments_json", FieldType::Text)
					.with_not_null(false),
				ColumnDefinition::new("consent_id", FieldType::Uuid).with_not_null(false),
				ColumnDefinition::new("advance_consent_id", FieldType::Uuid).with_not_null(false),
				ColumnDefinition::new("dispatcher_run_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("dispatcher_execution_generation", FieldType::BigInteger)
					.with_not_null(true),
				ColumnDefinition::new("claim_id", FieldType::Uuid).with_not_null(false),
				ColumnDefinition::new("claim_generation", FieldType::BigInteger)
					.with_not_null(false),
				ColumnDefinition::new("attempt_id", FieldType::Uuid).with_not_null(false),
				ColumnDefinition::new("state", FieldType::Text)
					.with_not_null(true)
					.with_default(Some("'reserved'::text".to_owned())),
				ColumnDefinition::new("receipts_json", FieldType::Jsonb)
					.with_not_null(true)
					.with_default(Some("'[]'::jsonb".to_owned())),
				ColumnDefinition::new("reports_json", FieldType::Jsonb)
					.with_not_null(true)
					.with_default(Some("'[]'::jsonb".to_owned())),
				ColumnDefinition::new("dispatched_at", FieldType::TimestampTz).with_not_null(false),
				ColumnDefinition::new("settled_at", FieldType::TimestampTz).with_not_null(false),
				ColumnDefinition::new("dependent_work_stopped_at", FieldType::TimestampTz)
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
					name: "external_operations_intent_key".into(),
					columns: vec![
						"workspace_id".into(),
						"task_id".into(),
						"initiating_event_key".into(),
						"connection_id".into(),
						"operation_name".into(),
						"target_key".into(),
					],
				},
				Constraint::Unique {
					name: "external_operations_workspace_task_id_key".into(),
					columns: vec!["workspace_id".into(), "task_id".into(), "id".into()],
				},
				Constraint::ForeignKey {
					name: "external_operations_workspace_fkey".into(),
					columns: vec!["workspace_id".into()],
					referenced_table: "workspaces".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "external_operations_workspace_tenant_fkey".into(),
					columns: vec!["tenant_id".into(), "workspace_id".into()],
					referenced_table: "workspaces".into(),
					referenced_columns: vec!["tenant_id".into(), "id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "external_operations_dispatcher_fkey".into(),
					columns: vec![
						"workspace_id".into(),
						"task_id".into(),
						"dispatcher_run_id".into(),
					],
					referenced_table: "task_runs".into(),
					referenced_columns: vec!["workspace_id".into(), "task_id".into(), "id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "external_operations_connection_fkey".into(),
					columns: vec!["tenant_id".into(), "connection_id".into()],
					referenced_table: "tenant_connections".into(),
					referenced_columns: vec!["tenant_id".into(), "id".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: Some(DeferrableOption::Deferred),
				},
				Constraint::ForeignKey {
					name: "external_operations_claim_fkey".into(),
					columns: vec!["workspace_id".into(), "claim_id".into()],
					referenced_table: "work_claims".into(),
					referenced_columns: vec!["workspace_id".into(), "id".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "external_operations_attempt_fkey".into(),
					columns: vec!["workspace_id".into(), "attempt_id".into()],
					referenced_table: "inference_attempts".into(),
					referenced_columns: vec!["workspace_id".into(), "id".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "external_operations_state_check".into(),
					expression: "state IN ('reserved', 'consent_pending', 'payload_conflict', \
						'dispatched_outcome_unknown', 'succeeded', 'definitely_not_sent', \
						'failed_after_send', 'stopped') AND (state = 'stopped' \
						OR (state = 'payload_conflict') = (conflicting_arguments_json IS NOT \
						NULL)) AND (state NOT IN ('dispatched_outcome_unknown', 'succeeded', \
						'failed_after_send') OR dispatched_at IS NOT NULL) \
						AND (state NOT IN ('succeeded', 'definitely_not_sent', \
						'failed_after_send') OR (settled_at IS NOT NULL \
						AND receipts_json <> '[]'::jsonb))"
						.into(),
				},
				Constraint::Check {
					name: "external_operations_binding_check".into(),
					expression: "initiating_event_key <> '' AND operation_name <> '' \
						AND target_key <> '' AND destination <> '' AND arguments_json IS JSON \
						AND arguments_sha256 ~ '^(sha256:)?[0-9a-f]{64}$' \
						AND dispatcher_execution_generation >= 1 \
						AND conflicting_destination <> '' \
						AND conflicting_arguments_json IS JSON \
						AND num_nonnulls(conflicting_destination, conflicting_arguments_json) \
						IN (0, 2) AND num_nonnulls(claim_id, claim_generation) IN (0, 2) \
						AND num_nonnulls(consent_id, advance_consent_id) <= 1"
						.into(),
				},
				Constraint::Check {
					name: "external_operations_evidence_check".into(),
					expression: "jsonb_typeof(receipts_json) = 'array' \
						AND jsonb_typeof(reports_json) = 'array'"
						.into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "external_operations".into(),
			name: "external_operations_dispatcher".into(),
			columns: vec![
				"workspace_id".into(),
				"task_id".into(),
				"dispatcher_run_id".into(),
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
			table: "external_operations".into(),
			name: "external_operations_connection".into(),
			columns: vec!["tenant_id".into(), "connection_id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "external_operations".into(),
			name: "external_operations_unresolved".into(),
			columns: vec!["workspace_id".into(), "created_at".into(), "id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: Some("state = 'dispatched_outcome_unknown'".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "external_operations".into(),
			name: "external_operations_advance_consent".into(),
			columns: vec!["workspace_id".into(), "advance_consent_id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: Some("advance_consent_id IS NOT NULL".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "external_operations".into(),
			name: "external_operations_claim".into(),
			columns: vec!["workspace_id".into(), "claim_id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: Some("claim_id IS NOT NULL".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "external_operations".into(),
			name: "external_operations_attempt".into(),
			columns: vec!["workspace_id".into(), "attempt_id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: Some("attempt_id IS NOT NULL".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		// A person's answer about the exact call one operation would make. Once the operation
		// would send something else, the row is `invalidated` and the new call needs its own.
		.add_operation(Operation::CreateTable {
			name: "tool_consents".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("workspace_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("tenant_id", FieldType::Uuid)
					.with_not_null(true)
					.with_default(Some("public.aidash_scope_tenant()".to_owned())),
				ColumnDefinition::new("task_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("operation_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("run_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("connection_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("destination", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("operation", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("target", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("arguments_sha256", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("status", FieldType::Text)
					.with_not_null(true)
					.with_default(Some("'pending'::text".to_owned())),
				ColumnDefinition::new("decided_by", FieldType::Uuid).with_not_null(false),
				ColumnDefinition::new("decided_at", FieldType::TimestampTz).with_not_null(false),
				ColumnDefinition::new("mcp_client_id", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("mcp_client_name", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("mcp_answer_source", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("created_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
				ColumnDefinition::new("updated_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
			],
			constraints: vec![
				Constraint::Unique {
					name: "tool_consents_operation_key".into(),
					columns: vec!["workspace_id".into(), "operation_id".into(), "id".into()],
				},
				Constraint::Check {
					name: "tool_consents_mcp_client_check".into(),
					expression: "(mcp_client_id IS NULL) = (mcp_client_name IS NULL) \
						AND (mcp_client_id IS NULL OR (mcp_client_id <> '' AND mcp_client_name <> '')) \
						AND (mcp_answer_source IS NULL OR (mcp_client_id IS NOT NULL AND mcp_answer_source IN ('human_dialog', 'model_tool')))"
						.into(),
				},
				Constraint::ForeignKey {
					name: "tool_consents_workspace_fkey".into(),
					columns: vec!["workspace_id".into()],
					referenced_table: "workspaces".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "tool_consents_workspace_tenant_fkey".into(),
					columns: vec!["tenant_id".into(), "workspace_id".into()],
					referenced_table: "workspaces".into(),
					referenced_columns: vec!["tenant_id".into(), "id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "tool_consents_operation_fkey".into(),
					columns: vec![
						"workspace_id".into(),
						"task_id".into(),
						"operation_id".into(),
					],
					referenced_table: "external_operations".into(),
					referenced_columns: vec!["workspace_id".into(), "task_id".into(), "id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "tool_consents_run_fkey".into(),
					columns: vec!["workspace_id".into(), "task_id".into(), "run_id".into()],
					referenced_table: "task_runs".into(),
					referenced_columns: vec!["workspace_id".into(), "task_id".into(), "id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "tool_consents_connection_fkey".into(),
					columns: vec!["tenant_id".into(), "connection_id".into()],
					referenced_table: "tenant_connections".into(),
					referenced_columns: vec!["tenant_id".into(), "id".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: Some(DeferrableOption::Deferred),
				},
				Constraint::ForeignKey {
					name: "tool_consents_decided_by_fkey".into(),
					columns: vec!["decided_by".into()],
					referenced_table: "identities".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "tool_consents_status_check".into(),
					expression: "status IN ('pending', 'approved', 'denied', 'invalidated') \
						AND (decided_by IS NULL) = (decided_at IS NULL) \
						AND (status NOT IN ('approved', 'denied') OR decided_by IS NOT NULL) \
						AND (status <> 'pending' OR decided_by IS NULL)"
						.into(),
				},
				Constraint::Check {
					name: "tool_consents_binding_check".into(),
					expression: "destination <> '' AND operation <> '' AND target <> '' \
						AND arguments_sha256 ~ '^(sha256:)?[0-9a-f]{64}$'"
						.into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "tool_consents".into(),
			name: "tool_consents_pending".into(),
			columns: vec!["workspace_id".into(), "created_at".into(), "id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: Some("status = 'pending'".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "tool_consents".into(),
			name: "tool_consents_run".into(),
			columns: vec!["workspace_id".into(), "task_id".into(), "run_id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "tool_consents".into(),
			name: "tool_consents_connection".into(),
			columns: vec!["tenant_id".into(), "connection_id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		// An operation leaves only under a consent that was asked for it.
		.add_operation(Operation::AddConstraintDefinition {
			table: "external_operations".into(),
			constraint: Constraint::ForeignKey {
				name: "external_operations_consent_fkey".into(),
				columns: vec!["workspace_id".into(), "id".into(), "consent_id".into()],
				referenced_table: "tool_consents".into(),
				referenced_columns: vec!["workspace_id".into(), "operation_id".into(), "id".into()],
				on_delete: ForeignKeyAction::NoAction,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		// What the Egress gateway admits: one execution generation of one Run. Triggers on
		// this table and on `task_runs` refuse a grant for an old generation and revoke the
		// earlier one in the transaction that takes a Run over or ends it.
		.add_operation(Operation::CreateTable {
			name: "egress_grants".into(),
			columns: vec![
				ColumnDefinition::new("run_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("execution_generation", FieldType::BigInteger)
					.with_not_null(true),
				ColumnDefinition::new("workspace_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("created_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
				ColumnDefinition::new("revoked_at", FieldType::TimestampTz).with_not_null(false),
			],
			constraints: vec![
				Constraint::PrimaryKey {
					name: "egress_grants_pkey".into(),
					columns: vec!["run_id".into(), "execution_generation".into()],
				},
				Constraint::ForeignKey {
					name: "egress_grants_workspace_fkey".into(),
					columns: vec!["workspace_id".into()],
					referenced_table: "workspaces".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "egress_grants_run_fkey".into(),
					columns: vec!["workspace_id".into(), "run_id".into()],
					referenced_table: "task_runs".into(),
					referenced_columns: vec!["workspace_id".into(), "id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "egress_grants_generation_check".into(),
					expression: "execution_generation >= 1".into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "egress_grants".into(),
			name: "egress_grants_run".into(),
			columns: vec!["workspace_id".into(), "run_id".into()],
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
			sql: include_str!("sql/forward/0004_effects_and_spending_guards.sql").into(),
			reverse_sql: Some(
				include_str!("sql/backward/0004_effects_and_spending_guards.sql").into(),
			),
		})
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0004_tenant_month_spend.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0004_tenant_month_spend.sql").into()),
		})
		// Reinhardt has no operation for row security. The text is `policy::enable`.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0004_effects_and_spending_policies.sql").into(),
			reverse_sql: Some(
				include_str!("sql/backward/0004_effects_and_spending_policies.sql").into(),
			),
		})
}
