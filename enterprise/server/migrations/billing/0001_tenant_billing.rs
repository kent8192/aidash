// reinhardt-migration-source: 1
// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

use reinhardt::db::migrations::prelude::*;

pub(super) fn migration() -> Migration {
	Migration::new("0001_tenant_billing", "billing")
		.add_dependency("workspaces", "0002_workspaces")
		.database_only(true)
		.atomic(true)
		// `monthly_cap_nanocredits` belongs to the plan. An Owner's own Budget is on the Tenant.
		.add_operation(Operation::CreateTable {
			name: "tenant_billing".into(),
			columns: vec![
				ColumnDefinition::new("tenant_id", FieldType::Uuid)
					.with_not_null(true)
					.with_primary_key(true),
				ColumnDefinition::new("slot_limit", FieldType::Integer).with_not_null(false),
				ColumnDefinition::new("plan", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("subscription_slots", FieldType::Integer).with_not_null(false),
				ColumnDefinition::new("status", FieldType::Text).with_not_null(false),
				ColumnDefinition::new("grace_ends_at", FieldType::TimestampTz).with_not_null(false),
				ColumnDefinition::new("monthly_cap_nanocredits", FieldType::BigInteger)
					.with_not_null(false),
				ColumnDefinition::new("portal_url", FieldType::Text).with_not_null(false),
			],
			constraints: vec![
				Constraint::ForeignKey {
					name: "tenant_billing_tenant_fkey".into(),
					columns: vec!["tenant_id".into()],
					referenced_table: "tenants".into(),
					referenced_columns: vec!["id".into()],
					on_delete: ForeignKeyAction::Cascade,
					on_update: ForeignKeyAction::NoAction,
					deferrable: None,
				},
				Constraint::Check {
					name: "tenant_billing_limits".into(),
					expression: "slot_limit BETWEEN 1 AND 65535 AND subscription_slots BETWEEN 1 AND 65535 AND monthly_cap_nanocredits >= 0".into(),
				},
				Constraint::Check {
					name: "tenant_billing_subscription".into(),
					expression: "(plan IS NULL) = (status IS NULL) AND (plan IS NULL) = (subscription_slots IS NULL) AND plan <> '' AND status IN ('active', 'past_due', 'suspended', 'canceled') AND (status IS NOT DISTINCT FROM 'past_due') = (grace_ends_at IS NOT NULL) AND (plan IS NOT NULL OR num_nonnulls(monthly_cap_nanocredits, portal_url) = 0)".into(),
				},
				Constraint::Check {
					name: "tenant_billing_portal".into(),
					expression: "portal_url LIKE 'https://%'".into(),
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
