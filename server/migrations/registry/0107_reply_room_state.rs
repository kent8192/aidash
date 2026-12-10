// reinhardt-migration-source: 1
// Model state of 0105: the Workbench Test Limits stop carrying output and total
// token ceilings (#1210). The `registry_model_output_spec` check and the
// provider-maximum backfill stay database-only.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0107_reply_room_state", "registry")
		.add_dependency("registry", "0106_reply_room")
		.atomic(true)
		.state_only(true)
		.add_operation(Operation::DropColumn {
			table: "agent_test_limits".into(),
			column: "max_output_tokens".into(),
			old_definition: Some(
				ColumnDefinition::new("max_output_tokens", FieldType::Integer)
					.with_not_null(true)
					.with_default(Some("2048".into())),
			),
		})
		.add_operation(Operation::DropColumn {
			table: "agent_test_limits".into(),
			column: "max_total_tokens".into(),
			old_definition: Some(
				ColumnDefinition::new("max_total_tokens", FieldType::Integer)
					.with_not_null(true)
					.with_default(Some("32768".into())),
			),
		})
}
