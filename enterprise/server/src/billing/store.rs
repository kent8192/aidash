// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

//! The billing app's queries. Every table it owns is Deployment-wide, and so
//! are the Community tables it reads (`tenants`, `tenant_deletions`), so these
//! run in the no-Tenant scope. Mappings are Tenant-owned: they are read in
//! their Tenant's own scope.
use super::models::{
	BillingAccount, BillingAttachment, BillingAttachmentConsent, BillingCoveragePeriod,
	BillingPodUsage, BillingRetentionState, BillingStorageSample, BillingSubscription,
	BillingUsageSegment,
};
use super::payments::{Status, Subscription};
use aidash_application::tenancy::TenancyScope;
use aidash_server::database::native::Pool;
use aidash_server::{Error, Result};
use chrono::{DateTime, NaiveDate, Utc};
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::db::orm::execution::convert_values;
use reinhardt::db::orm::{Model, QueryRow};
use reinhardt::query::{
	Alias, Expr, ExprTrait, IntoIden, IntoValue, OnConflict, PostgresQueryBuilder, Query,
	QueryStatementBuilder, SelectStatement, SimpleExpr,
};
use serde::de::DeserializeOwned;
use std::collections::BTreeMap;
use uuid::Uuid;

/// Every row `query` selects, read as `T`.
pub async fn fetch<T: DeserializeOwned>(
	tx: &mut dyn TransactionExecutor,
	query: &SelectStatement,
) -> Result<Vec<T>> {
	let (sql, values) = query.build(PostgresQueryBuilder);
	tx.fetch_all(&sql, convert_values(values))
		.await?
		.into_iter()
		.map(|row| {
			Ok(serde_json::from_value(
				QueryRow::from_backend_row(row).data,
			)?)
		})
		.collect()
}

fn select(table: &str, columns: &[&str]) -> SelectStatement {
	let mut query = Query::select();
	query
		.columns(columns.iter().copied().map(Alias::new))
		.from(Alias::new(table));
	query
}

/// A date as the database's own type: it travels as text, which PostgreSQL
/// will not assign to a `date` column on its own.
fn date(day: NaiveDate) -> SimpleExpr {
	Expr::value(day.to_string()).cast_as(Alias::new("date"))
}

pub async fn execute(
	tx: &mut dyn TransactionExecutor,
	statement: &impl QueryStatementBuilder,
) -> Result<()> {
	let (sql, values) = statement.build(PostgresQueryBuilder);
	tx.execute(&sql, convert_values(values)).await?;
	Ok(())
}

pub(crate) mod facts;
pub use facts::account_usage;

// Subscriptions

#[derive(serde::Deserialize)]
struct SubscriptionRow {
	tier: String,
	status: String,
	grace_ends_at: Option<DateTime<Utc>>,
}

pub async fn subscription(
	outside: &mut aidash_application::OutsideTx,
	pool: &Pool,
	account: Uuid,
) -> Result<Option<Subscription>> {
	let query = select(
		BillingSubscription::table_name(),
		&["tier", "status", "grace_ends_at"],
	)
	.and_where(Expr::col("account_id").eq(Expr::value(account)))
	.to_owned();
	let rows: Vec<SubscriptionRow> = pool
		.atomic_with(outside, &TenancyScope::NoTenant, async |tx| {
			fetch(tx, &query).await
		})
		.await?;
	rows.into_iter()
		.next()
		.map(|row| {
			Ok(Subscription {
				tier: row.tier,
				status: Status::parse(&row.status)?,
				grace_ends_at: row.grace_ends_at,
			})
		})
		.transpose()
}

/// Stores what the payment processor reported for `account`, replacing what
/// was there. The processor's adapter calls this when it learns of a change.
pub async fn record_subscription(
	outside: &mut aidash_application::OutsideTx,
	pool: &Pool,
	account: Uuid,
	subscription: &Subscription,
) -> Result<()> {
	let statement = Query::insert()
		.into_table(Alias::new(BillingSubscription::table_name()))
		.columns(
			[
				"account_id",
				"tier",
				"status",
				"grace_ends_at",
				"updated_at",
			]
			.map(Alias::new),
		)
		.values_panic([
			IntoValue::into_value(account),
			IntoValue::into_value(subscription.tier.clone()),
			IntoValue::into_value(subscription.status.as_str().to_owned()),
			IntoValue::into_value(subscription.grace_ends_at),
			IntoValue::into_value(Utc::now()),
		])
		.on_conflict(
			OnConflict::column(Alias::new("account_id"))
				.update_columns(["tier", "status", "grace_ends_at", "updated_at"].map(Alias::new))
				.to_owned(),
		)
		.to_owned();
	pool.atomic_with(outside, &TenancyScope::NoTenant, async |tx| {
		// An attachment decided from the replaced Subscription must notice.
		execute(
			tx,
			Query::update()
				.table(Alias::new(BillingAccount::table_name()))
				.value_expr(Alias::new("limits_revision"), next_revision())
				.and_where(Expr::col("id").eq(Expr::value(account))),
		)
		.await?;
		execute(tx, &statement).await?;
		Ok(())
	})
	.await
}

// Accounts and attachments

pub async fn create_account(
	outside: &mut aidash_application::OutsideTx,
	pool: &Pool,
	owner: Uuid,
	label: &str,
) -> Result<BillingAccount> {
	let account = BillingAccount::build()
		.id(Uuid::new_v4())
		.owner_identity(owner)
		.label(label)
		.created_at(Utc::now())
		.pending_tier(None)
		.pending_change(None)
		.pending_until(None)
		.pending_sent_at(None)
		.pending_sender(None)
		.limits_revision(0)
		.finish();
	let statement = Query::insert()
		.into_table(Alias::new(BillingAccount::table_name()))
		.columns(["id", "owner_identity", "label", "created_at"].map(Alias::new))
		.values_panic([
			IntoValue::into_value(account.id),
			IntoValue::into_value(account.owner_identity_id),
			IntoValue::into_value(account.label.clone()),
			IntoValue::into_value(account.created_at),
		])
		.to_owned();
	pool.atomic_with(outside, &TenancyScope::NoTenant, async |tx| {
		execute(tx, &statement).await?;
		Ok(())
	})
	.await?;
	Ok(account)
}

#[derive(serde::Deserialize)]
pub struct AccountRow {
	pub id: Uuid,
	pub owner_identity: Uuid,
	pub label: String,
	pub created_at: DateTime<Utc>,
	pub limits_revision: i64,
	pending_tier: Option<String>,
	pending_change: Option<Uuid>,
	pending_until: Option<DateTime<Utc>>,
	pending_sent_at: Option<DateTime<Utc>>,
	pending_sender: Option<String>,
}

impl AccountRow {
	/// The Tier that a change still in flight at `now` asked for. A change that
	/// was sent to the processor stays in flight until its outcome is known.
	pub fn pending_tier(&self, now: DateTime<Utc>) -> Option<&str> {
		(self.pending_sent_at.is_some() || self.pending_until.is_some_and(|until| until > now))
			.then_some(self.pending_tier.as_deref())
			.flatten()
	}

	/// The change in flight at `now`.
	pub fn pending_change(&self, now: DateTime<Utc>) -> Option<Uuid> {
		self.pending_tier(now).and(self.pending_change)
	}

	/// The change that was sent to the processor by a request that has stopped
	/// working on it, so that only the processor knows its outcome.
	pub fn unsettled_change(&self, now: DateTime<Utc>) -> Option<Uuid> {
		self.pending_sent_at?;
		self.pending_change
			.filter(|_| self.pending_until.is_some_and(|until| until <= now))
	}

	/// Whether the change in flight went out through the processor `name`.
	pub fn sent_through(&self, name: &str) -> bool {
		self.pending_sender.as_deref() == Some(name)
	}
}

const ACCOUNT_COLUMNS: [&str; 10] = [
	"id",
	"owner_identity",
	"label",
	"created_at",
	"limits_revision",
	"pending_tier",
	"pending_change",
	"pending_until",
	"pending_sent_at",
	"pending_sender",
];

fn next_revision() -> SimpleExpr {
	Expr::cust("limits_revision + 1").into()
}

/// Records that `change` asks the processor for `tier`. The caller holds the
/// account and the capacity lock of every Tenant it covers, so each later
/// decision about capacity sees the pending Tier.
pub async fn begin_tier_change(
	tx: &mut dyn TransactionExecutor,
	account: Uuid,
	tier: &str,
	change: Uuid,
	until: DateTime<Utc>,
) -> Result<()> {
	execute(
		tx,
		Query::update()
			.table(Alias::new(BillingAccount::table_name()))
			.value(Alias::new("pending_tier"), tier.to_owned())
			.value(Alias::new("pending_change"), change)
			.value(Alias::new("pending_until"), until)
			.value(Alias::new("pending_sent_at"), None::<DateTime<Utc>>)
			.value(Alias::new("pending_sender"), None::<String>)
			.value_expr(Alias::new("limits_revision"), next_revision())
			.and_where(Expr::col("id").eq(Expr::value(account))),
	)
	.await
}

/// Records that `change` goes to the processor `sender` now. It no longer lapses: only
/// [`end_tier_change`] ends it. The caller holds the account.
pub async fn send_tier_change(
	tx: &mut dyn TransactionExecutor,
	account: Uuid,
	change: Uuid,
	sender: &str,
	now: DateTime<Utc>,
	until: DateTime<Utc>,
) -> Result<()> {
	execute(
		tx,
		Query::update()
			.table(Alias::new(BillingAccount::table_name()))
			.value(Alias::new("pending_until"), until)
			.value(Alias::new("pending_sent_at"), now)
			.value(Alias::new("pending_sender"), sender.to_owned())
			.and_where(Expr::col("id").eq(Expr::value(account)))
			.and_where(Expr::col("pending_change").eq(Expr::value(change))),
	)
	.await
}

/// The accounts with a change that only the processor can settle at `now`.
pub async fn unsettled_accounts(
	tx: &mut dyn TransactionExecutor,
	now: DateTime<Utc>,
) -> Result<Vec<AccountRow>> {
	let query = select(BillingAccount::table_name(), &ACCOUNT_COLUMNS)
		.and_where(Expr::col("pending_sent_at").is_not_null())
		.and_where(Expr::col("pending_until").lte(Expr::value(now)))
		.order_by(Alias::new("id"), reinhardt::query::Order::Asc)
		.to_owned();
	fetch(tx, &query).await
}

/// Ends `change` if it is still the account's change in flight.
pub async fn end_tier_change(
	tx: &mut dyn TransactionExecutor,
	account: Uuid,
	change: Uuid,
) -> Result<()> {
	execute(
		tx,
		Query::update()
			.table(Alias::new(BillingAccount::table_name()))
			.value(Alias::new("pending_tier"), None::<String>)
			.value(Alias::new("pending_change"), None::<Uuid>)
			.value(Alias::new("pending_until"), None::<DateTime<Utc>>)
			.value(Alias::new("pending_sent_at"), None::<DateTime<Utc>>)
			.value(Alias::new("pending_sender"), None::<String>)
			.value_expr(Alias::new("limits_revision"), next_revision())
			.and_where(Expr::col("id").eq(Expr::value(account)))
			.and_where(Expr::col("pending_change").eq(Expr::value(change))),
	)
	.await
}

pub async fn accounts_of(
	outside: &mut aidash_application::OutsideTx,
	pool: &Pool,
	owner: Uuid,
) -> Result<Vec<AccountRow>> {
	let query = select(BillingAccount::table_name(), &ACCOUNT_COLUMNS)
		.and_where(Expr::col("owner_identity").eq(Expr::value(owner)))
		.order_by(Alias::new("created_at"), reinhardt::query::Order::Asc)
		.order_by(Alias::new("id"), reinhardt::query::Order::Asc)
		.to_owned();
	pool.atomic_with(outside, &TenancyScope::NoTenant, async |tx| {
		fetch(tx, &query).await
	})
	.await
}

/// The account `id`, held against concurrent attachments and Tier changes
/// until the transaction ends.
pub async fn lock_account(
	tx: &mut dyn TransactionExecutor,
	id: Uuid,
) -> Result<Option<AccountRow>> {
	let query = select(BillingAccount::table_name(), &ACCOUNT_COLUMNS)
		.and_where(Expr::col("id").eq(Expr::value(id)))
		.lock(reinhardt::query::LockType::Update)
		.to_owned();
	Ok(fetch::<AccountRow>(tx, &query).await?.into_iter().next())
}

pub async fn account(
	outside: &mut aidash_application::OutsideTx,
	pool: &Pool,
	id: Uuid,
) -> Result<Option<AccountRow>> {
	let query = select(BillingAccount::table_name(), &ACCOUNT_COLUMNS)
		.and_where(Expr::col("id").eq(Expr::value(id)))
		.to_owned();
	Ok(pool
		.atomic_with(outside, &TenancyScope::NoTenant, async |tx| {
			fetch::<AccountRow>(tx, &query).await
		})
		.await?
		.into_iter()
		.next())
}

/// A Tenant is covered by its attachment until it is purged: a deleted Tenant
/// in its grace period still holds its slot, and a purge frees it.
const NOT_PURGED: &str = "NOT EXISTS (SELECT 1 FROM tenant_deletions d \
	WHERE d.tenant = billing_attachments.tenant AND d.purged_at IS NOT NULL)";

#[derive(serde::Deserialize)]
struct TenantRow {
	tenant: String,
}

/// The Tenants `account` covers.
pub async fn covered_tenants(
	tx: &mut dyn TransactionExecutor,
	account: Uuid,
) -> Result<Vec<String>> {
	let query = select(BillingAttachment::table_name(), &["tenant"])
		.and_where(Expr::col("account_id").eq(Expr::value(account)))
		.and_where(Expr::cust(NOT_PURGED))
		.to_owned();
	Ok(fetch::<TenantRow>(tx, &query)
		.await?
		.into_iter()
		.map(|row| row.tenant)
		.collect())
}

#[derive(serde::Deserialize)]
struct AttachmentRow {
	account_id: Uuid,
}

pub async fn attached_account(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
) -> Result<Option<Uuid>> {
	let query = select(BillingAttachment::table_name(), &["account_id"])
		.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
		.to_owned();
	Ok(fetch::<AttachmentRow>(tx, &query)
		.await?
		.into_iter()
		.next()
		.map(|row| row.account_id))
}

#[derive(serde::Deserialize)]
struct ExistsRow {
	deleted: bool,
}

/// Whether the Tenant has a root record, and if so whether its Deletion is
/// recorded and not restored.
pub async fn tenant_deleted(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
) -> Result<Option<bool>> {
	let query = Query::select()
		.expr_as(
			Expr::cust(
				"EXISTS (SELECT 1 FROM tenant_deletions d \
				 WHERE d.tenant = tenants.name AND d.restored_at IS NULL)",
			),
			Alias::new("deleted"),
		)
		.from(Alias::new("tenants"))
		.and_where(Expr::col("name").eq(Expr::value(tenant)))
		.to_owned();
	Ok(fetch::<ExistsRow>(tx, &query)
		.await?
		.into_iter()
		.next()
		.map(|row| row.deleted))
}

#[derive(serde::Deserialize)]
pub struct ConsentRow {
	pub party: String,
	pub identity_id: Uuid,
}

/// The consents that are still valid for attaching `tenant` to `account`.
pub async fn consents(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	account: Uuid,
	now: DateTime<Utc>,
) -> Result<Vec<ConsentRow>> {
	let query = select(
		BillingAttachmentConsent::table_name(),
		&["party", "identity_id"],
	)
	.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
	.and_where(Expr::col("account_id").eq(Expr::value(account)))
	.and_where(Expr::col("expires_at").gt(Expr::value(now)))
	.to_owned();
	fetch(tx, &query).await
}

/// Records `party`'s consent, replacing its earlier one and removing the
/// consents of that Tenant that have expired.
pub async fn consent(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	account: Uuid,
	party: &str,
	identity: Uuid,
	now: DateTime<Utc>,
	expires_at: DateTime<Utc>,
) -> Result<()> {
	execute(
		tx,
		Query::delete()
			.from_table(Alias::new(BillingAttachmentConsent::table_name()))
			.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
			.and_where(
				Expr::col("expires_at")
					.lte(Expr::value(now))
					.or(Expr::col("account_id")
						.eq(Expr::value(account))
						.and(Expr::col("party").eq(Expr::value(party)))),
			),
	)
	.await?;
	execute(
		tx,
		Query::insert()
			.into_table(Alias::new(BillingAttachmentConsent::table_name()))
			.columns(
				[
					"id",
					"tenant",
					"account_id",
					"party",
					"identity_id",
					"created_at",
					"expires_at",
				]
				.map(Alias::new),
			)
			.values_panic([
				IntoValue::into_value(Uuid::new_v4()),
				IntoValue::into_value(tenant.to_owned()),
				IntoValue::into_value(account),
				IntoValue::into_value(party.to_owned()),
				IntoValue::into_value(identity),
				IntoValue::into_value(now),
				IntoValue::into_value(expires_at),
			]),
	)
	.await?;
	Ok(())
}

#[derive(serde::Deserialize)]
struct ClockRow {
	now: DateTime<Utc>,
}

/// The database's current wall clock, not the transaction's start time.
/// Attachment callers read it only after acquiring the Tenant capacity lock.
pub async fn database_now(tx: &mut dyn TransactionExecutor) -> Result<DateTime<Utc>> {
	let query = Query::select()
		.expr_as(
			SimpleExpr::FunctionCall("clock_timestamp".into_iden(), vec![]),
			Alias::new("now"),
		)
		.to_owned();
	fetch::<ClockRow>(tx, &query)
		.await?
		.into_iter()
		.next()
		.map(|row| row.now)
		.ok_or_else(|| Error::Invalid("the database clock returned no instant".into()))
}

/// Moves coverage, the current attachment, and consent consumption atomically.
/// The caller holds the receiving account lock followed by the Tenant capacity
/// lock, has ruled out an unchanged attachment, and obtained `now` after locking.
/// Serialized service writes keep intervals disjoint; storage additionally
/// requires positive closed spans and at most one open interval per Tenant.
pub async fn attach(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	account: Uuid,
	administrator: Uuid,
	owner: Uuid,
	now: DateTime<Utc>,
) -> Result<()> {
	execute(
		tx,
		Query::update()
			.table(Alias::new(BillingCoveragePeriod::table_name()))
			.value(Alias::new("ends_at"), now)
			.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
			.and_where(Expr::col("ends_at").is_null()),
	)
	.await?;
	execute(
		tx,
		Query::insert()
			.into_table(Alias::new(BillingCoveragePeriod::table_name()))
			.columns(
				[
					"id",
					"tenant",
					"account_id",
					"starts_at",
					"ends_at",
					"consented_by_administrator",
					"consented_by_owner",
				]
				.map(Alias::new),
			)
			.values_panic([
				IntoValue::into_value(Uuid::new_v4()),
				IntoValue::into_value(tenant.to_owned()),
				IntoValue::into_value(account),
				IntoValue::into_value(now),
				IntoValue::into_value(None::<DateTime<Utc>>),
				IntoValue::into_value(administrator),
				IntoValue::into_value(owner),
			]),
	)
	.await?;
	execute(
		tx,
		Query::insert()
			.into_table(Alias::new(BillingAttachment::table_name()))
			.columns(
				[
					"tenant",
					"account_id",
					"attached_at",
					"consented_by_administrator",
					"consented_by_owner",
				]
				.map(Alias::new),
			)
			.values_panic([
				IntoValue::into_value(tenant.to_owned()),
				IntoValue::into_value(account),
				IntoValue::into_value(now),
				IntoValue::into_value(administrator),
				IntoValue::into_value(owner),
			])
			.on_conflict(
				OnConflict::column(Alias::new("tenant"))
					.update_columns(
						[
							"account_id",
							"attached_at",
							"consented_by_administrator",
							"consented_by_owner",
						]
						.map(Alias::new),
					)
					.to_owned(),
			),
	)
	.await?;
	execute(
		tx,
		Query::delete()
			.from_table(Alias::new(BillingAttachmentConsent::table_name()))
			.and_where(Expr::col("tenant").eq(Expr::value(tenant))),
	)
	.await?;
	Ok(())
}

// What admission needs to know about a Tenant

pub struct TenantFacts {
	pub personal: bool,
	pub creator: Option<Uuid>,
	pub account: Option<Uuid>,
	/// The Tier that a change of the account's Subscription in flight asked for.
	pub pending_tier: Option<String>,
	/// The External Identity of each enabled Mapping.
	pub mappings: Vec<Uuid>,
}

#[derive(serde::Deserialize)]
struct RootRow {
	personal: bool,
	created_by_identity: Option<Uuid>,
	created_by_kind: String,
}

#[derive(serde::Deserialize)]
struct MappingRow {
	identity_id: Uuid,
}

/// `None` for a name with no root record.
pub async fn tenant_facts(
	outside: &mut aidash_application::OutsideTx,
	pool: &Pool,
	tenant: &str,
) -> Result<Option<TenantFacts>> {
	let root = select(
		"tenants",
		&["personal", "created_by_identity", "created_by_kind"],
	)
	.and_where(Expr::col("name").eq(Expr::value(tenant)))
	.to_owned();
	let (root, account, pending_tier) = pool
		.atomic_with(outside, &TenancyScope::NoTenant, async |tx| {
			let root = fetch::<RootRow>(tx, &root).await?.into_iter().next();
			let account = attached_account(tx, tenant).await?;
			let pending_tier = match account {
				Some(account) => {
					let query = select(BillingAccount::table_name(), &ACCOUNT_COLUMNS)
						.and_where(Expr::col("id").eq(Expr::value(account)))
						.to_owned();
					let now = database_now(tx).await?;
					fetch::<AccountRow>(tx, &query)
						.await?
						.first()
						.and_then(|row| row.pending_tier(now).map(ToOwned::to_owned))
				}
				None => None,
			};
			Ok((root, account, pending_tier))
		})
		.await?;
	let Some(root) = root else {
		return Ok(None);
	};
	let mappings = select("dashboard_mappings", &["identity_id"])
		.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
		.and_where(Expr::col("enabled").eq(Expr::value(true)))
		.to_owned();
	let mappings = pool
		.atomic_with(outside, &TenancyScope::tenant(tenant)?, async |tx| {
			fetch::<MappingRow>(tx, &mappings).await
		})
		.await?;
	Ok(Some(TenantFacts {
		personal: root.personal,
		// A Deployment Administrator who created the Tenant is not its creator
		// for the Free Tier: only an External Identity creating a Personal
		// Tenant gets one.
		creator: (root.created_by_kind == "identity")
			.then_some(root.created_by_identity)
			.flatten(),
		account,
		pending_tier,
		mappings: mappings.into_iter().map(|row| row.identity_id).collect(),
	}))
}

// Usage

/// A Tenant Deletion's span: from the time it was recorded to the time it was
/// restored, if it was.
pub type Deletion = (DateTime<Utc>, Option<DateTime<Utc>>);

#[derive(serde::Deserialize)]
struct DeletionRow {
	tenant: String,
	deleted_at: DateTime<Utc>,
	restored_at: Option<DateTime<Utc>>,
}

pub async fn deletions(
	tx: &mut dyn TransactionExecutor,
	tenants: &[String],
) -> Result<BTreeMap<String, Vec<Deletion>>> {
	let mut found = BTreeMap::<String, Vec<Deletion>>::new();
	if tenants.is_empty() {
		return Ok(found);
	}
	let query = select("tenant_deletions", &["tenant", "deleted_at", "restored_at"])
		.and_where(Expr::col("tenant").is_in(tenants.iter().cloned()))
		.to_owned();
	for row in fetch::<DeletionRow>(tx, &query).await? {
		found
			.entry(row.tenant)
			.or_default()
			.push((row.deleted_at, row.restored_at));
	}
	Ok(found)
}

/// The Execution Pod milliseconds metered for `tenant` since `since`.
pub async fn pod_millis_since(
	outside: &mut aidash_application::OutsideTx,
	pool: &Pool,
	tenant: &str,
	since: DateTime<Utc>,
) -> Result<u64> {
	let query = select(BillingPodUsage::table_name(), &["billable_ns"])
		.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
		.and_where(Expr::col("ended_ns").gte(Expr::value(super::facts::nanos(since)?)))
		.to_owned();
	let rows = pool
		.atomic_with(outside, &TenancyScope::NoTenant, async |tx| {
			fetch::<PreciseTotal>(tx, &query).await
		})
		.await?;
	let nanos: u128 = rows.iter().map(|r| r.billable_ns as u128).sum();
	u64::try_from(nanos / 1_000_000)
		.map_err(|_| Error::Invalid("usage total exceeds supported report range".into()))
}

#[derive(serde::Deserialize)]
struct PreciseTotal {
	billable_ns: i64,
}

#[derive(serde::Deserialize)]
struct BytesRow {
	bytes: i64,
}

/// The bytes of the latest sample of `tenant`, or none yet.
pub async fn latest_storage_bytes(
	outside: &mut aidash_application::OutsideTx,
	pool: &Pool,
	tenant: &str,
) -> Result<u64> {
	let query = select(BillingStorageSample::table_name(), &["bytes"])
		.and_where(Expr::col("status").ne(Expr::value("exempt")))
		.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
		.order_by(Alias::new("sampled_at"), reinhardt::query::Order::Desc)
		.limit(1)
		.to_owned();
	let rows = pool
		.atomic_with(outside, &TenancyScope::NoTenant, async |tx| {
			fetch::<BytesRow>(tx, &query).await
		})
		.await?;
	Ok(rows.first().map_or(0, |row| row.bytes.max(0) as u64))
}

/// One day of one Tenant's usage.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, schemars::JsonSchema)]
pub struct UsageRow {
	pub tenant: String,
	pub date: NaiveDate,
	/// Execution Pod seconds of the Pods that stopped that UTC day.
	pub pod_seconds: u64,
	/// Bytes of the day's storage sample, if one was taken.
	pub storage_bytes: Option<u64>,
}

#[derive(serde::Deserialize)]
struct DayPods {
	tenant: String,
	ended_at: DateTime<Utc>,
	billable_ns: i64,
}

#[derive(serde::Deserialize)]
struct DayStorage {
	tenant: String,
	sampled_on: NaiveDate,
	bytes: i64,
}

/// The usage of every Tenant from `from` to `to`, both included.
pub async fn usage(
	outside: &mut aidash_application::OutsideTx,
	pool: &Pool,
	from: NaiveDate,
	to: NaiveDate,
) -> Result<Vec<UsageRow>> {
	let (start, end) = (
		from.and_hms_opt(0, 0, 0).expect("midnight").and_utc(),
		to.succ_opt()
			.ok_or_else(|| Error::Invalid("the period ends too late".into()))?
			.and_hms_opt(0, 0, 0)
			.expect("midnight")
			.and_utc(),
	);
	let pods = select(
		BillingPodUsage::table_name(),
		&["tenant", "ended_at", "billable_ns"],
	)
	.and_where(Expr::col("ended_ns").gte(Expr::value(super::facts::nanos(start)?)))
	.and_where(Expr::col("ended_ns").lt(Expr::value(super::facts::nanos(end)?)))
	.to_owned();
	let samples = select(
		BillingStorageSample::table_name(),
		&["tenant", "sampled_on", "bytes"],
	)
	.and_where(Expr::col("status").ne(Expr::value("exempt")))
	.and_where(Expr::col("sampled_on").gte(date(from)))
	.and_where(Expr::col("sampled_on").lte(date(to)))
	.to_owned();
	let (pods, samples) = pool
		.atomic_with(outside, &TenancyScope::NoTenant, async |tx| {
			Ok((
				fetch::<DayPods>(tx, &pods).await?,
				fetch::<DayStorage>(tx, &samples).await?,
			))
		})
		.await?;
	let mut days = BTreeMap::<(String, NaiveDate), (u64, Option<u64>)>::new();
	let mut precise = BTreeMap::<(String, NaiveDate), u128>::new();
	for pod in pods {
		if pod.billable_ns > 0 {
			*precise
				.entry((pod.tenant, pod.ended_at.date_naive()))
				.or_default() += pod.billable_ns as u128;
		}
	}
	for (key, nanos) in precise {
		days.entry(key).or_default().0 = u64::try_from((nanos / 1_000_000).div_ceil(1000))
			.map_err(|_| Error::Invalid("usage total exceeds supported report range".into()))?;
	}
	for sample in samples {
		days.entry((sample.tenant, sample.sampled_on))
			.or_default()
			.1 = Some(sample.bytes.max(0) as u64);
	}
	Ok(days
		.into_iter()
		.map(|((tenant, date), (pod_seconds, storage_bytes))| UsageRow {
			tenant,
			date,
			pod_seconds,
			storage_bytes,
		})
		.collect())
}

/// Deletes what has outlived `cutoff`: metering records, and the attachments
/// of Tenants purged before it. Expired consents go too, then the canceled
/// Subscriptions that ended before `cutoff`, then the Accounts left with no
/// Subscription, attachment, coverage or consent that were created before it.
/// Closed coverage is retained while any frozen segment or sample refers to it. Open coverage survives purge: no authoritative end is known.
pub async fn sweep(
	outside: &mut aidash_application::OutsideTx,
	pool: &Pool,
	cutoff: DateTime<Utc>,
	now: DateTime<Utc>,
) -> Result<()> {
	pool.atomic_with(outside, &TenancyScope::NoTenant, async |tx| {
		let prior = facts::retention(tx, true).await?;
		let cutoff_ns = if cutoff.timestamp() < 0 {
			0
		} else {
			super::facts::nanos(cutoff)?
		};
		if cutoff > database_now(tx).await? {
			return Err(Error::Invalid("retention cutoff is in the future".into()));
		}
		execute(
			tx,
			Query::delete()
				.from_table(Alias::new(BillingUsageSegment::table_name()))
				.and_where(Expr::exists(
					Query::select()
						.expr(Expr::value(1))
						.from(Alias::new(BillingPodUsage::table_name()))
						.and_where(
							Expr::col(("billing_pod_usage", "allocation"))
								.eq(Expr::col(("billing_usage_segments", "allocation"))),
						)
						.and_where(Expr::col("ended_ns").lt(Expr::value(cutoff_ns)))
						.to_owned(),
				)),
		)
		.await?;

		execute(
			tx,
			Query::delete()
				.from_table(Alias::new(BillingPodUsage::table_name()))
				.and_where(Expr::col("ended_ns").lt(Expr::value(cutoff_ns))),
		)
		.await?;
		execute(
			tx,
			Query::delete()
				.from_table(Alias::new(BillingStorageSample::table_name()))
				.and_where(Expr::col("sampled_ns").lt(Expr::value(cutoff_ns))),
		)
		.await?;
		execute(
			tx,
			Query::delete()
				.from_table(Alias::new(BillingCoveragePeriod::table_name()))
				.and_where(Expr::col("ends_at").lt(Expr::value(cutoff)))
				.and_where(Expr::not_exists(
					Query::select()
						.expr(Expr::value(1))
						.from(Alias::new(BillingUsageSegment::table_name()))
						.and_where(
							Expr::col(("billing_usage_segments", "coverage_id"))
								.eq(Expr::col(("billing_coverage_periods", "id"))),
						)
						.to_owned(),
				))
				.and_where(Expr::not_exists(
					Query::select()
						.expr(Expr::value(1))
						.from(Alias::new(BillingStorageSample::table_name()))
						.and_where(
							Expr::col(("billing_storage_samples", "coverage_id"))
								.eq(Expr::col(("billing_coverage_periods", "id"))),
						)
						.to_owned(),
				)),
		)
		.await?;
		execute(
			tx,
			Query::delete()
				.from_table(Alias::new(BillingAttachment::table_name()))
				// The instant is formatted by chrono, never taken from a caller.
				.and_where(Expr::cust(format!(
					"EXISTS (SELECT 1 FROM tenant_deletions d WHERE d.tenant = \
					 billing_attachments.tenant AND d.purged_at < '{}'::timestamptz)",
					cutoff.to_rfc3339()
				))),
		)
		.await?;
		execute(
			tx,
			Query::delete()
				.from_table(Alias::new(BillingAttachmentConsent::table_name()))
				.and_where(Expr::col("expires_at").lte(Expr::value(now))),
		)
		.await?;
		// `updated_at` is when Aidash learned of the cancellation, the closest
		// record it keeps of when the Subscription ended.
		execute(
			tx,
			Query::delete()
				.from_table(Alias::new(BillingSubscription::table_name()))
				.and_where(Expr::col("status").eq(Expr::value(Status::Canceled.as_str())))
				.and_where(Expr::col("updated_at").lt(Expr::value(cutoff))),
		)
		.await?;
		// Subscriptions that ended before the cutoff are gone by now, so an
		// Account with none left ended its last one before it. The creation
		// check covers an Account that never had one. A live consent names the
		// Account and blocks the delete through the foreign key, so the Account
		// waits until that consent expires.
		execute(
			tx,
			Query::delete()
				.from_table(Alias::new(BillingAccount::table_name()))
				.and_where(Expr::col("created_at").lt(Expr::value(cutoff)))
				.and_where(Expr::cust(
					"NOT EXISTS (SELECT 1 FROM billing_subscriptions s \
					 WHERE s.account_id = billing_accounts.id)",
				))
				.and_where(Expr::cust(
					"NOT EXISTS (SELECT 1 FROM billing_attachments a \
					 WHERE a.account_id = billing_accounts.id)",
				))
				.and_where(Expr::cust(
					"NOT EXISTS (SELECT 1 FROM billing_attachment_consents c \
					 WHERE c.account_id = billing_accounts.id)",
				))
				.and_where(Expr::not_exists(
					Query::select()
						.expr(Expr::value(1))
						.from(Alias::new(BillingCoveragePeriod::table_name()))
						.and_where(
							Expr::col(("billing_coverage_periods", "account_id"))
								.eq(Expr::col(("billing_accounts", "id"))),
						)
						.to_owned(),
				)),
		)
		.await?;
		execute(
			tx,
			Query::update()
				.table(Alias::new(BillingRetentionState::table_name()))
				.value(Alias::new("floor_ns"), prior.max(cutoff_ns))
				.and_where(Expr::col("id").eq(Expr::value("history"))),
		)
		.await?;
		Ok(())
	})
	.await
}
