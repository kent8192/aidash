// reinhardt-migration-source: 1
//! Preserve historical usage, including estimate fields, without synthesizing new estimates.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0303_provider_usage", "execution")
		.add_dependency("execution", "0302_egress_credential_relations")
		.atomic(true)
		.add_operation(Operation::AlterColumn {
			table: "inference_usage".into(),
			column: "estimated_tokens".into(),
			old_definition: Some(
				ColumnDefinition::new("estimated_tokens", FieldType::BigInteger)
					.with_not_null(true),
			),
			new_definition: ColumnDefinition::new("estimated_tokens", FieldType::BigInteger),
			mysql_options: None,
		})
		.add_operation(Operation::AlterColumn {
			table: "inference_usage".into(),
			column: "estimator".into(),
			old_definition: Some(
				ColumnDefinition::new("estimator", FieldType::Text).with_not_null(true),
			),
			new_definition: ColumnDefinition::new("estimator", FieldType::Text),
			mysql_options: None,
		})
		.add_operation(Operation::AlterColumn {
			table: "inference_usage".into(),
			column: "estimator_version".into(),
			old_definition: Some(
				ColumnDefinition::new("estimator_version", FieldType::Integer).with_not_null(true),
			),
			new_definition: ColumnDefinition::new("estimator_version", FieldType::Integer),
			mysql_options: None,
		})
		.add_operation(Operation::AlterColumn {
			table: "inference_usage".into(),
			column: "estimate_confidence".into(),
			old_definition: Some(
				ColumnDefinition::new("estimate_confidence", FieldType::Text).with_not_null(true),
			),
			new_definition: ColumnDefinition::new("estimate_confidence", FieldType::Text),
			mysql_options: None,
		})
		.add_operation(Operation::AlterColumn {
			table: "inference_usage".into(),
			column: "calibration_sample".into(),
			old_definition: Some(
				ColumnDefinition::new("calibration_sample", FieldType::Boolean)
					.with_not_null(true)
					.with_default(Some("false".into())),
			),
			new_definition: ColumnDefinition::new("calibration_sample", FieldType::Boolean),
			mysql_options: None,
		})
		.add_operation(Operation::DropTable {
			name: "estimate_calibration_samples".into(),
		})
}
