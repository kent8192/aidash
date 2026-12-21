// reinhardt-migration-source: 1
// The server runs the Task Layer state machines (#1731, ADR 0217). Each Task
// Layer gets one `state` column plus the data `lifecycle::next` attaches to
// it; a Task Pod records its incarnation and the incarnations that retire; a
// checkpoint is pending, saved, lost or missing (`uploaded` and `network`
// go); commands wait in an outbox until the Runner answers them; and a Stint
// end becomes a row the server turns into a `StintEnded` event, instead of a
// checkpoint the database decided on.
//
// The CHECK constraints refuse every combination of columns the reducer never
// returns. The ORM state is in
// 0302_task_layer_state_machines_state.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0301_task_layer_state_machines", "execution")
		.add_dependency("execution", "0300_merge_topology_and_external_agent_tenant")
		.database_only(true)
		.atomic(true)
		.add_operation(Operation::AddColumn {
			table: "execution_task_layers".into(),
			column: ColumnDefinition::new("state", FieldType::Text).with_not_null(true).with_default(Some("'active'".into())),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_task_layers".into(),
			column: ColumnDefinition::new("purpose", FieldType::Text).with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_task_layers".into(),
			column: ColumnDefinition::new("outcome", FieldType::Text).with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_task_layers".into(),
			column: ColumnDefinition::new("task_ended", FieldType::Boolean).with_not_null(true).with_default(Some("false".into())),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_task_layers".into(),
			column: ColumnDefinition::new("discarded", FieldType::Boolean).with_not_null(true).with_default(Some("false".into())),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_task_layers".into(),
			column: ColumnDefinition::new("thread_deleted", FieldType::Boolean).with_not_null(true).with_default(Some("false".into())),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_task_layers".into(),
			column: ColumnDefinition::new("has_volume", FieldType::Boolean).with_not_null(true).with_default(Some("true".into())),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_task_layers".into(),
			column: ColumnDefinition::new("claim_uid", FieldType::Text).with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_task_layers".into(),
			column: ColumnDefinition::new("lost", FieldType::Boolean).with_not_null(true).with_default(Some("false".into())),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_task_layers".into(),
			column: ColumnDefinition::new("restore", FieldType::Text).with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_task_layers".into(),
			column: ColumnDefinition::new("phase", FieldType::Jsonb).with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_task_layers".into(),
			column: ColumnDefinition::new("phase_since", FieldType::TimestampTz).with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_task_layers".into(),
			column: ColumnDefinition::new("warned", FieldType::Boolean).with_not_null(true).with_default(Some("false".into())),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_task_layers".into(),
			column: ColumnDefinition::new("storage_phase", FieldType::Text).with_not_null(true).with_default(Some("'steady'".into())),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_task_layers".into(),
			column: ColumnDefinition::new("storage_target", FieldType::BigInteger).with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_task_layers".into(),
			column: ColumnDefinition::new("storage_held", FieldType::Boolean).with_not_null(true).with_default(Some("false".into())),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_task_layers".into(),
			column: ColumnDefinition::new("storage_clear_since", FieldType::TimestampTz).with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::DropColumn {
			table: "execution_task_layers".into(),
			column: "released_at".into(),
			old_definition: Some(ColumnDefinition::new("released_at", FieldType::TimestampTz).with_not_null(false)),
		})
		.add_operation(Operation::DropColumn {
			table: "execution_task_layers".into(),
			column: "volume_status".into(),
			old_definition: Some(ColumnDefinition::new("volume_status", FieldType::Text).with_not_null(false)),
		})
		.add_operation(Operation::DropColumn {
			table: "execution_task_layers".into(),
			column: "unsaved_at".into(),
			old_definition: Some(ColumnDefinition::new("unsaved_at", FieldType::TimestampTz).with_not_null(false)),
		})
		.add_operation(Operation::DropColumn {
			table: "execution_task_layers".into(),
			column: "retake_attempts".into(),
			old_definition: Some(ColumnDefinition::new("retake_attempts", FieldType::BigInteger).with_not_null(false)),
		})
		.add_operation(Operation::DropColumn {
			table: "execution_task_layers".into(),
			column: "retake_at".into(),
			old_definition: Some(ColumnDefinition::new("retake_at", FieldType::TimestampTz).with_not_null(false)),
		})
		.add_operation(Operation::DropColumn {
			table: "execution_task_layers".into(),
			column: "pruned_generation".into(),
			old_definition: Some(ColumnDefinition::new("pruned_generation", FieldType::BigInteger).with_not_null(false)),
		})
		.add_operation(Operation::DropColumn {
			table: "execution_task_layers".into(),
			column: "prune_retry_at".into(),
			old_definition: Some(ColumnDefinition::new("prune_retry_at", FieldType::TimestampTz).with_not_null(false)),
		})
		.add_operation(Operation::DropColumn {
			table: "execution_task_layers".into(),
			column: "preservation_blocked".into(),
			old_definition: Some(ColumnDefinition::new("preservation_blocked", FieldType::Text).with_not_null(false)),
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "execution_task_layers".into(),
			constraint: Constraint::Check {
				name: "execution_task_layers_lifecycle".into(),
				expression: "state IN ('active','stowed','saving','unsaved','recovering','releasing','released') AND (purpose IS NULL OR purpose IN ('stow','end')) AND (outcome IS NULL OR outcome IN ('saved','discarded','missing','empty')) AND (outcome IS NOT NULL) = (state = 'released') AND (state NOT IN ('active','stowed','released') OR purpose IS NULL) AND (state NOT IN ('saving','unsaved','releasing') OR purpose IS NOT NULL) AND has_volume = (state IN ('active','saving','unsaved','releasing')) AND (claim_uid IS NULL OR has_volume) AND (restore IS NULL OR state IN ('stowed','released')) AND (NOT thread_deleted OR discarded) AND (outcome IS DISTINCT FROM 'discarded' OR discarded) AND (outcome IS DISTINCT FROM 'missing' OR lost) AND (discarded_at IS NULL OR discarded) AND (phase IS NULL) = (phase_since IS NULL) AND storage_phase IN ('steady','short','growing') AND (storage_phase = 'steady') = (storage_target IS NULL) AND (storage_phase = 'steady' OR state = 'active') AND (storage_clear_since IS NULL OR storage_held)".into(),
			},
		})
		.add_operation(Operation::AddColumn {
			table: "execution_task_pods".into(),
			column: ColumnDefinition::new("uid", FieldType::Text).with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_task_pods".into(),
			column: ColumnDefinition::new("node", FieldType::Text).with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_task_pods".into(),
			column: ColumnDefinition::new("ready", FieldType::Boolean).with_not_null(true).with_default(Some("false".into())),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_task_pods".into(),
			column: ColumnDefinition::new("stop_at", FieldType::TimestampTz).with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_task_pods".into(),
			column: ColumnDefinition::new("retiring", FieldType::Jsonb).with_not_null(true).with_default(Some("'[]'::jsonb".into())),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_task_pods".into(),
			column: ColumnDefinition::new("ensured_at", FieldType::TimestampTz).with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::DropColumn {
			table: "execution_task_pods".into(),
			column: "gone_at".into(),
			old_definition: Some(ColumnDefinition::new("gone_at", FieldType::TimestampTz).with_not_null(false)),
		})
		// A Pod whose volume is gone holds no storage reservation. Each
		// replaced constraint names its old definition so the migration
		// reverses.
		.add_operation(Operation::DropConstraintDefinition {
			table: "execution_task_pods".into(),
			constraint: Constraint::Check {
				name: "execution_task_pods_valid".into(),
				expression: "generation > 0 AND cpu_millis > 0 AND memory_bytes > 0 AND \
	                    storage_bytes > 0 AND (task_id IS NULL) = (layer_id IS NULL) AND \
	                    state IN \
	                    ('provisioning','pooled','running','draining','stopped','lost') \
	                    AND (state <> 'pooled' OR task_id IS NULL) AND (state <> 'running' \
	                    OR task_id IS NOT NULL)"
					.into(),
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "execution_task_pods".into(),
			constraint: Constraint::Check {
				name: "execution_task_pods_valid".into(),
				expression: "generation > 0 AND cpu_millis > 0 AND memory_bytes > 0 AND storage_bytes >= 0 AND (task_id IS NULL) = (layer_id IS NULL) AND state IN ('provisioning','pooled','running','draining','stopped','lost') AND (state <> 'pooled' OR task_id IS NULL) AND (state <> 'running' OR task_id IS NOT NULL) AND (lease_expires_at IS NULL OR state IN ('provisioning','pooled','running','draining')) AND (state IN ('provisioning','pooled','running','draining') OR (uid IS NULL AND node IS NULL AND NOT ready AND ensured_at IS NULL)) AND jsonb_typeof(retiring) = 'array'".into(),
			},
		})
		.add_operation(Operation::AddColumn {
			table: "execution_layer_checkpoints".into(),
			column: ColumnDefinition::new("kind", FieldType::Text).with_not_null(true).with_default(Some("'stint'".into())),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_layer_checkpoints".into(),
			column: ColumnDefinition::new("stint_id", FieldType::Uuid).with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_layer_checkpoints".into(),
			column: ColumnDefinition::new("final_generation", FieldType::BigInteger).with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_layer_checkpoints".into(),
			column: ColumnDefinition::new("position", FieldType::BigInteger).with_not_null(true).with_default(Some("0".into())),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_layer_checkpoints".into(),
			column: ColumnDefinition::new("requested", FieldType::Boolean).with_not_null(true).with_default(Some("false".into())),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_layer_checkpoints".into(),
			column: ColumnDefinition::new("attempts", FieldType::Integer).with_not_null(true).with_default(Some("0".into())),
			mysql_options: None,
		})
		.add_operation(Operation::AlterColumn {
			table: "execution_layer_checkpoints".into(),
			column: "retry_at".into(),
			old_definition: Some(ColumnDefinition::new("retry_at", FieldType::TimestampTz).with_not_null(true)),
			new_definition: ColumnDefinition::new("retry_at", FieldType::TimestampTz).with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::AlterColumn {
			table: "execution_layer_checkpoints".into(),
			column: "pod_id".into(),
			old_definition: Some(ColumnDefinition::new("pod_id", FieldType::Uuid).with_not_null(true)),
			new_definition: ColumnDefinition::new("pod_id", FieldType::Uuid).with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::AlterColumn {
			table: "execution_layer_checkpoints".into(),
			column: "pod_generation".into(),
			old_definition: Some(ColumnDefinition::new("pod_generation", FieldType::BigInteger).with_not_null(true)),
			new_definition: ColumnDefinition::new("pod_generation", FieldType::BigInteger).with_not_null(false),
			mysql_options: None,
		})
		// A final copy names no Stint.
		.add_operation(Operation::DropConstraintDefinition {
			table: "execution_layer_checkpoints".into(),
			constraint: Constraint::ForeignKey {
				name: "execution_layer_checkpoints_id_fk".into(),
				columns: vec!["tenant".into(), "id".into()],
				referenced_table: "stints".into(),
				referenced_columns: vec!["tenant".into(), "id".into()],
				on_delete: ForeignKeyAction::Cascade,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "execution_layer_checkpoints".into(),
			constraint: Constraint::ForeignKey {
					name: "execution_layer_checkpoints_stint_fk".into(),
					columns: vec!["tenant".into(), "stint_id".into()],
					referenced_table: "stints".into(),
					referenced_columns: vec!["tenant".into(), "id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
		})
		.add_operation(Operation::DropConstraintDefinition {
			table: "execution_layer_checkpoints".into(),
			constraint: Constraint::Check {
				name: "execution_layer_checkpoints_state".into(),
				expression: "state IN ('pending','uploaded','saved','network','lost','missing') AND \
	                    ((digest IS NOT NULL) = (state IN ('saved','uploaded')))"
					.into(),
			},
		})
		// Backfill under the migration owner's RLS exemption before validation.
		// The old check accepts saved and pending on rollback.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0301_checkpoint_upgrade.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0301_checkpoint_upgrade.sql").into()),
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "execution_layer_checkpoints".into(),
			constraint: Constraint::Check {
				name: "execution_layer_checkpoints_state".into(),
				expression: "state IN ('pending','saved','lost','missing') AND (digest IS NOT NULL) = (state = 'saved') AND (NOT requested OR state = 'pending') AND attempts >= 0 AND kind IN ('stint','final') AND (kind = 'stint') = (stint_id IS NOT NULL) AND (kind = 'final') = (final_generation IS NOT NULL) AND (kind <> 'stint' OR id = stint_id) AND (final_generation IS NULL OR final_generation > 0)".into(),
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "execution_layer_checkpoints".into(),
			constraint: Constraint::Unique {
				name: "execution_layer_checkpoints_position_key".into(),
				columns: vec!["layer_id".into(), "position".into()],
			},
		})
		// Commands the server repeats until the Runner answers them.
		.add_operation(Operation::CreateTable {
			name: "execution_task_layer_commands".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid).with_not_null(true).with_primary_key(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("scratch_space_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("layer_id", FieldType::Uuid).with_not_null(false),
				ColumnDefinition::new("pod_id", FieldType::Uuid).with_not_null(false),
				ColumnDefinition::new("command", FieldType::Jsonb).with_not_null(true),
				ColumnDefinition::new("attempts", FieldType::Integer).with_not_null(true),
				ColumnDefinition::new("next_attempt_at", FieldType::TimestampTz).with_not_null(true),
				ColumnDefinition::new("created_at", FieldType::TimestampTz).with_not_null(true),
			],
			constraints: vec![
				Constraint::ForeignKey {
					name: "execution_task_layer_commands_tenant_fkey".into(),
					columns: vec!["tenant".into()],
					referenced_table: "tenants".into(),
					referenced_columns: vec!["name".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "execution_task_layer_commands_space_fk".into(),
					columns: vec!["tenant".into(), "scratch_space_id".into()],
					referenced_table: "scratch_spaces".into(),
					referenced_columns: vec!["tenant".into(), "id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "execution_task_layer_commands_valid".into(),
					expression: "(layer_id IS NOT NULL OR pod_id IS NOT NULL) AND attempts >= 0 AND jsonb_typeof(command) = 'object'".into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateIndex {
			table: "execution_task_layer_commands".into(),
			columns: vec!["next_attempt_at".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateIndex {
			table: "execution_task_layer_commands".into(),
			columns: vec!["layer_id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		// Stint ends waiting to become `StintEnded` events.
		.add_operation(Operation::CreateTable {
			name: "execution_layer_stint_ends".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid).with_not_null(true).with_primary_key(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("scratch_space_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("layer_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("ended_at", FieldType::TimestampTz).with_not_null(true),
			],
			constraints: vec![
				Constraint::ForeignKey {
					name: "execution_layer_stint_ends_tenant_fkey".into(),
					columns: vec!["tenant".into()],
					referenced_table: "tenants".into(),
					referenced_columns: vec!["name".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::ForeignKey {
					name: "execution_layer_stint_ends_layer_fk".into(),
					columns: vec!["tenant".into(), "layer_id".into()],
					referenced_table: "execution_task_layers".into(),
					referenced_columns: vec!["tenant".into(), "id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateIndex {
			table: "execution_layer_stint_ends".into(),
			columns: vec!["layer_id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		// Forced RLS requires PostgreSQL DDL.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0301_task_layer_state_machines.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0301_task_layer_state_machines.sql").into()),
		})
		// The Stint-end trigger is PostgreSQL DDL that Reinhardt Query cannot express.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0301_stint_end_trigger.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0301_stint_end_trigger.sql").into()),
		})
}
