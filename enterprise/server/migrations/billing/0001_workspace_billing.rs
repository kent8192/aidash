// reinhardt-migration-source: 1
// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0001_workspace_billing", "billing")
		.add_dependency("workspaces", "0002_workspaces")
		.database_only(true)
		.atomic(true)
		.add_operation(Operation::CreateTable {
			name: "workspace_billing".into(),
			columns: vec![
				ColumnDefinition::new("workspace_id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("slot_limit", FieldType::Integer).with_not_null(false),
				ColumnDefinition::new("tier", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("subscription_slots", FieldType::Integer).with_not_null(false),
				ColumnDefinition::new("status", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("grace_ends_at", FieldType::TimestampTz).with_not_null(false),
			],
			constraints: vec![
				Constraint::ForeignKey {
					name: "workspace_billing_workspace_fkey".into(),
					columns: vec!["workspace_id".into()],
					referenced_table: "workspaces".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "workspace_billing_limits".into(),
					expression: "slot_limit BETWEEN 1 AND 65535 AND subscription_slots BETWEEN 1 AND 65535".into(),
				},
				Constraint::Check {
					name: "workspace_billing_subscription".into(),
					expression: "(tier IS NULL) = (status IS NULL) AND (tier IS NULL) = (subscription_slots IS NULL) AND tier <> '' AND status IN ('active', 'past_due', 'suspended', 'canceled') AND (status IS NOT DISTINCT FROM 'past_due') = (grace_ends_at IS NOT NULL)".into(),
				},
			],
			without_rowid: None,
			interleave_in_parent: None,
			partition: None,
		})
		// PostgreSQL's forced policy has no Reinhardt schema operation.
		.add_operation(Operation::RunSQL {
			sql: include_str!("sql/forward/0001_billing_policies.sql").into(),
			reverse_sql: Some(include_str!("sql/backward/0001_billing_policies.sql").into()),
		})
}
