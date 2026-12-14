// reinhardt-migration-source: 1
// ORM state for TaskLayer.volume_status and LayerCapture (#1577).
// Physical constraints, indexes, and RLS are enforced by 0294_task_layer_captures.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0295_task_layer_captures_state", "execution")
		.add_dependency("execution", "0294_task_layer_captures")
		.state_only(true)
		.atomic(true)
		.add_operation(Operation::AddColumn {
			table: "execution_task_layers".into(),
			column: ColumnDefinition::new("volume_status", FieldType::Text).with_not_null(false),
			mysql_options: None,
		})
		.add_operation(Operation::CreateTable {
			name: "execution_layer_captures".into(),
			columns: vec![
				ColumnDefinition::new("id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("scratch_space_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("layer_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("stint_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("pod_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("pod_generation", FieldType::BigInteger).with_not_null(true),
				ColumnDefinition::new("task_generation", FieldType::BigInteger).with_not_null(true),
				ColumnDefinition::new("kind", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("digest", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("base_version_id", FieldType::Uuid).with_not_null(false),
				ColumnDefinition::new("inherited_version_id", FieldType::Uuid).with_not_null(false),
				ColumnDefinition::new("captured_at", FieldType::TimestampTz).with_not_null(true),
			],
			constraints: vec![],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
}
