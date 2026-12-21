// reinhardt-migration-source: 1
//! Preserve historical usage, including estimate fields, without synthesizing
//! new estimates (ADR 0245). Usage written after this migration leaves the
//! estimate columns NULL, and the calibration sample table is removed.
//!
//! The model state changes live in `0304_provider_usage_state`. The physical
//! index and check from `0023_estimate_calibration` are dropped by name so
//! reversing the drop restores the original table schema.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0303_provider_usage", "execution")
		.add_dependency("execution", "0302_egress_credential_relations")
		.database_only(true)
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
		.add_operation(Operation::DropNamedIndex {
			table: "estimate_calibration_samples".into(),
			name: "idx_estimate_calibration_samples_upstream_mode_4fd2ade9d4cc0c95".into(),
			columns: vec![
				"upstream_model".into(),
				"projection_version".into(),
				"completed_at".into(),
			],
			unique: false,
			index_type: Some(IndexType::BTree),
			where_clause: None,
			concurrently: false,
			expressions: None,
			mysql_options: None,
			operator_class: None,
		})
		.add_operation(Operation::DropConstraintDefinition {
			table: "estimate_calibration_samples".into(),
			constraint: Constraint::Check {
				name: "estimate_calibration_samples_counts".into(),
				expression: "projection_version > 0 AND byte_basis > 0 AND prompt_tokens > 0 AND length(upstream_model) BETWEEN 1 AND 512".into(),
			},
		})
		.add_operation(Operation::DropTable {
			name: "estimate_calibration_samples".into(),
		})
		// PostgreSQL procedural guards are not representable by schema
		// expressions. Put this last so reversal refuses before restoring
		// NOT NULL over Usage Records that carry no Request Estimate.
		.add_operation(Operation::RunSQL {
			sql: "SELECT 1".into(),
			reverse_sql: Some(include_str!("sql/backward/0303_provider_usage.sql").into()),
		})
}
