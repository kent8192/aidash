// reinhardt-migration-source: 1
// Tenant App Placement origins (#1658 d12, d37): extend `core_previews` with a
// nullable `placement_id`, widen `core_previews_viewable` for kind `app`, and
// enforce one stable origin per `(tenant, placement_id)`.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0342_app_previews", "execution")
		.add_dependency("execution", "0341_fold_verification_and_completion_reviews")
		.atomic(true)
		.database_only(true)
		.add_operation(Operation::AddColumn {
			table: "core_previews".into(),
			column: ColumnDefinition::new("placement_id", FieldType::Uuid),
			mysql_options: None,
		})
		.add_operation(Operation::CreateNamedIndex {
			table: "core_previews".into(),
			name: "core_previews_app_placement_uniq".into(),
			columns: vec!["tenant".into(), "placement_id".into()],
			unique: true,
			index_type: Some(IndexType::BTree),
			where_clause: Some("kind = 'app'".into()),
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::DropConstraintDefinition {
			table: "core_previews".into(),
			constraint: Constraint::Check {
				name: "core_previews_viewable".into(),
				expression: "(kind = 'file' AND area_id IS NOT NULL AND file_id IS NOT NULL AND live_preview_id IS NULL AND handover_request_id IS NULL) OR (kind = 'live' AND live_preview_id IS NOT NULL AND area_id IS NULL AND file_id IS NULL AND handover_request_id IS NULL) OR (kind = 'handover' AND handover_request_id IS NOT NULL AND target_port IS NOT NULL AND pod_host IS NOT NULL AND area_id IS NULL AND file_id IS NULL AND live_preview_id IS NULL)".into(),
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "core_previews".into(),
			constraint: Constraint::Check {
				name: "core_previews_viewable".into(),
				expression: "(kind = 'file' AND area_id IS NOT NULL AND file_id IS NOT NULL AND live_preview_id IS NULL AND handover_request_id IS NULL AND placement_id IS NULL) OR (kind = 'live' AND live_preview_id IS NOT NULL AND area_id IS NULL AND file_id IS NULL AND handover_request_id IS NULL AND placement_id IS NULL) OR (kind = 'handover' AND handover_request_id IS NOT NULL AND target_port IS NOT NULL AND pod_host IS NOT NULL AND area_id IS NULL AND file_id IS NULL AND live_preview_id IS NULL AND placement_id IS NULL) OR (kind = 'app' AND placement_id IS NOT NULL AND area_id IS NULL AND file_id IS NULL AND live_preview_id IS NULL AND handover_request_id IS NULL)".into(),
			},
		})
}
