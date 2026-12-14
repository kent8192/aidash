// reinhardt-migration-source: 1
// Record existing PostgreSQL foreign keys in the ORM state without changing the database.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0131_model_relations", "identity")
		.add_dependency("identity", "0130_goal_judge_model")
		.atomic(true)
		.state_only(true)
		.add_operation(Operation::AddConstraintDefinition {
			table: "demo_reservations".into(),
			constraint: Constraint::ForeignKey {
				name: "demo_reservations_spent_by_fkey".into(),
				columns: vec!["spent_by".into()],
				referenced_table: "dashboard_identities".into(),
				referenced_columns: vec!["id".into()],
				on_delete: ForeignKeyAction::NoAction,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "node_deletions".into(),
			constraint: Constraint::ForeignKey {
				name: "node_deletions_deleted_by_identity_fkey".into(),
				columns: vec!["deleted_by_identity".into()],
				referenced_table: "dashboard_identities".into(),
				referenced_columns: vec!["id".into()],
				on_delete: ForeignKeyAction::NoAction,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "node_deletions".into(),
			constraint: Constraint::ForeignKey {
				name: "node_deletions_restored_by_identity_fkey".into(),
				columns: vec!["restored_by_identity".into()],
				referenced_table: "dashboard_identities".into(),
				referenced_columns: vec!["id".into()],
				on_delete: ForeignKeyAction::NoAction,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "provider_credential_bindings".into(),
			constraint: Constraint::ForeignKey {
				name: "provider_credential_bindings_tenant_target".into(),
				columns: vec![
					"tenant".into(),
					"provider".into(),
					"provider_credential_id".into(),
				],
				referenced_table: "provider_credentials".into(),
				referenced_columns: vec!["tenant".into(), "provider".into(), "id".into()],
				on_delete: ForeignKeyAction::NoAction,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "remote_connection_calls".into(),
			constraint: Constraint::ForeignKey {
				name: "remote_connection_calls_grant_fkey".into(),
				columns: vec!["tenant".into(), "grant_id".into()],
				referenced_table: "authorization_remote_grants".into(),
				referenced_columns: vec!["tenant".into(), "id".into()],
				on_delete: ForeignKeyAction::Cascade,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "run_plan_connections".into(),
			constraint: Constraint::ForeignKey {
				name: "run_plan_connections_owner_target".into(),
				columns: vec![
					"tenant".into(),
					"subject".into(),
					"provider".into(),
					"plan_connection_id".into(),
				],
				referenced_table: "plan_connections".into(),
				referenced_columns: vec![
					"tenant".into(),
					"subject".into(),
					"provider".into(),
					"id".into(),
				],
				on_delete: ForeignKeyAction::Cascade,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "run_provider_credentials".into(),
			constraint: Constraint::ForeignKey {
				name: "run_provider_credentials_tenant_target".into(),
				columns: vec![
					"tenant".into(),
					"provider".into(),
					"provider_credential_id".into(),
				],
				referenced_table: "provider_credentials".into(),
				referenced_columns: vec!["tenant".into(), "provider".into(), "id".into()],
				on_delete: ForeignKeyAction::NoAction,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "tenant_deletions".into(),
			constraint: Constraint::ForeignKey {
				name: "tenant_deletions_deleted_by_identity_fkey".into(),
				columns: vec!["deleted_by_identity".into()],
				referenced_table: "dashboard_identities".into(),
				referenced_columns: vec!["id".into()],
				on_delete: ForeignKeyAction::NoAction,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "tenant_deletions".into(),
			constraint: Constraint::ForeignKey {
				name: "tenant_deletions_restored_by_identity_fkey".into(),
				columns: vec!["restored_by_identity".into()],
				referenced_table: "dashboard_identities".into(),
				referenced_columns: vec!["id".into()],
				on_delete: ForeignKeyAction::NoAction,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "tenants".into(),
			constraint: Constraint::ForeignKey {
				name: "tenants_created_by_identity_fkey".into(),
				columns: vec!["created_by_identity".into()],
				referenced_table: "dashboard_identities".into(),
				referenced_columns: vec!["id".into()],
				on_delete: ForeignKeyAction::NoAction,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
}
