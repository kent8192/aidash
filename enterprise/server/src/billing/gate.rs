// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

//! Whether new work may begin in a Tenant on Cloud. The gate decides from
//! state Aidash already holds: the Billing Account's Subscription as it was
//! last reported, the dunning grace period, and metering records. It never
//! calls the payment processor, so a processor outage leaves running Tenants
//! starting Runs and Sandboxed tools. Reading and export are not gated here,
//! and nothing deletes a Tenant.
use super::meter::month_start;
use super::payments::PaymentState;
use super::rules::{self, Cover};
use super::settings::Settings;
use super::store;
use aidash_application::usage::{Admission, Verdict, Work};
use aidash_domain::offering::Offering;
use aidash_server::database::native::Pool;
use async_trait::async_trait;
use chrono::Utc;
use std::sync::Arc;

pub const FREE_USAGE_EXHAUSTED: &str = "free_usage_exhausted";

pub struct Gate {
	pub pool: Pool,
	pub settings: Arc<Settings>,
	pub payments: Arc<dyn PaymentState>,
	pub offering: Offering,
}

impl Gate {
	/// The Tier that covers `tenant` now, on Cloud. Other Offerings set no
	/// Tier limit. A change of Tier in flight narrows the Node limit to the
	/// smaller of both Tiers.
	async fn tier(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &aidash_domain::tenancy::TenantName,
	) -> aidash_application::Result<Option<super::settings::Tier>> {
		if self.offering != Offering::Cloud {
			return Ok(None);
		}
		let facts = store::tenant_facts(outside, &self.pool, tenant.as_str())
			.await?
			.ok_or(aidash_application::Error::Forbidden)?;
		let subscription = match facts.account {
			Some(account) => self.payments.subscription(account).await?,
			None => None,
		};
		let free_eligible = facts.personal
			&& facts
				.mappings
				.iter()
				.all(|mapping| Some(*mapping) == facts.creator);
		let cover = rules::cover(
			&self.settings,
			subscription.as_ref(),
			free_eligible,
			Utc::now(),
		)
		.map_err(|denied| aidash_application::Error::Conflict(denied.code().into()))?;
		let mut tier = match cover {
			Cover::Free(tier) | Cover::Paid(tier) => tier.clone(),
		};
		// The facts were read before the Subscription, so a change that ended in
		// between shows in the Subscription.
		if let Some(pending) = facts
			.pending_tier
			.and_then(|pending| self.settings.paid(&pending))
		{
			tier.nodes = tier.nodes.min(pending.nodes);
		}
		Ok(Some(tier))
	}
}

#[async_trait]
impl aidash_application::ports::nodes::TierLimits for Gate {
	async fn nodes(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &aidash_domain::tenancy::TenantName,
	) -> aidash_application::Result<Option<u32>> {
		Ok(self.tier(outside, tenant).await?.map(|tier| tier.nodes))
	}

	/// The covering Tier's Duty cap, the only count limit on Duties (#557
	/// decision 16, #1012).
	async fn duties(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &aidash_domain::tenancy::TenantName,
	) -> aidash_application::Result<Option<u32>> {
		Ok(self
			.tier(outside, tenant)
			.await?
			.and_then(|tier| tier.schedules))
	}
}

#[async_trait]
impl Admission for Gate {
	async fn admit(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &str,
		work: Work,
	) -> aidash_application::Result<Verdict> {
		// Dedicated meters and reports usage but charges through its contract.
		if self.offering != Offering::Cloud {
			return Ok(Verdict::Admit);
		}
		let now = Utc::now();
		let Some(facts) = store::tenant_facts(outside, &self.pool, tenant).await? else {
			// No such Tenant: every other boundary refuses it.
			return Ok(Verdict::Admit);
		};
		let subscription = match facts.account {
			Some(account) => self.payments.subscription(account).await?,
			None => None,
		};
		let free_eligible = facts.personal
			&& facts
				.mappings
				.iter()
				.all(|mapping| Some(*mapping) == facts.creator);
		if work == Work::Member {
			// Joining a Personal Tenant that someone already holds ends the Free
			// Tier: it needs an attached account with an active paid Subscription.
			if !facts.personal || facts.mappings.is_empty() {
				return Ok(Verdict::Admit);
			}
			return Ok(
				match rules::cover(&self.settings, subscription.as_ref(), false, now) {
					Ok(_) => Verdict::Admit,
					Err(denied) => Verdict::refuse(denied.code()),
				},
			);
		}
		match rules::cover(&self.settings, subscription.as_ref(), free_eligible, now) {
			Err(denied) => Ok(Verdict::refuse(denied.code())),
			Ok(Cover::Paid(_)) => Ok(Verdict::Admit),
			Ok(Cover::Free(tier)) => {
				let millis =
					store::pod_millis_since(outside, &self.pool, tenant, month_start(now)).await?;
				let storage = store::latest_storage_bytes(outside, &self.pool, tenant).await?;
				Ok(if rules::free_exhausted(tier, millis / 1000, storage) {
					Verdict::refuse(FREE_USAGE_EXHAUSTED)
				} else {
					Verdict::Admit
				})
			}
		}
	}
}
