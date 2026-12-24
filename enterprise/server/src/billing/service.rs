// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

//! The use cases of Billing Accounts. Callers have authenticated the External
//! Identity, or the Tenant Administrator's Mapping, that each acts as.
use super::models::BillingAccount;
use super::nodes::NodeCount;
use super::payments::PaymentState;
use super::rules;
use super::settings::{Settings, Tier};
use super::store::{self, UsageRow};
use aidash_application::{OutsideTx, tenancy::TenancyScope};
use aidash_server::database::{dispatch_provider, native::Pool, run_owner};
use aidash_server::{Error, Result};
use chrono::{DateTime, Duration, NaiveDate, Utc};
use serde::Serialize;
use std::sync::Arc;
use uuid::Uuid;

/// How long one party's consent waits for the other's.
const CONSENT_DAYS: i64 = 7;
const MAX_USAGE_DAYS: i64 = 366;
const LABEL_MAX: usize = 64;

/// How long the payment processor may take to answer a Tier change.
const TIER_CALL_LIMIT: std::time::Duration = std::time::Duration::from_secs(60);
/// How long one request may prepare a Tier change, and how long after it sent
/// the change it may still wait for the answer. Longer than `TIER_CALL_LIMIT`.
const TIER_CHANGE_PENDING_SECONDS: i64 = 300;

/// Why the processor's Tier did not become the account's.
enum TierChangeFailure {
	/// Nothing changed at the processor.
	Settled(Error),
	/// The processor may have made the change.
	UnknownOutcome(Error),
}
use TierChangeFailure::{Settled, UnknownOutcome};

pub struct Billing {
	pub pool: Pool,
	pub settings: Arc<Settings>,
	pub payments: Arc<dyn PaymentState>,
	pub nodes: Arc<dyn NodeCount>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Party {
	/// A Tenant Administrator whom the Tenant's policy allows `billing.attach`.
	TenantAdministrator,
	/// The External Identity that owns the receiving Billing Account.
	AccountOwner,
}

impl Party {
	fn as_str(self) -> &'static str {
		match self {
			Self::TenantAdministrator => "tenant_administrator",
			Self::AccountOwner => "account_owner",
		}
	}

	fn other(self) -> &'static str {
		match self {
			Self::TenantAdministrator => Self::AccountOwner.as_str(),
			Self::AccountOwner => Self::TenantAdministrator.as_str(),
		}
	}
}

/// What a consent did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Consented {
	/// Recorded; the Tenant is attached once the other party consents too.
	AwaitingOtherParty,
	Attached,
}

#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct AccountView {
	pub id: Uuid,
	pub label: String,
	pub created_at: DateTime<Utc>,
	pub tier: Option<String>,
	pub status: Option<String>,
	pub grace_ends_at: Option<DateTime<Utc>>,
	pub tenants: Vec<String>,
}

#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct TierView {
	pub name: String,
	pub tenants: u32,
	pub nodes: u32,
	pub pod_seconds: u64,
	pub storage_bytes: u64,
}

fn refused(refusal: rules::LimitRefusal) -> Error {
	Error::Conflict(refusal.code().into())
}

fn count(tenants: usize) -> u32 {
	u32::try_from(tenants).unwrap_or(u32::MAX)
}

impl Billing {
	/// The Tiers a Billing Account can subscribe to, Free apart.
	pub fn tiers(&self) -> Vec<TierView> {
		self.settings
			.tiers
			.iter()
			.filter(|(name, _)| self.settings.paid(name).is_some())
			.map(|(name, tier)| TierView {
				name: name.clone(),
				tenants: tier.tenants,
				nodes: tier.nodes,
				pod_seconds: tier.pod_seconds,
				storage_bytes: tier.storage_bytes,
			})
			.collect()
	}

	pub async fn create_account(
		&self,
		outside: &mut aidash_application::OutsideTx,
		owner: Uuid,
		label: &str,
	) -> Result<BillingAccount> {
		let label = label.trim();
		if label.is_empty()
			|| label.chars().count() > LABEL_MAX
			|| label.chars().any(char::is_control)
		{
			return Err(Error::Invalid(
				"a Billing Account label needs 1 to 64 characters without control characters"
					.into(),
			));
		}
		store::create_account(outside, &self.pool, owner, label).await
	}

	/// The accounts `owner` owns, with their Subscriptions and Tenants.
	pub async fn accounts(
		&self,
		outside: &mut aidash_application::OutsideTx,
		owner: Uuid,
	) -> Result<Vec<AccountView>> {
		let mut views = Vec::new();
		for account in store::accounts_of(outside, &self.pool, owner).await? {
			let subscription = self.payments.subscription(outside, account.id).await?;
			let tenants = self
				.pool
				.atomic_with(outside, &TenancyScope::NoTenant, async |tx| {
					store::covered_tenants(tx, account.id).await
				})
				.await?;
			views.push(AccountView {
				id: account.id,
				label: account.label,
				created_at: account.created_at,
				tier: subscription.as_ref().map(|s| s.tier.clone()),
				status: subscription.as_ref().map(|s| s.status.as_str().into()),
				grace_ends_at: subscription.and_then(|s| s.grace_ends_at),
				tenants,
			});
		}
		Ok(views)
	}

	async fn owned(
		&self,
		outside: &mut aidash_application::OutsideTx,
		owner: Uuid,
		account: Uuid,
	) -> Result<store::AccountRow> {
		store::account(outside, &self.pool, account)
			.await?
			.filter(|row| row.owner_identity == owner)
			.ok_or_else(|| Error::NotFound("billing account".into()))
	}

	/// Moves the account's Subscription to `tier`, which the account's Tenants
	/// must fit: the Tenant limit and the Node limit both count.
	///
	/// No transaction stays open while the processor works (ADR 0234), so the
	/// change is recorded first. From then on Node creation, restoring a Node and
	/// attaching a Tenant keep to the smaller of both Tiers' limits, and the
	/// counts read afterwards cannot grow past `tier`. A request that takes too
	/// long to prepare loses the change and does not send it. A change that was
	/// sent keeps the smaller limits until its outcome is known.
	pub async fn change_tier(&self, owner: Uuid, account: Uuid, tier: &str) -> Result<()> {
		let target: &Tier = self
			.settings
			.paid(tier)
			.ok_or_else(|| Error::Invalid("unknown Tier".into()))?;
		let change = Uuid::new_v4();
		run_owner(aidash_server::database::run_root(async |outside| {
			let row = self.owned(outside, owner, account).await?;
			self.settle_tier_change(outside, &row).await?;
			let tenants = self
				.pool
				.atomic_with(outside, &TenancyScope::NoTenant, async |tx| {
					let row = store::lock_account(tx, account)
						.await?
						.ok_or_else(|| Error::NotFound("billing account".into()))?;
					if row.owner_identity != owner {
						return Err(Error::NotFound("billing account".into()));
					}
					let mut tenants = store::covered_tenants(tx, account).await?;
					tenants.sort();
					for tenant in &tenants {
						aidash_server::authorization::services::nodes::lock_capacity(tx, tenant)
							.await?;
					}
					let now = store::database_now(tx).await?;
					if row.pending_tier(now).is_some() {
						return Err(Error::Conflict("tier_change_in_progress".into()));
					}
					let until = now + Duration::seconds(TIER_CHANGE_PENDING_SECONDS);
					store::begin_tier_change(tx, account, tier, change, until).await?;
					Ok(tenants)
				})
				.await?;
			let ready = match self
				.tier_change_fits(outside, account, target, &tenants)
				.await
			{
				Ok(()) => self.send_tier_change(outside, owner, account, change).await,
				refused => refused,
			};
			let outcome = match ready {
				Ok(()) => outside
					.deadline(TIER_CALL_LIMIT)
					.run(dispatch_provider(outside, async || {
						self.payments.change_tier(account, tier).await
					}))
					.await
					.map_err(|_| {
						// The processor may still have changed the Subscription.
						UnknownOutcome(Error::Unavailable(
							"the payment processor did not answer in time".into(),
						))
					})
					.and_then(|sent| {
						sent.map_err(|error| match error {
							Error::Conflict(_) | Error::Invalid(_) => Settled(error),
							error => UnknownOutcome(error),
						})
					}),
				Err(refused) => Err(Settled(refused)),
			};
			let error = match outcome {
				Ok(()) => None,
				Err(Settled(error)) => Some(error),
				// The smaller limits stay until the change is reconciled.
				Err(UnknownOutcome(error)) => return Err(error),
			};
			let ended = self
				.pool
				.atomic_with(outside, &TenancyScope::NoTenant, async |tx| {
					store::end_tier_change(tx, account, change).await
				})
				.await;
			if let Err(error) = ended {
				// It is reconciled or lapses later; the outcome stands.
				tracing::warn!(%account, %error, "a settled Tier change stayed pending");
			}
			error.map_or(Ok(()), Err)
		}))
		.await
	}

	/// Marks `change` as sent, if this request still owns it and the account
	/// still belongs to `owner`. The limits it recorded held without a break
	/// until now, so what [`Self::tier_change_fits`] counted still fits.
	async fn send_tier_change(
		&self,
		outside: &mut OutsideTx,
		owner: Uuid,
		account: Uuid,
		change: Uuid,
	) -> Result<()> {
		self.pool
			.atomic_with(outside, &TenancyScope::NoTenant, async |tx| {
				let row = store::lock_account(tx, account)
					.await?
					.filter(|row| row.owner_identity == owner)
					.ok_or_else(|| Error::NotFound("billing account".into()))?;
				let now = store::database_now(tx).await?;
				if row.pending_change(now) != Some(change) {
					return Err(Error::Conflict("tier_change_expired".into()));
				}
				let until = now + Duration::seconds(TIER_CHANGE_PENDING_SECONDS);
				store::send_tier_change(tx, account, change, self.payments.name(), now, until).await
			})
			.await
	}

	/// Asks the processor what became of a change that `row`'s account sent and
	/// nobody waits for any more, then ends it. A change that went out through
	/// another processor stays: this one cannot tell what became of it.
	async fn settle_tier_change(
		&self,
		outside: &mut OutsideTx,
		row: &store::AccountRow,
	) -> Result<()> {
		let account = row.id;
		let Some(change) = row.unsettled_change(Utc::now()) else {
			return Ok(());
		};
		if !row.sent_through(self.payments.name()) {
			return Err(Error::Unavailable(
				"another payment processor has this Tier change".into(),
			));
		}
		outside
			.deadline(TIER_CALL_LIMIT)
			.run(dispatch_provider(outside, async || {
				self.payments.reconcile_tier(account).await
			}))
			.await
			.map_err(|_| {
				Error::Unavailable("the payment processor did not answer in time".into())
			})??;
		self.pool
			.atomic_with(outside, &TenancyScope::NoTenant, async |tx| {
				store::end_tier_change(tx, account, change).await
			})
			.await
	}

	/// Settles every Tier change whose outcome stayed unknown. One account's
	/// failure leaves its smaller limits in place and does not stop the others.
	pub async fn reconcile_tier_changes(&self) -> Result<()> {
		run_owner(aidash_server::database::run_root(async |outside| {
			let rows = self
				.pool
				.atomic_with(outside, &TenancyScope::NoTenant, async |tx| {
					let now = store::database_now(tx).await?;
					store::unsettled_accounts(tx, now).await
				})
				.await?;
			for row in rows {
				if let Err(error) = self.settle_tier_change(outside, &row).await {
					tracing::warn!(account = %row.id, %error, "a Tier change stays unsettled");
				}
			}
			Ok(())
		}))
		.await
	}

	/// Checks a recorded Tier change against what the account covers now.
	async fn tier_change_fits(
		&self,
		outside: &mut OutsideTx,
		account: Uuid,
		target: &Tier,
		tenants: &[String],
	) -> Result<()> {
		let subscription = dispatch_provider(outside, async || {
			self.payments.subscription(outside, account).await
		})
		.await?;
		if subscription.is_none() {
			return Err(refused(rules::LimitRefusal::NoActiveSubscription));
		}
		let mut most_nodes = 0;
		for tenant in tenants {
			most_nodes = most_nodes.max(self.nodes.nodes(tenant).await?);
		}
		match rules::tier_change_refusal(target, count(tenants.len()), most_nodes) {
			Some(refusal) => Err(refused(refusal)),
			None => Ok(()),
		}
	}

	/// Records `party`'s consent, by `identity`, to attaching `tenant` to
	/// `account`, and attaches it once the other party has consented too.
	/// The caller has authenticated `identity` as `party`; for the account's
	/// owner this checks that it owns the account.
	///
	/// Uses Read → Call → Write so that `PaymentState::subscription` does not run
	/// while a database transaction is open (ADR 0234). The account's revision
	/// tells whether that answer still holds; the Nodes are counted under the
	/// Tenant's capacity lock.
	pub async fn consent(
		&self,
		party: Party,
		identity: Uuid,
		tenant: &str,
		account: Uuid,
	) -> Result<Consented> {
		enum Preflight {
			Attached,
			ReadyToAttach { revision: i64 },
			Waiting,
		}
		enum Attempt {
			Done(Consented),
			NeedPrefetch { revision: i64 },
		}
		run_owner(aidash_server::database::run_root(async |outside| {
			let mut prefetched: Option<(Option<super::payments::Subscription>, i64)> = None;
			loop {
				if prefetched.is_none() {
					let preflight = self
						.pool
						.scoped_with(outside, &TenancyScope::NoTenant, async |tx| {
							let row = store::lock_account(&mut **tx, account)
								.await?
								.ok_or_else(|| Error::NotFound("billing account".into()))?;
							if party == Party::AccountOwner && row.owner_identity != identity {
								return Err(Error::NotFound("billing account".into()));
							}
							if store::tenant_deleted(&mut **tx, tenant).await? != Some(false) {
								return Err(Error::NotFound("tenant".into()));
							}
							if store::attached_account(&mut **tx, tenant).await? == Some(account) {
								return Ok(Preflight::Attached);
							}
							let now = store::database_now(&mut **tx).await?;
							let consents = store::consents(&mut **tx, tenant, account, now).await?;
							if consents.iter().any(|c| c.party == party.other()) {
								Ok(Preflight::ReadyToAttach {
									revision: row.limits_revision,
								})
							} else {
								Ok(Preflight::Waiting)
							}
						})
						.await?;
					match preflight {
						Preflight::Attached => return Ok(Consented::Attached),
						Preflight::ReadyToAttach { revision } => {
							let subscription = dispatch_provider(outside, async || {
								self.payments.subscription(outside, account).await
							})
							.await?;
							prefetched = Some((subscription, revision));
						}
						Preflight::Waiting => {}
					}
				}
				// The Tenant's own scope, in which its Nodes can be counted.
				let scope = TenancyScope::tenant(tenant)?;
				let snapshot = prefetched.as_ref();
				let attempt = self
					.pool
					.atomic_with(outside, &scope, async |tx| {
						let row = store::lock_account(tx, account)
							.await?
							.ok_or_else(|| Error::NotFound("billing account".into()))?;
						if party == Party::AccountOwner && row.owner_identity != identity {
							return Err(Error::NotFound("billing account".into()));
						}
						// Every consent and transition shares the same Tenant serialization,
						// after the receiving account lock. A competing move must not reuse
						// consents that another completed move has already consumed.
						aidash_server::authorization::services::nodes::lock_capacity(tx, tenant)
							.await?;
						if store::tenant_deleted(tx, tenant).await? != Some(false) {
							return Err(Error::NotFound("tenant".into()));
						}
						if store::attached_account(tx, tenant).await? == Some(account) {
							// The caller's authority and Tenant liveness have been checked.
							// No new capacity or consent is needed for an unchanged attachment.
							return Ok(Attempt::Done(Consented::Attached));
						}
						let now = store::database_now(tx).await?;
						let current_consents = store::consents(tx, tenant, account, now).await?;
						if current_consents.iter().any(|c| c.party == party.other())
							&& snapshot.is_none_or(|(_, revision)| *revision != row.limits_revision)
						{
							// The other party consented, or the account's limits changed,
							// since they were read: ask again outside the transaction.
							return Ok(Attempt::NeedPrefetch {
								revision: row.limits_revision,
							});
						}
						store::consent(
							tx,
							tenant,
							account,
							party.as_str(),
							identity,
							now,
							now + Duration::days(CONSENT_DAYS),
						)
						.await?;
						let consents = store::consents(tx, tenant, account, now).await?;
						let Some(other) = consents.iter().find(|c| c.party == party.other()) else {
							return Ok(Attempt::Done(Consented::AwaitingOtherParty));
						};
						let Some((subscription, _)) = snapshot else {
							return Ok(Attempt::NeedPrefetch {
								revision: row.limits_revision,
							});
						};
						let nodes = self.nodes.nodes_in(tx, tenant).await?;
						let (administrator, owner) = match party {
							Party::TenantAdministrator => (identity, other.identity_id),
							Party::AccountOwner => (other.identity_id, identity),
						};
						let covered = store::covered_tenants(tx, account).await?;
						let others = covered.iter().filter(|covered| *covered != tenant).count();
						let pending = row
							.pending_tier(now)
							.and_then(|pending| self.settings.paid(pending));
						let refusal = rules::attach_refusal(
							&self.settings,
							subscription.as_ref(),
							count(others),
							nodes,
							now,
						)
						.or_else(|| rules::tier_change_refusal(pending?, count(others + 1), nodes));
						if let Some(refusal) = refusal {
							return Err(refused(refusal));
						}
						store::attach(tx, tenant, account, administrator, owner, now).await?;
						Ok(Attempt::Done(Consented::Attached))
					})
					.await?;
				match attempt {
					Attempt::Done(outcome) => return Ok(outcome),
					Attempt::NeedPrefetch { revision } => {
						let subscription = dispatch_provider(outside, async || {
							self.payments.subscription(outside, account).await
						})
						.await?;
						prefetched = Some((subscription, revision));
					}
				}
			}
		}))
		.await
	}

	/// The usage of every Tenant over `from..=to`, for a Deployment
	/// Administrator.
	pub async fn usage(
		&self,
		outside: &mut aidash_application::OutsideTx,
		from: NaiveDate,
		to: NaiveDate,
	) -> Result<Vec<UsageRow>> {
		if to < from || (to - from).num_days() >= MAX_USAGE_DAYS {
			return Err(Error::Invalid(
				"a usage report covers one to 366 days, oldest first".into(),
			));
		}
		store::usage(outside, &self.pool, from, to).await
	}

	/// Historical facts of an owned account over an explicit half-open period.
	pub async fn account_usage(
		&self,
		outside: &mut aidash_application::OutsideTx,
		owner: Uuid,
		account: Uuid,
		starts_at: DateTime<Utc>,
		ends_at: DateTime<Utc>,
	) -> Result<super::AccountUsage> {
		self.owned(outside, owner, account).await?;
		store::account_usage(outside, &self.pool, account, starts_at, ends_at).await
	}
}

/// The report as CSV: a header, then one line per Tenant and day.
pub fn csv(rows: &[UsageRow]) -> String {
	fn cell(value: &str) -> String {
		if value.contains([',', '"', '\n', '\r']) {
			format!("\"{}\"", value.replace('"', "\"\""))
		} else {
			value.to_owned()
		}
	}
	let mut text = String::from("tenant,date,pod_seconds,storage_bytes\r\n");
	for row in rows {
		text.push_str(&format!(
			"{},{},{},{}\r\n",
			cell(&row.tenant),
			row.date,
			row.pod_seconds,
			row.storage_bytes
				.map_or_else(String::new, |bytes| bytes.to_string()),
		));
	}
	text
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn the_csv_has_a_header_one_line_per_day_and_an_empty_cell_for_a_missing_sample() {
		let day = NaiveDate::from_ymd_opt(2026, 10, 19).unwrap();
		let rows = [
			UsageRow {
				tenant: "calm-heron-00000000".into(),
				date: day,
				pod_seconds: 90,
				storage_bytes: Some(4096),
			},
			UsageRow {
				tenant: "odd,\"name".into(),
				date: day,
				pod_seconds: 0,
				storage_bytes: None,
			},
		];
		assert_eq!(
			csv(&rows),
			"tenant,date,pod_seconds,storage_bytes\r\n\
			 calm-heron-00000000,2026-10-19,90,4096\r\n\
			 \"odd,\"\"name\",2026-10-19,0,\r\n"
		);
	}
}
