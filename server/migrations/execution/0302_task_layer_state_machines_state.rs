// reinhardt-migration-source: 1
// ORM state for the Task Layer state machines (#1731). Physical defaults,
// constraints, indexes, RLS and the Stint-end trigger are in
// 0301_task_layer_state_machines.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0302_task_layer_state_machines_state", "execution")
		.add_dependency("execution", "0301_task_layer_state_machines")
		.state_only(true)
		.atomic(true)
		.add_operation(Operation::AddColumn {
			table: "execution_task_layers".into(),
			column: ColumnDefinition::new("state", FieldType::Text).with_not_null(true),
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
			column: ColumnDefinition::new("task_ended", FieldType::Boolean).with_not_null(true),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_task_layers".into(),
			column: ColumnDefinition::new("discarded", FieldType::Boolean).with_not_null(true),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_task_layers".into(),
			column: ColumnDefinition::new("thread_deleted", FieldType::Boolean).with_not_null(true),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_task_layers".into(),
			column: ColumnDefinition::new("has_volume", FieldType::Boolean).with_not_null(true),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_task_layers".into(),
			column: ColumnDefinition::new("claim_uid", FieldType::Text).with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_task_layers".into(),
			column: ColumnDefinition::new("lost", FieldType::Boolean).with_not_null(true),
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
			column: ColumnDefinition::new("phase_since", FieldType::TimestampTz)
				.with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_task_layers".into(),
			column: ColumnDefinition::new("warned", FieldType::Boolean).with_not_null(true),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_task_layers".into(),
			column: ColumnDefinition::new("storage_phase", FieldType::Text).with_not_null(true),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_task_layers".into(),
			column: ColumnDefinition::new("storage_target", FieldType::BigInteger)
				.with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_task_layers".into(),
			column: ColumnDefinition::new("storage_held", FieldType::Boolean).with_not_null(true),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_task_layers".into(),
			column: ColumnDefinition::new("storage_clear_since", FieldType::TimestampTz)
				.with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::DropColumn {
			table: "execution_task_layers".into(),
			column: "released_at".into(),
			old_definition: Some(
				ColumnDefinition::new("released_at", FieldType::TimestampTz).with_not_null(false),
			),
		})
		.add_operation(Operation::DropColumn {
			table: "execution_task_layers".into(),
			column: "volume_status".into(),
			old_definition: Some(
				ColumnDefinition::new("volume_status", FieldType::Text).with_not_null(false),
			),
		})
		.add_operation(Operation::DropColumn {
			table: "execution_task_layers".into(),
			column: "unsaved_at".into(),
			old_definition: Some(
				ColumnDefinition::new("unsaved_at", FieldType::TimestampTz).with_not_null(false),
			),
		})
		.add_operation(Operation::DropColumn {
			table: "execution_task_layers".into(),
			column: "retake_attempts".into(),
			old_definition: Some(
				ColumnDefinition::new("retake_attempts", FieldType::BigInteger)
					.with_not_null(false),
			),
		})
		.add_operation(Operation::DropColumn {
			table: "execution_task_layers".into(),
			column: "retake_at".into(),
			old_definition: Some(
				ColumnDefinition::new("retake_at", FieldType::TimestampTz).with_not_null(false),
			),
		})
		.add_operation(Operation::DropColumn {
			table: "execution_task_layers".into(),
			column: "pruned_generation".into(),
			old_definition: Some(
				ColumnDefinition::new("pruned_generation", FieldType::BigInteger)
					.with_not_null(false),
			),
		})
		.add_operation(Operation::DropColumn {
			table: "execution_task_layers".into(),
			column: "prune_retry_at".into(),
			old_definition: Some(
				ColumnDefinition::new("prune_retry_at", FieldType::TimestampTz)
					.with_not_null(false),
			),
		})
		.add_operation(Operation::DropColumn {
			table: "execution_task_layers".into(),
			column: "preservation_blocked".into(),
			old_definition: Some(
				ColumnDefinition::new("preservation_blocked", FieldType::Text).with_not_null(false),
			),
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
			column: ColumnDefinition::new("ready", FieldType::Boolean).with_not_null(true),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_task_pods".into(),
			column: ColumnDefinition::new("stop_at", FieldType::TimestampTz).with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_task_pods".into(),
			column: ColumnDefinition::new("retiring", FieldType::Jsonb).with_not_null(true),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_task_pods".into(),
			column: ColumnDefinition::new("ensured_at", FieldType::TimestampTz)
				.with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::DropColumn {
			table: "execution_task_pods".into(),
			column: "gone_at".into(),
			old_definition: Some(
				ColumnDefinition::new("gone_at", FieldType::TimestampTz).with_not_null(false),
			),
		})
		.add_operation(Operation::AddColumn {
			table: "execution_layer_checkpoints".into(),
			column: ColumnDefinition::new("kind", FieldType::Text).with_not_null(true),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_layer_checkpoints".into(),
			column: ColumnDefinition::new("stint_id", FieldType::Uuid).with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_layer_checkpoints".into(),
			column: ColumnDefinition::new("final_generation", FieldType::BigInteger)
				.with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_layer_checkpoints".into(),
			column: ColumnDefinition::new("position", FieldType::BigInteger).with_not_null(true),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_layer_checkpoints".into(),
			column: ColumnDefinition::new("requested", FieldType::Boolean).with_not_null(true),
			mysql_options: None,
		})
		.add_operation(Operation::AddColumn {
			table: "execution_layer_checkpoints".into(),
			column: ColumnDefinition::new("attempts", FieldType::Integer).with_not_null(true),
			mysql_options: None,
		})
		.add_operation(Operation::AlterColumn {
			table: "execution_layer_checkpoints".into(),
			column: "retry_at".into(),
			old_definition: None,
			new_definition: ColumnDefinition::new("retry_at", FieldType::TimestampTz)
				.with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::AlterColumn {
			table: "execution_layer_checkpoints".into(),
			column: "pod_id".into(),
			old_definition: None,
			new_definition: ColumnDefinition::new("pod_id", FieldType::Uuid).with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::AlterColumn {
			table: "execution_layer_checkpoints".into(),
			column: "pod_generation".into(),
			old_definition: None,
			new_definition: ColumnDefinition::new("pod_generation", FieldType::BigInteger)
				.with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::CreateTable {
			name: "execution_task_layer_commands".into(),
			columns: vec![
				ColumnDefinition::new("attempts", FieldType::Integer).with_not_null(true),
				ColumnDefinition::new("command", FieldType::Jsonb).with_not_null(true),
				ColumnDefinition::new("created_at", FieldType::TimestampTz).with_not_null(true),
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("layer_id", FieldType::Uuid).with_not_null(false),
				ColumnDefinition::new("next_attempt_at", FieldType::TimestampTz)
					.with_not_null(true),
				ColumnDefinition::new("pod_id", FieldType::Uuid).with_not_null(false),
				ColumnDefinition::new("scratch_space_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
			],
			constraints: vec![],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::CreateTable {
			name: "execution_layer_stint_ends".into(),
			columns: vec![
				ColumnDefinition::new("ended_at", FieldType::TimestampTz).with_not_null(true),
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("layer_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("scratch_space_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
			],
			constraints: vec![],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
}
