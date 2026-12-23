// reinhardt-migration-source: 1
// ORM state for durable Plan Connection refresh claims (#2015, ADR 0007,
// ADR 0234). Physical constraints, indexes, and forced RLS live in
// 0187_plan_refresh_claims.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0188_plan_refresh_claims_state", "identity")
		.add_dependency("identity", "0187_plan_refresh_claims")
		.state_only(true)
		.atomic(true)
		.add_operation(Operation::CreateTable {
			name: "plan_connection_refresh_claims".to_owned(),
			columns: vec![
				ColumnDefinition::new("base_revision", FieldType::BigInteger).with_not_null(false),
				ColumnDefinition::new("generation", FieldType::BigInteger).with_not_null(true),
				ColumnDefinition::new("intent_version", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("lease_until", FieldType::TimestampTz).with_not_null(false),
				ColumnDefinition::new("owner_token", FieldType::Uuid).with_not_null(false),
				ColumnDefinition::new("plan_connection_id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("provider", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("state", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("subject", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("tenant", FieldType::Text).with_not_null(true),
				ColumnDefinition::new("updated_at", FieldType::TimestampTz).with_not_null(true),
			],
			constraints: vec![],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "plan_connection_refresh_claims".to_owned(),
			constraint: Constraint::ForeignKey {
				name: "plan_connection_refresh_claims_owner_target".to_owned(),
				columns: vec![
					"tenant".to_owned(),
					"subject".to_owned(),
					"provider".to_owned(),
					"plan_connection_id".to_owned(),
				],
				referenced_table: "plan_connections".to_owned(),
				referenced_columns: vec![
					"tenant".to_owned(),
					"subject".to_owned(),
					"provider".to_owned(),
					"id".to_owned(),
				],
				on_delete: ForeignKeyAction::Cascade,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
}
