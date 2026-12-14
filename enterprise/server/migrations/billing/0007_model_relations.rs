// reinhardt-migration-source: 1
// Record existing PostgreSQL foreign keys in the ORM state without changing the database.
use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0007_model_relations", "billing")
		.add_dependency("billing", "0006_frozen_usage_state")
		.atomic(true)
		.state_only(true)
		.add_operation(Operation::AddConstraintDefinition {
			table: "billing_accounts".into(),
			constraint: Constraint::ForeignKey {
				name: "billing_accounts_owner_identity_fkey".into(),
				columns: vec!["owner_identity".into()],
				referenced_table: "dashboard_identities".into(),
				referenced_columns: vec!["id".into()],
				on_delete: ForeignKeyAction::NoAction,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "billing_attachment_consents".into(),
			constraint: Constraint::ForeignKey {
				name: "billing_attachment_consents_account_id_fkey".into(),
				columns: vec!["account_id".into()],
				referenced_table: "billing_accounts".into(),
				referenced_columns: vec!["id".into()],
				on_delete: ForeignKeyAction::NoAction,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "billing_attachment_consents".into(),
			constraint: Constraint::ForeignKey {
				name: "billing_attachment_consents_identity_id_fkey".into(),
				columns: vec!["identity_id".into()],
				referenced_table: "dashboard_identities".into(),
				referenced_columns: vec!["id".into()],
				on_delete: ForeignKeyAction::NoAction,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "billing_attachments".into(),
			constraint: Constraint::ForeignKey {
				name: "billing_attachments_account_id_fkey".into(),
				columns: vec!["account_id".into()],
				referenced_table: "billing_accounts".into(),
				referenced_columns: vec!["id".into()],
				on_delete: ForeignKeyAction::NoAction,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "billing_attachments".into(),
			constraint: Constraint::ForeignKey {
				name: "billing_attachments_consented_by_administrator_fkey".into(),
				columns: vec!["consented_by_administrator".into()],
				referenced_table: "dashboard_identities".into(),
				referenced_columns: vec!["id".into()],
				on_delete: ForeignKeyAction::NoAction,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "billing_attachments".into(),
			constraint: Constraint::ForeignKey {
				name: "billing_attachments_consented_by_owner_fkey".into(),
				columns: vec!["consented_by_owner".into()],
				referenced_table: "dashboard_identities".into(),
				referenced_columns: vec!["id".into()],
				on_delete: ForeignKeyAction::NoAction,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "billing_coverage_periods".into(),
			constraint: Constraint::ForeignKey {
				name: "billing_coverage_periods_account_id_fkey".into(),
				columns: vec!["account_id".into()],
				referenced_table: "billing_accounts".into(),
				referenced_columns: vec!["id".into()],
				on_delete: ForeignKeyAction::NoAction,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "billing_coverage_periods".into(),
			constraint: Constraint::ForeignKey {
				name: "billing_coverage_periods_consented_by_administrator_fkey".into(),
				columns: vec!["consented_by_administrator".into()],
				referenced_table: "dashboard_identities".into(),
				referenced_columns: vec!["id".into()],
				on_delete: ForeignKeyAction::NoAction,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
		.add_operation(Operation::AddConstraintDefinition {
			table: "billing_coverage_periods".into(),
			constraint: Constraint::ForeignKey {
				name: "billing_coverage_periods_consented_by_owner_fkey".into(),
				columns: vec!["consented_by_owner".into()],
				referenced_table: "dashboard_identities".into(),
				referenced_columns: vec!["id".into()],
				on_delete: ForeignKeyAction::NoAction,
				on_update: ForeignKeyAction::NoAction,
				deferrable: None,
			},
		})
}
