// reinhardt-migration-source: 1
// ADR 0239: Checkpoint Trees. A saved checkpoint records its fixed
// capture provenance and the materialization of its Checkpoint Tree (three
// immutable Space Base versions and the verified restore footprint). A
// version under construction names its checkpoint and stays invisible until
// publication. Materialize commands share the Layer command table but carry
// their kind, checkpoint and heartbeat-renewed claim, so the Layer outbox
// never runs them. A checkpoint wait pins the checkpoint it waits for. Raw
// SQL backfills the wait category and adds the reverse-only drain checks;
// everything else is typed.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0311_checkpoint_trees", "execution")
		.add_dependency("execution", "0310_blob_deletion_fencing")
		.database_only(true)
		.atomic(true)
		// Capture provenance, fixed when the snapshot is saved (§2b).
		.add_operation(Operation::AddColumn {
			table: "execution_layer_checkpoints".into(),
			column: ColumnDefinition::new("input_base_version_id", FieldType::Uuid),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_layer_checkpoints".into(),
			column: ColumnDefinition::new("input_inherited_version_id", FieldType::Uuid),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_layer_checkpoints".into(),
			column: ColumnDefinition::new("input_patch_provenance", FieldType::Jsonb),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_layer_checkpoints".into(),
			column: ColumnDefinition::new("space_ancestor_id", FieldType::Uuid),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_layer_checkpoints".into(),
			column: ColumnDefinition::new("capture_task_generation", FieldType::BigInteger),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_layer_checkpoints".into(),
			column: ColumnDefinition::new("derivation_format_version", FieldType::Integer),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_layer_checkpoints".into(),
			column: ColumnDefinition::new("archive_bytes", FieldType::BigInteger),
			mysql_options: None,
		})
		// The materialization machine (§3a).
		.add_operation(Operation::AddColumn {
			table: "execution_layer_checkpoints".into(),
			column: ColumnDefinition::new("materialization_state", FieldType::Text)
				.with_not_null(true)
				.with_default(Some("'not_requested'".to_owned())),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_layer_checkpoints".into(),
			column: ColumnDefinition::new("materialization_attempts", FieldType::Integer)
				.with_not_null(true)
				.with_default(Some("0".to_owned())),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_layer_checkpoints".into(),
			column: ColumnDefinition::new("materialization_error_kind", FieldType::Text),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_layer_checkpoints".into(),
			column: ColumnDefinition::new("materialization_error_detail", FieldType::Text),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_layer_checkpoints".into(),
			column: ColumnDefinition::new("materialization_requested_at", FieldType::TimestampTz),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_layer_checkpoints".into(),
			column: ColumnDefinition::new("materialization_updated_at", FieldType::TimestampTz),
			mysql_options: None,
		})
		// The published Checkpoint Tree (§2a).
		.add_operation(Operation::AddColumn {
			table: "execution_layer_checkpoints".into(),
			column: ColumnDefinition::new("output_upper_manifest_version_id", FieldType::Uuid),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_layer_checkpoints".into(),
			column: ColumnDefinition::new("output_effective_work_version_id", FieldType::Uuid),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_layer_checkpoints".into(),
			column: ColumnDefinition::new("output_inherited_layout_version_id", FieldType::Uuid),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_layer_checkpoints".into(),
			column: ColumnDefinition::new("retained_bytes", FieldType::BigInteger),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_layer_checkpoints".into(),
			column: ColumnDefinition::new("restore_uncompressed_bytes", FieldType::BigInteger),
			mysql_options: None,
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "execution_layer_checkpoints".into(),
			constraint: Constraint::ForeignKey {
				name: "execution_layer_checkpoints_input_base_fk".into(),
				columns: vec![
					"tenant".into(),
					"scratch_space_id".into(),
					"input_base_version_id".into(),
				],
				referenced_table: "execution_space_base_versions".into(),
				referenced_columns: vec!["tenant".into(), "scratch_space_id".into(), "id".into()],
				on_delete: ForeignKeyAction::NoAction,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "execution_layer_checkpoints".into(),
			constraint: Constraint::ForeignKey {
				name: "execution_layer_checkpoints_input_inherited_fk".into(),
				columns: vec![
					"tenant".into(),
					"scratch_space_id".into(),
					"input_inherited_version_id".into(),
				],
				referenced_table: "execution_space_base_versions".into(),
				referenced_columns: vec!["tenant".into(), "scratch_space_id".into(), "id".into()],
				on_delete: ForeignKeyAction::NoAction,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "execution_layer_checkpoints".into(),
			constraint: Constraint::ForeignKey {
				name: "execution_layer_checkpoints_space_ancestor_fk".into(),
				columns: vec![
					"tenant".into(),
					"scratch_space_id".into(),
					"space_ancestor_id".into(),
				],
				referenced_table: "execution_space_base_versions".into(),
				referenced_columns: vec!["tenant".into(), "scratch_space_id".into(), "id".into()],
				on_delete: ForeignKeyAction::NoAction,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "execution_layer_checkpoints".into(),
			constraint: Constraint::ForeignKey {
				name: "execution_layer_checkpoints_output_upper_fk".into(),
				columns: vec![
					"tenant".into(),
					"scratch_space_id".into(),
					"output_upper_manifest_version_id".into(),
				],
				referenced_table: "execution_space_base_versions".into(),
				referenced_columns: vec!["tenant".into(), "scratch_space_id".into(), "id".into()],
				on_delete: ForeignKeyAction::NoAction,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "execution_layer_checkpoints".into(),
			constraint: Constraint::ForeignKey {
				name: "execution_layer_checkpoints_output_work_fk".into(),
				columns: vec![
					"tenant".into(),
					"scratch_space_id".into(),
					"output_effective_work_version_id".into(),
				],
				referenced_table: "execution_space_base_versions".into(),
				referenced_columns: vec!["tenant".into(), "scratch_space_id".into(), "id".into()],
				on_delete: ForeignKeyAction::NoAction,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "execution_layer_checkpoints".into(),
			constraint: Constraint::ForeignKey {
				name: "execution_layer_checkpoints_output_layout_fk".into(),
				columns: vec![
					"tenant".into(),
					"scratch_space_id".into(),
					"output_inherited_layout_version_id".into(),
				],
				referenced_table: "execution_space_base_versions".into(),
				referenced_columns: vec!["tenant".into(), "scratch_space_id".into(), "id".into()],
				on_delete: ForeignKeyAction::NoAction,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "execution_layer_checkpoints".into(),
			constraint: Constraint::Check {
				name: "execution_layer_checkpoints_materialization_state".into(),
				expression: "materialization_state IN ('not_requested', 'pending', 'ready', \
					'quota_blocked', 'failed') AND materialization_attempts >= 0"
					.into(),
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "execution_layer_checkpoints".into(),
			// A published tree names every output and its verified footprint,
			// on a saved copy with its archive.
			constraint: Constraint::Check {
				name: "execution_layer_checkpoints_materialization_ready".into(),
				expression: "materialization_state <> 'ready' OR (state = 'saved' \
					AND digest IS NOT NULL \
					AND output_upper_manifest_version_id IS NOT NULL \
					AND output_effective_work_version_id IS NOT NULL \
					AND output_inherited_layout_version_id IS NOT NULL \
					AND archive_bytes IS NOT NULL AND retained_bytes IS NOT NULL \
					AND restore_uncompressed_bytes IS NOT NULL \
					AND derivation_format_version IS NOT NULL)"
					.into(),
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "execution_layer_checkpoints".into(),
			// Only a published tree names outputs.
			constraint: Constraint::Check {
				name: "execution_layer_checkpoints_materialization_outputs".into(),
				expression: "materialization_state = 'ready' OR \
					(output_upper_manifest_version_id IS NULL \
					AND output_effective_work_version_id IS NULL \
					AND output_inherited_layout_version_id IS NULL \
					AND retained_bytes IS NULL AND restore_uncompressed_bytes IS NULL)"
					.into(),
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "execution_layer_checkpoints".into(),
			constraint: Constraint::Check {
				name: "execution_layer_checkpoints_materialization_in_flight".into(),
				expression: "materialization_state NOT IN ('pending', 'quota_blocked') \
					OR (state = 'saved' AND digest IS NOT NULL)"
					.into(),
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "execution_layer_checkpoints".into(),
			// A checkpoint that is not saved has no pending, paused or
			// published tree (ADR 0239 §3c invalidation).
			constraint: Constraint::Check {
				name: "execution_layer_checkpoints_materialization_unsaved".into(),
				expression: "state NOT IN ('pending', 'lost', 'missing') \
					OR materialization_state IN ('not_requested', 'failed')"
					.into(),
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "execution_layer_checkpoints".into(),
			constraint: Constraint::Check {
				name: "execution_layer_checkpoints_materialization_error".into(),
				expression: "(materialization_error_kind IS NULL) = \
					(materialization_error_detail IS NULL) \
					AND (materialization_error_kind IS NULL OR materialization_error_kind IN \
					('archive', 'unrepresentable', 'input', 'legacy_unreconstructable', \
					'format', 'transient', 'quota'))"
					.into(),
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "execution_layer_checkpoints".into(),
			constraint: Constraint::Check {
				name: "execution_layer_checkpoints_capture_counts".into(),
				expression: "(capture_task_generation IS NULL OR capture_task_generation > 0) \
					AND (derivation_format_version IS NULL OR derivation_format_version > 0) \
					AND (archive_bytes IS NULL OR archive_bytes >= 0) \
					AND (retained_bytes IS NULL OR retained_bytes >= 0) \
					AND (restore_uncompressed_bytes IS NULL OR restore_uncompressed_bytes >= 0)"
					.into(),
			},
		})
		// A Space Base version under construction for a checkpoint's tree.
		.add_operation(Operation::AddColumn {
			table: "execution_space_base_versions".into(),
			column: ColumnDefinition::new("constructing_for", FieldType::Uuid),
			mysql_options: None,
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "execution_space_base_versions".into(),
			constraint: Constraint::Check {
				name: "execution_space_base_versions_constructing".into(),
				expression: "NOT (is_current AND constructing_for IS NOT NULL)".into(),
			},
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "execution_space_base_versions".into(),
			name: "execution_space_base_versions_constructing".into(),
			columns: vec!["constructing_for".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: Some("constructing_for IS NOT NULL".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		// Materialize commands: their kind, checkpoint and claim lease.
		.add_operation(Operation::AddColumn {
			table: "execution_task_layer_commands".into(),
			column: ColumnDefinition::new("command_kind", FieldType::Text)
				.with_not_null(true)
				.with_default(Some("'lifecycle'".to_owned())),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_task_layer_commands".into(),
			column: ColumnDefinition::new("checkpoint_id", FieldType::Uuid),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_task_layer_commands".into(),
			column: ColumnDefinition::new("claim_token", FieldType::Uuid),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_task_layer_commands".into(),
			column: ColumnDefinition::new("claim_expires_at", FieldType::TimestampTz),
			mysql_options: None,
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "execution_task_layer_commands".into(),
			constraint: Constraint::ForeignKey {
				name: "execution_task_layer_commands_checkpoint_fk".into(),
				columns: vec!["checkpoint_id".into()],
				referenced_table: "execution_layer_checkpoints".into(),
				referenced_columns: vec!["id".into()],
				on_delete: ForeignKeyAction::Cascade,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "execution_task_layer_commands".into(),
			// The kind follows the payload, so neither loop can mistake one.
			constraint: Constraint::Check {
				name: "execution_task_layer_commands_kind".into(),
				expression: "command_kind IN ('lifecycle', 'materialize_checkpoint') \
					AND (command_kind = 'materialize_checkpoint') = (command -> 'MaterializeCheckpoint' IS NOT NULL) \
					AND (command_kind = 'materialize_checkpoint') = (checkpoint_id IS NOT NULL) \
					AND (command_kind = 'materialize_checkpoint' OR \
						(claim_token IS NULL AND claim_expires_at IS NULL)) \
					AND (claim_token IS NULL) = (claim_expires_at IS NULL)"
					.into(),
			},
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "execution_task_layer_commands".into(),
			name: "execution_task_layer_commands_materialize_checkpoint".into(),
			columns: vec!["checkpoint_id".into()],
			unique: true,
			index_type: Some(IndexType::BTree),
			where_clause: Some("command_kind = 'materialize_checkpoint'".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "execution_task_layer_commands".into(),
			name: "execution_task_layer_commands_kind_due".into(),
			columns: vec!["command_kind".into(), "next_attempt_at".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		// A checkpoint wait pins its checkpoint and is told apart from a
		// capacity shortage (§3c).
		.add_operation(Operation::AddColumn {
			table: "execution_task_capacity_waits".into(),
			column: ColumnDefinition::new("category", FieldType::Text)
				.with_not_null(true)
				.with_default(Some("'capacity'".to_owned())),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_task_capacity_waits".into(),
			column: ColumnDefinition::new("checkpoint_id", FieldType::Uuid),
			mysql_options: None,
		})
		// A snapshot's input pin also holds the Space ancestor and the patch
		// version its capture provenance names, so a rebase while the
		// snapshot streams cannot collect them before the checkpoint does.
		.add_operation(Operation::AddColumn {
			table: "execution_layer_captures".into(),
			column: ColumnDefinition::new("space_ancestor_id", FieldType::Uuid),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_layer_captures".into(),
			column: ColumnDefinition::new("patch_version_id", FieldType::Uuid),
			mysql_options: None,
		})
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0311_checkpoint_trees.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0311_checkpoint_trees.sql").into()),
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "execution_task_capacity_waits".into(),
			constraint: Constraint::ForeignKey {
				name: "execution_task_capacity_waits_checkpoint_fk".into(),
				columns: vec!["checkpoint_id".into()],
				referenced_table: "execution_layer_checkpoints".into(),
				referenced_columns: vec!["id".into()],
				on_delete: ForeignKeyAction::SetNull,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "execution_task_capacity_waits".into(),
			constraint: Constraint::Check {
				name: "execution_task_capacity_waits_category".into(),
				expression: "category IN ('capacity', 'checkpoint') \
					AND (category = 'checkpoint') = (kind = 'checkpoint') \
					AND (checkpoint_id IS NULL OR category = 'checkpoint')"
					.into(),
			},
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "execution_task_capacity_waits".into(),
			name: "execution_task_capacity_waits_checkpoint".into(),
			columns: vec!["checkpoint_id".into()],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: Some("checkpoint_id IS NOT NULL".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
}
