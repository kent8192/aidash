// reinhardt-migration-source: 1
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0182_decision_counts", "identity")
		.add_dependency("identity", "0181_merge_topology_and_model_relations")
		.atomic(true)
		.add_operation(Operation::CreateTable {
			name: "authorization_decision_counts".into(),
			columns: vec![
				ColumnDefinition::new("sequence", FieldType::BigInteger).with_primary_key(true).with_not_null(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("decision_sequence", FieldType::BigInteger).with_not_null(true),
				ColumnDefinition::new("step_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("group_id", FieldType::Uuid).with_not_null(true),
				ColumnDefinition::new("increment", FieldType::BigInteger).with_not_null(true),
				ColumnDefinition::new("evaluations", FieldType::BigInteger).with_not_null(true),
				ColumnDefinition::new("reuses", FieldType::BigInteger).with_not_null(true),
				ColumnDefinition::new("total_evaluations", FieldType::BigInteger).with_not_null(true),
				ColumnDefinition::new("total_reuses", FieldType::BigInteger).with_not_null(true),
				ColumnDefinition::new("complete", FieldType::Boolean).with_not_null(true),
				ColumnDefinition::new("created_at", FieldType::TimestampTz).with_not_null(true),
			],
			constraints: vec![
				Constraint::ForeignKey {
					name: "decision_counts_tenant_root_fkey".into(),
					columns: vec!["tenant".into()],
					referenced_table: "tenants".into(),
					referenced_columns: vec!["name".into()],
					on_delete: ForeignKeyAction::NoAction,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Unique {
					name: "decision_counts_increment_key".into(),
					columns: vec!["tenant".into(), "step_id".into(), "group_id".into(), "increment".into()],
				},
				Constraint::Check {
					name: "decision_counts_valid".into(),
					expression: "evaluations >= 0 AND reuses >= 0 AND total_evaluations >= evaluations AND total_reuses >= reuses AND ((increment = 0 AND sequence = decision_sequence AND evaluations = 1 AND reuses = 0 AND total_evaluations = 1 AND total_reuses = 0 AND NOT complete) OR (increment > 0 AND sequence > decision_sequence AND (evaluations > 0 OR reuses > 0 OR complete)))".into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
}
