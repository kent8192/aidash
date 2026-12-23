// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

//! The billing app's tables. All of them are Deployment-wide: a Billing
//! Account, an attachment and a metering record belong to no Tenant, name any
//! Tenant by its Tenant name, and outlive its purge.
use aidash_server::apps::identity::models::DashboardIdentity;
use chrono::{DateTime, NaiveDate, Utc};
use reinhardt::db::associations::ForeignKeyField;
use reinhardt::model;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Who pays. One External Identity owns it; there is no organization entity
/// and ownership never transfers.
#[model(app_label = "billing", table_name = "billing_accounts")]
#[derive(Serialize, Deserialize)]
pub struct BillingAccount {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[rel(
		foreign_key,
		db_column = "owner_identity",
		db_constraint = "billing_accounts_owner_identity_fkey",
		db_index = false
	)]
	pub owner_identity: ForeignKeyField<DashboardIdentity>,
	#[field(field_type = "text")]
	pub label: String,
	#[field]
	pub created_at: DateTime<Utc>,
	/// The Tier that a change in flight asked the processor for. Until the
	/// change ends, the smaller of its limits and the current Tier's apply.
	#[field(field_type = "text", null = true)]
	pub pending_tier: Option<String>,
	/// Which request asked for `pending_tier`; only it may end the change.
	#[field(null = true)]
	pub pending_change: Option<Uuid>,
	/// Until when the request that made the change may still work on it. A change
	/// that was not sent to the processor by then narrows the limits no longer.
	#[field(null = true)]
	pub pending_until: Option<DateTime<Utc>>,
	/// When the change was sent to the processor. From then on it narrows the
	/// limits until its outcome is known, however long that takes.
	#[field(null = true)]
	pub pending_sent_at: Option<DateTime<Utc>>,
	/// The processor it was sent to, the only one that can tell its outcome.
	#[field(field_type = "text", null = true)]
	pub pending_sender: Option<String>,
	/// Counts what changed the account's limits, so that a decision made from
	/// an earlier read of the Subscription can tell that it is out of date.
	#[field(default = 0)]
	pub limits_revision: i64,
}

/// The Subscription of a Billing Account as Aidash last learned it. Admission
/// reads this row and never asks the payment processor.
#[model(app_label = "billing", table_name = "billing_subscriptions")]
#[derive(Serialize, Deserialize)]
pub struct BillingSubscription {
	#[field(primary_key = true)]
	pub account_id: Uuid,
	#[field(field_type = "text")]
	pub tier: String,
	/// `active`, `past_due`, `suspended` or `canceled`.
	#[field(field_type = "text")]
	pub status: String,
	/// When the dunning grace period ends, while the account is past due.
	#[field(null = true)]
	pub grace_ends_at: Option<DateTime<Utc>>,
	#[field]
	pub updated_at: DateTime<Utc>,
}

/// The Billing Account that currently covers a Tenant. A Tenant has at most one.
#[model(app_label = "billing", table_name = "billing_attachments")]
#[derive(Serialize, Deserialize)]
pub struct BillingAttachment {
	#[field(primary_key = true, field_type = "text")]
	pub tenant: String,
	#[rel(
		foreign_key,
		db_constraint = "billing_attachments_account_id_fkey",
		db_index = false
	)]
	pub account: ForeignKeyField<BillingAccount>,
	#[field]
	pub attached_at: DateTime<Utc>,
	/// The External Identity that consented as a Tenant Administrator.
	#[rel(
		foreign_key,
		db_column = "consented_by_administrator",
		db_constraint = "billing_attachments_consented_by_administrator_fkey",
		db_index = false
	)]
	pub consented_by_administrator: ForeignKeyField<DashboardIdentity>,
	/// The External Identity that consented as the receiving account's owner.
	#[rel(
		foreign_key,
		db_column = "consented_by_owner",
		db_constraint = "billing_attachments_consented_by_owner_fkey",
		db_index = false
	)]
	pub consented_by_owner: ForeignKeyField<DashboardIdentity>,
}

/// Durable account coverage over `[starts_at, ends_at)`. The current attachment
/// is only an admission projection; moves retain the preceding interval here.
/// An open interval survives Tenant purge without inventing a detach time.
#[model(app_label = "billing", table_name = "billing_coverage_periods")]
#[derive(Serialize, Deserialize)]
pub struct BillingCoveragePeriod {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[rel(
		foreign_key,
		db_constraint = "billing_coverage_periods_account_id_fkey",
		db_index = false
	)]
	pub account: ForeignKeyField<BillingAccount>,
	#[field]
	pub starts_at: DateTime<Utc>,
	#[field(null = true)]
	pub ends_at: Option<DateTime<Utc>>,
	#[rel(
		foreign_key,
		db_column = "consented_by_administrator",
		db_constraint = "billing_coverage_periods_consented_by_administrator_fkey",
		db_index = false
	)]
	pub consented_by_administrator: ForeignKeyField<DashboardIdentity>,
	#[rel(
		foreign_key,
		db_column = "consented_by_owner",
		db_constraint = "billing_coverage_periods_consented_by_owner_fkey",
		db_index = false
	)]
	pub consented_by_owner: ForeignKeyField<DashboardIdentity>,
}

/// One party's consent to attaching a Tenant to a Billing Account. The
/// attachment happens when both parties have consented.
#[model(app_label = "billing", table_name = "billing_attachment_consents")]
#[derive(Serialize, Deserialize)]
pub struct BillingAttachmentConsent {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[rel(
		foreign_key,
		db_constraint = "billing_attachment_consents_account_id_fkey",
		db_index = false
	)]
	pub account: ForeignKeyField<BillingAccount>,
	/// `tenant_administrator` or `account_owner`.
	#[field(field_type = "text")]
	pub party: String,
	#[rel(
		foreign_key,
		db_constraint = "billing_attachment_consents_identity_id_fkey",
		db_index = false
	)]
	pub identity: ForeignKeyField<DashboardIdentity>,
	#[field]
	pub created_at: DateTime<Utc>,
	#[field]
	pub expires_at: DateTime<Utc>,
}

/// One immutable complete allocation receipt. Epoch nanoseconds are authoritative;
/// timestamps and millis are legacy report projections, not attribution inputs.
#[model(app_label = "billing", table_name = "billing_pod_usage")]
#[derive(Serialize, Deserialize)]
pub struct BillingPodUsage {
	#[field(primary_key = true)]
	pub allocation: Uuid,
	#[field(field_type = "text")]
	pub receipt_digest: String,
	#[field(field_type = "text")]
	pub tenant: String,
	#[field]
	pub started_at: DateTime<Utc>,
	#[field]
	pub ended_at: DateTime<Utc>,
	#[field]
	pub millis: i64,
	#[field]
	pub started_ns: i64,
	#[field]
	pub ended_ns: i64,
	#[field]
	pub billable_ns: i64,
}

/// A complete frozen partition of an allocation: covered, uncovered or exempt.
#[model(app_label = "billing", table_name = "billing_usage_segments")]
#[derive(Serialize, Deserialize)]
pub struct BillingUsageSegment {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field]
	pub allocation: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[field]
	pub starts_ns: i64,
	#[field]
	pub ends_ns: i64,
	#[field(field_type = "text")]
	pub status: String,
	#[field(null = true)]
	pub coverage_id: Option<Uuid>,
	#[field(null = true)]
	pub account_id: Option<Uuid>,
}

/// Permanent history lower bound. Retention UPDATE excludes concurrent intake
/// SHARE locks; Tenant birth supplies the initial per-Tenant known boundary.
#[model(app_label = "billing", table_name = "billing_retention_state")]
#[derive(Serialize, Deserialize)]
pub struct BillingRetentionState {
	#[field(primary_key = true, field_type = "text")]
	pub id: String,
	#[field]
	pub floor_ns: i64,
}

/// The bytes of files stored for a Tenant, sampled once a UTC day.
#[model(app_label = "billing", table_name = "billing_storage_samples")]
#[derive(Serialize, Deserialize)]
pub struct BillingStorageSample {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[field]
	pub sampled_on: NaiveDate,
	#[field]
	pub sampled_at: DateTime<Utc>,
	#[field]
	pub bytes: i64,
	#[field]
	pub sampled_ns: i64,
	#[field(field_type = "text")]
	pub status: String,
	#[field(null = true)]
	pub coverage_id: Option<Uuid>,
	#[field(null = true)]
	pub account_id: Option<Uuid>,
}
