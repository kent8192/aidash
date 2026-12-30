// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0005_duties", "workspaces")
		.add_dependency("workspaces", "0004_files")
		.add_dependency("registry", "0001_catalog")
		.add_dependency("execution", "0001_tasks")
		.database_only(true)
		.atomic(true)
		// When to start work, and which Goal it has. The key to `tenant_members` means an
		// enabled Duty always has a current member as its Requester: whoever removes that
		// person also stops the Duty, and only a takeover names another one. A person who
		// leaves just one Restricted Workspace is still a member, so there the application
		// has to stop the Duty. Keys to a Tenant's own tables are checked at commit, because
		// purging the Tenant deletes those before what its Workspaces hold.
		.add_operation(Operation::CreateTable {
			name: "duties".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("workspace_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("tenant_id", FieldType::Uuid)
					.with_not_null(true)
					.with_default(Some("public.aidash_scope_tenant()".to_owned())),
				ColumnDefinition::new("requester_identity_id", FieldType::Uuid)
					.with_not_null(false),
				ColumnDefinition::new("title", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("goal", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("input", FieldType::Jsonb)
					.with_not_null(true)
					.with_default(Some("'{}'::jsonb".to_owned())),
				ColumnDefinition::new("trigger_kind", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("trigger_config", FieldType::Jsonb)
					.with_not_null(true)
					.with_default(Some("'{}'::jsonb".to_owned())),
				ColumnDefinition::new("webhook_secret_version", FieldType::Text)
					.with_not_null(false),
				ColumnDefinition::new("connection_id", FieldType::Uuid).with_not_null(false),
				ColumnDefinition::new("poll_script_tool_id", FieldType::Uuid).with_not_null(false),
				ColumnDefinition::new("filter_script_tool_id", FieldType::Uuid)
					.with_not_null(false),
				ColumnDefinition::new("coalesce_by_key", FieldType::Boolean)
					.with_not_null(true)
					.with_default(Some("false".to_owned())),
				ColumnDefinition::new("initial_participants", FieldType::Integer)
					.with_not_null(true)
					.with_default(Some("3".to_owned())),
				ColumnDefinition::new("budget_limit_nanocredits", FieldType::BigInteger)
					.with_not_null(false),
				ColumnDefinition::new("status", FieldType::Text)
					.with_not_null(true)
					.with_default(Some("'draft'::text".to_owned())),
				ColumnDefinition::new("stop_reason", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("next_due_at", FieldType::TimestampTz).with_not_null(false),
				ColumnDefinition::new("drafted_by_run_id", FieldType::Uuid).with_not_null(false),
				ColumnDefinition::new("enabled_at", FieldType::TimestampTz).with_not_null(false),
				ColumnDefinition::new("stopped_at", FieldType::TimestampTz).with_not_null(false),
				ColumnDefinition::new("created_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
				ColumnDefinition::new("updated_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
			],
			constraints: vec![
				Constraint::Unique {
					name: "duties_workspace_id_key".into(),
					columns: vec!["workspace_id".into(), "id".into()],
				},
				Constraint::ForeignKey {
					name: "duties_workspace_fkey".into(),
					columns: vec!["workspace_id".into()],
					referenced_table: "workspaces".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "duties_workspace_tenant_fkey".into(),
					columns: vec!["tenant_id".into(), "workspace_id".into()],
					referenced_table: "workspaces".into(),
					referenced_columns: vec!["tenant_id".into(), "id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "duties_requester_fkey".into(),
					columns: vec!["tenant_id".into(), "requester_identity_id".into()],
					referenced_table: "tenant_members".into(),
					referenced_columns: vec!["tenant_id".into(), "identity_id".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: Some(DeferrableOption::Deferred),
				},
				Constraint::ForeignKey {
					name: "duties_connection_fkey".into(),
					columns: vec!["tenant_id".into(), "connection_id".into()],
					referenced_table: "tenant_connections".into(),
					referenced_columns: vec!["tenant_id".into(), "id".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: Some(DeferrableOption::Deferred),
				},
				Constraint::ForeignKey {
					name: "duties_poll_script_fkey".into(),
					columns: vec!["tenant_id".into(), "poll_script_tool_id".into()],
					referenced_table: "tenant_script_tools".into(),
					referenced_columns: vec!["tenant_id".into(), "id".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: Some(DeferrableOption::Deferred),
				},
				Constraint::ForeignKey {
					name: "duties_filter_script_fkey".into(),
					columns: vec!["tenant_id".into(), "filter_script_tool_id".into()],
					referenced_table: "tenant_script_tools".into(),
					referenced_columns: vec!["tenant_id".into(), "id".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: Some(DeferrableOption::Deferred),
				},
				Constraint::ForeignKey {
					name: "duties_drafted_by_run_fkey".into(),
					columns: vec!["workspace_id".into(), "drafted_by_run_id".into()],
					referenced_table: "task_runs".into(),
					referenced_columns: vec!["workspace_id".into(), "id".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "duties_status_check".into(),
					expression:
						"status IN ('draft', 'enabled', 'stopped') AND (status <> 'enabled' \
							OR requester_identity_id IS NOT NULL) \
							AND (status = 'stopped') = (stop_reason IS NOT NULL) \
							AND (status = 'stopped') = (stopped_at IS NOT NULL)"
							.into(),
				},
				Constraint::Check {
					name: "duties_trigger_check".into(),
					expression:
						"trigger_kind IN ('schedule', 'webhook', 'workspace_event', 'poll') \
							AND jsonb_typeof(trigger_config) = 'object' \
							AND (webhook_secret_version IS NULL OR trigger_kind = 'webhook')"
							.into(),
				},
				Constraint::Check {
					name: "duties_content_check".into(),
					expression: "title <> '' AND goal <> '' AND jsonb_typeof(input) = 'object' \
						AND initial_participants BETWEEN 1 AND 1024 \
						AND (budget_limit_nanocredits IS NULL OR budget_limit_nanocredits >= 0)"
						.into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "duties".into(),
			name: "duties_due".into(),
			columns: vec!["next_due_at".into(), "workspace_id".into(), "id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: Some("status = 'enabled' AND next_due_at IS NOT NULL".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "duties".into(),
			name: "duties_requester".into(),
			columns: vec!["tenant_id".into(), "requester_identity_id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "duties".into(),
			name: "duties_connection".into(),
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
			table: "duties".into(),
			name: "duties_poll_script".into(),
			columns: vec!["tenant_id".into(), "poll_script_tool_id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: Some("poll_script_tool_id IS NOT NULL".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "duties".into(),
			name: "duties_filter_script".into(),
			columns: vec!["tenant_id".into(), "filter_script_tool_id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: Some("filter_script_tool_id IS NOT NULL".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "duties".into(),
			name: "duties_drafted_by_run".into(),
			columns: vec!["workspace_id".into(), "drafted_by_run_id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: Some("drafted_by_run_id IS NOT NULL".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		// The Owner's consent, given ahead, to one recurring outside action until it expires.
		.add_operation(Operation::CreateTable {
			name: "duty_advance_consents".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("workspace_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("tenant_id", FieldType::Uuid)
					.with_not_null(true)
					.with_default(Some("public.aidash_scope_tenant()".to_owned())),
				ColumnDefinition::new("duty_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("granted_by", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("connection_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("destination", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("operation", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("target", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("expires_at", FieldType::TimestampTz).with_not_null(true),
				ColumnDefinition::new("revoked_at", FieldType::TimestampTz).with_not_null(false),
				ColumnDefinition::new("created_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
			],
			constraints: vec![
				Constraint::Unique {
					name: "duty_advance_consents_workspace_id_key".into(),
					columns: vec!["workspace_id".into(), "id".into()],
				},
				Constraint::ForeignKey {
					name: "duty_advance_consents_workspace_fkey".into(),
					columns: vec!["workspace_id".into()],
					referenced_table: "workspaces".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "duty_advance_consents_workspace_tenant_fkey".into(),
					columns: vec!["tenant_id".into(), "workspace_id".into()],
					referenced_table: "workspaces".into(),
					referenced_columns: vec!["tenant_id".into(), "id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "duty_advance_consents_duty_fkey".into(),
					columns: vec!["workspace_id".into(), "duty_id".into()],
					referenced_table: "duties".into(),
					referenced_columns: vec!["workspace_id".into(), "id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "duty_advance_consents_connection_fkey".into(),
					columns: vec!["tenant_id".into(), "connection_id".into()],
					referenced_table: "tenant_connections".into(),
					referenced_columns: vec!["tenant_id".into(), "id".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: Some(DeferrableOption::Deferred),
				},
				Constraint::ForeignKey {
					name: "duty_advance_consents_granted_by_fkey".into(),
					columns: vec!["granted_by".into()],
					referenced_table: "identities".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "duty_advance_consents_bounds_check".into(),
					expression: "destination <> '' AND operation <> '' AND target <> '' \
						AND expires_at > created_at"
						.into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "duty_advance_consents".into(),
			name: "duty_advance_consents_duty".into(),
			columns: vec!["workspace_id".into(), "duty_id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "duty_advance_consents".into(),
			name: "duty_advance_consents_connection".into(),
			columns: vec!["tenant_id".into(), "connection_id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		// Every event a Duty received, recorded before anything acts on it. A repeat of one
		// outside event is the same row. An event replaced by a newer one of its key keeps
		// its row. A Task started from an event names it in `tasks.duty_event_id`.
		.add_operation(Operation::CreateTable {
			name: "duty_events".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("workspace_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("duty_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("external_event_key", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("coalesce_key", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("payload", FieldType::Jsonb).with_not_null(true),
				ColumnDefinition::new("outcome", FieldType::Text)
					.with_not_null(true)
					.with_default(Some("'pending'::text".to_owned())),
				ColumnDefinition::new("reason", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("delivered_run_id", FieldType::Uuid).with_not_null(false),
				ColumnDefinition::new("superseded_by_id", FieldType::Uuid).with_not_null(false),
				ColumnDefinition::new("attempts", FieldType::Integer)
					.with_not_null(true)
					.with_default(Some("0".to_owned())),
				ColumnDefinition::new("next_attempt_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
				ColumnDefinition::new("received_at", FieldType::TimestampTz)
					.with_not_null(true)
					.with_default(Some("now()".to_owned())),
				ColumnDefinition::new("processed_at", FieldType::TimestampTz).with_not_null(false),
			],
			constraints: vec![
				Constraint::Unique {
					name: "duty_events_external_event_key".into(),
					columns: vec!["duty_id".into(), "external_event_key".into()],
				},
				Constraint::Unique {
					name: "duty_events_workspace_id_key".into(),
					columns: vec!["workspace_id".into(), "id".into()],
				},
				Constraint::ForeignKey {
					name: "duty_events_workspace_fkey".into(),
					columns: vec!["workspace_id".into()],
					referenced_table: "workspaces".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "duty_events_duty_fkey".into(),
					columns: vec!["workspace_id".into(), "duty_id".into()],
					referenced_table: "duties".into(),
					referenced_columns: vec!["workspace_id".into(), "id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "duty_events_delivered_run_fkey".into(),
					columns: vec!["workspace_id".into(), "delivered_run_id".into()],
					referenced_table: "task_runs".into(),
					referenced_columns: vec!["workspace_id".into(), "id".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "duty_events_superseded_by_fkey".into(),
					columns: vec!["workspace_id".into(), "superseded_by_id".into()],
					referenced_table: "duty_events".into(),
					referenced_columns: vec!["workspace_id".into(), "id".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "duty_events_outcome_check".into(),
					expression: "outcome IN ('pending', 'started', 'delivered', 'filtered', \
						'superseded', 'skipped', 'failed') \
						AND (outcome = 'pending') = (processed_at IS NULL) \
						AND (outcome = 'delivered') = (delivered_run_id IS NOT NULL) \
						AND (outcome = 'superseded') = (superseded_by_id IS NOT NULL) \
						AND (outcome NOT IN ('skipped', 'failed') OR reason IS NOT NULL)"
						.into(),
				},
				Constraint::Check {
					name: "duty_events_content_check".into(),
					expression:
						"external_event_key <> '' AND octet_length(payload::text) <= 1048576 \
							AND attempts >= 0 AND superseded_by_id IS DISTINCT FROM id"
							.into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "duty_events".into(),
			name: "duty_events_due".into(),
			columns: vec![
				"next_attempt_at".into(),
				"workspace_id".into(),
				"duty_id".into(),
				"id".into(),
			],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: Some("outcome = 'pending'".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "duty_events".into(),
			name: "duty_events_history".into(),
			columns: vec![
				"workspace_id".into(),
				"duty_id".into(),
				"received_at".into(),
				"id".into(),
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
			table: "duty_events".into(),
			name: "duty_events_delivered_run".into(),
			columns: vec!["workspace_id".into(), "delivered_run_id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: Some("delivered_run_id IS NOT NULL".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "duty_events".into(),
			name: "duty_events_superseded_by".into(),
			columns: vec!["workspace_id".into(), "superseded_by_id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: Some("superseded_by_id IS NOT NULL".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		// Reinhardt has no operation for triggers.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0005_duties_guards.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0005_duties_guards.sql").into()),
		})
		// Reinhardt has no operation for row security. The text is `policy::enable`.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0005_duties_policies.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0005_duties_policies.sql").into()),
		})
}
