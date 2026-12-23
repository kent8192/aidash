// reinhardt-migration-source: 1
// ORM state for Checkpoint Trees (ADR 0255). Physical defaults,
// foreign keys, CHECKs, indexes and the capacity wait columns (which no model
// maps) live in 0329_checkpoint_trees.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0330_checkpoint_trees_state", "execution")
		.add_dependency("execution", "0329_checkpoint_trees")
		.state_only(true)
		.atomic(true)
		.add_operation(Operation::AddColumn {
			table: "execution_layer_checkpoints".into(),
			column: ColumnDefinition::new("input_base_version_id", FieldType::Uuid)
				.with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_layer_checkpoints".into(),
			column: ColumnDefinition::new("input_inherited_version_id", FieldType::Uuid)
				.with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_layer_checkpoints".into(),
			column: ColumnDefinition::new("input_patch_provenance", FieldType::Jsonb)
				.with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_layer_checkpoints".into(),
			column: ColumnDefinition::new("space_ancestor_id", FieldType::Uuid)
				.with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_layer_checkpoints".into(),
			column: ColumnDefinition::new("space_ancestor_seq", FieldType::BigInteger)
				.with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_layer_checkpoints".into(),
			column: ColumnDefinition::new("capture_task_generation", FieldType::BigInteger)
				.with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_layer_checkpoints".into(),
			column: ColumnDefinition::new("derivation_format_version", FieldType::Integer)
				.with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_layer_checkpoints".into(),
			column: ColumnDefinition::new("archive_bytes", FieldType::BigInteger)
				.with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_layer_checkpoints".into(),
			column: ColumnDefinition::new("materialization_state", FieldType::Text)
				.with_not_null(true),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_layer_checkpoints".into(),
			column: ColumnDefinition::new("materialization_attempts", FieldType::Integer)
				.with_not_null(true),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_layer_checkpoints".into(),
			column: ColumnDefinition::new("materialization_error_kind", FieldType::Text)
				.with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_layer_checkpoints".into(),
			column: ColumnDefinition::new("materialization_error_detail", FieldType::Text)
				.with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_layer_checkpoints".into(),
			column: ColumnDefinition::new("materialization_requested_at", FieldType::TimestampTz)
				.with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_layer_checkpoints".into(),
			column: ColumnDefinition::new("materialization_updated_at", FieldType::TimestampTz)
				.with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_layer_checkpoints".into(),
			column: ColumnDefinition::new("output_upper_manifest_version_id", FieldType::Uuid)
				.with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_layer_checkpoints".into(),
			column: ColumnDefinition::new("output_effective_work_version_id", FieldType::Uuid)
				.with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_layer_checkpoints".into(),
			column: ColumnDefinition::new("output_inherited_layout_version_id", FieldType::Uuid)
				.with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_layer_checkpoints".into(),
			column: ColumnDefinition::new("retained_bytes", FieldType::BigInteger)
				.with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_layer_checkpoints".into(),
			column: ColumnDefinition::new("restore_uncompressed_bytes", FieldType::BigInteger)
				.with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_space_base_versions".into(),
			column: ColumnDefinition::new("constructing_for", FieldType::Uuid).with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_task_layer_commands".into(),
			column: ColumnDefinition::new("command_kind", FieldType::Text).with_not_null(true),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_task_layer_commands".into(),
			column: ColumnDefinition::new("checkpoint_id", FieldType::Uuid).with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_task_layer_commands".into(),
			column: ColumnDefinition::new("claim_token", FieldType::Uuid).with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_task_layer_commands".into(),
			column: ColumnDefinition::new("claim_expires_at", FieldType::TimestampTz)
				.with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_layer_captures".into(),
			column: ColumnDefinition::new("space_ancestor_id", FieldType::Uuid)
				.with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_layer_captures".into(),
			column: ColumnDefinition::new("patch_version_id", FieldType::Uuid).with_not_null(false),
			mysql_options: None,
		})
}
