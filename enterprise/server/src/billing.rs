// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

//! What a Tenant pays for, and the limits that follow for all of its Workspaces together.
//! Every charge belongs to its original attempt, even after a lease takeover.
use aidash_application::{OutsideTx, coordination::WorkspaceState};
use aidash_domain::{RunPhase, TenantId, budgets::Purpose, tenant::TenantRole};
use aidash_server::{
	Error, Result, Store,
	database::{native::query_scalar, scope::DatabaseScope},
	http::{Actor, Reply, Request},
	lock_tenant,
	models::{Identities, TenantMembers, Tenants},
};
use chrono::{DateTime, Utc};
use reinhardt::{
	db::orm::{AtomicTransaction, Model},
	model,
};
use serde::{Deserialize, Serialize};
use std::num::NonZeroU16;
use uuid::Uuid;

#[model(app_label = "billing", table_name = "tenant_billing")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Billing {
	#[field(primary_key = true)]
	tenant_id: Uuid,
	#[field(null = true)]
	slot_limit: Option<i32>,
	#[field(field_type = "text", null = true)]
	plan: Option<String>,
	#[field(null = true)]
	subscription_slots: Option<i32>,
	#[field(field_type = "text", null = true)]
	status: Option<String>,
	#[field(null = true)]
	grace_ends_at: Option<DateTime<Utc>>,
	#[field(null = true)]
	monthly_cap_nanocredits: Option<i64>,
	#[field(field_type = "text", null = true)]
	portal_url: Option<String>,
}

impl Billing {
	fn unconfigured(tenant: TenantId) -> Self {
		Self {
			tenant_id: tenant.get(),
			slot_limit: None,
			plan: None,
			subscription_slots: None,
			status: None,
			grace_ends_at: None,
			monthly_cap_nanocredits: None,
			portal_url: None,
		}
	}

	async fn load(tx: &mut AtomicTransaction, tenant: TenantId) -> Result<Option<Self>> {
		Ok(Self::objects()
			.filter(Self::field_tenant_id().eq(tenant.get()))
			.all_with_executor(tx)
			.await?
			.pop())
	}

	async fn save(&self, tx: &mut AtomicTransaction, exists: bool) -> Result<()> {
		if exists {
			Self::objects().save_with_executor(tx, self).await?;
		} else {
			Self::objects().insert_with_executor(tx, self).await?;
		}
		Ok(())
	}

	// No subscription means no commercial ceiling. The Task and Worker keep their own limits.
	fn effective_slots(&self, now: DateTime<Utc>) -> Option<i32> {
		let entitlement = match self.status.as_deref() {
			None => None,
			Some("active") => self.subscription_slots,
			Some("past_due") if self.grace_ends_at.is_some_and(|end| now < end) => {
				self.subscription_slots
			}
			_ => Some(0),
		};
		self.slot_limit.into_iter().chain(entitlement).min()
	}
}

/// A payment processor supplies the entitlement. An Owner may only lower it.
pub struct Subscription {
	pub plan: String,
	pub slots: NonZeroU16,
	/// What the plan lets the whole Tenant spend in a month. `None` sets no limit.
	pub monthly_cap_nanocredits: Option<i64>,
	/// Where an Owner manages the payment.
	pub portal_url: Option<String>,
	pub status: Status,
}

pub enum Status {
	Active,
	PastDue { grace_ends_at: DateTime<Utc> },
	Suspended,
	Canceled,
}

/// Reconciliation and lease acquisition serialize on the same Tenant.
pub async fn apply_subscription(
	store: &Store,
	outside: &mut OutsideTx,
	tenant: TenantId,
	subscription: Subscription,
) -> Result<()> {
	if subscription.plan.trim().is_empty() {
		return Err(Error::Invalid("Missing subscription plan".into()));
	}
	if subscription
		.monthly_cap_nanocredits
		.is_some_and(i64::is_negative)
	{
		return Err(Error::Invalid("Negative subscription spending cap".into()));
	}
	if subscription
		.portal_url
		.as_ref()
		.is_some_and(|url| !url.starts_with("https://"))
	{
		return Err(Error::Invalid("The billing portal needs HTTPS".into()));
	}
	let (status, grace) = match subscription.status {
		Status::Active => ("active", None),
		Status::PastDue { grace_ends_at } => ("past_due", Some(grace_ends_at)),
		Status::Suspended => ("suspended", None),
		Status::Canceled => ("canceled", None),
	};
	store
		.pool
		.atomic_with(
			outside,
			&DatabaseScope::Tenant(tenant.get()),
			async move |tx| {
				lock_tenant(tx, tenant).await?;
				let current = Billing::load(tx, tenant).await?;
				let exists = current.is_some();
				let mut billing = current.unwrap_or_else(|| Billing::unconfigured(tenant));
				billing.plan = Some(subscription.plan);
				billing.subscription_slots = Some(i32::from(subscription.slots.get()));
				billing.status = Some(status.into());
				billing.grace_ends_at = grace;
				billing.monthly_cap_nanocredits = subscription.monthly_cap_nanocredits;
				billing.portal_url = subscription.portal_url;
				billing.save(tx, exists).await
			},
		)
		.await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Change {
	// A required, nullable field. An empty PATCH must never lift a limit.
	#[serde(deserialize_with = "Deserialize::deserialize")]
	slot_limit: Option<NonZeroU16>,
}

/// How many Runs the installation lets work at once (Section 3 of the Phase 2 contract).
/// It bounds a Tenant whose own Slots nothing limits.
fn installation_slots() -> Result<u32> {
	match std::env::var("AIDASH_WORKER_MAX_SLOTS") {
		Ok(slots) => slots
			.parse()
			.map_err(|_| Error::Unavailable("Invalid AIDASH_WORKER_MAX_SLOTS".into())),
		Err(_) => Ok(1024),
	}
}

async fn statement(
	tx: &mut AtomicTransaction,
	tenant: Tenants,
	billing: Billing,
	role: TenantRole,
	now: DateTime<Utc>,
) -> Result<Reply> {
	let owner = Identities::objects()
		.filter(Identities::field_id().eq(tenant.owner_identity_id))
		.all_with_executor(tx)
		.await?
		.pop();
	let slots = match billing.effective_slots(now) {
		Some(slots) => slots.unsigned_abs(),
		None => installation_slots()?,
	};
	Reply::json(serde_json::json!({
		"plan": billing.plan.as_deref().unwrap_or("none"),
		"status": billing.status.as_deref().unwrap_or("unsubscribed"),
		"slots": slots,
		// The tighter of the plan's cap and the Budget that the Tenant set for itself.
		"monthly_budget_nanocredits": billing
			.monthly_cap_nanocredits
			.into_iter()
			.chain(tenant.monthly_budget_nanocredits)
			.min(),
		"portal_url": billing.portal_url.filter(|_| role == TenantRole::Owner),
		"owner_name": owner.and_then(|owner| owner.display_name),
	}))
}

pub async fn handle(
	store: &Store,
	outside: &mut OutsideTx,
	actor: &Actor,
	tenant: TenantId,
	req: &Request,
) -> Result<Reply> {
	if actor.run.is_some() || actor.script.is_some() {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::WrongScope,
		));
	}
	let change = match req.method.as_str() {
		"GET" => None,
		"PATCH" => Some(serde_json::from_slice::<Change>(&req.body)?),
		_ => return Err(Error::NotFound("Tenant billing".into())),
	};
	store
		.pool
		.atomic_with(
			outside,
			&DatabaseScope::Tenant(tenant.get()),
			async move |tx| {
				let now = lock_tenant(tx, tenant).await?;
				let missing = || Error::NotFound("Tenant".into());
				let role: TenantRole = TenantMembers::objects()
					.filter(TenantMembers::field_tenant_id().eq(tenant.get()))
					.filter(TenantMembers::field_identity_id().eq(actor.person.get()))
					.all_with_executor(tx)
					.await?
					.pop()
					.ok_or_else(missing)?
					.role
					.parse()?;
				let row = Tenants::objects()
					.filter(Tenants::field_id().eq(tenant.get()))
					.all_with_executor(tx)
					.await?
					.pop()
					.ok_or_else(missing)?;
				let saved = Billing::load(tx, tenant).await?;
				let exists = saved.is_some();
				let mut billing = saved.unwrap_or_else(|| Billing::unconfigured(tenant));
				if let Some(change) = change {
					if role != TenantRole::Owner {
						return Err(Error::ForbiddenBecause(
							aidash_domain::ForbiddenReason::OwnerOnly,
						));
					}
					billing.slot_limit = change.slot_limit.map(|slots| i32::from(slots.get()));
					billing.save(tx, exists).await?;
				}
				statement(tx, row, billing, role, now).await
			},
		)
		.await
}

pub(crate) struct Limits;

/// Read the current ceiling while holding the same Tenant lock as the admission.
pub async fn effective_slots(
	tx: &mut AtomicTransaction,
	tenant: TenantId,
	now: DateTime<Utc>,
) -> Result<Option<i32>> {
	Ok(Billing::load(tx, tenant)
		.await?
		.and_then(|row| row.effective_slots(now)))
}

/// The Runs at work in the other Workspaces of the Tenant. It holds the Tenant's row from here on.
async fn sibling_slots(tx: &mut AtomicTransaction, now: DateTime<Utc>) -> Result<i64> {
	query_scalar("SELECT public.aidash_tenant_sibling_slots($1) AS taken")
		.bind(now)
		.scalar_one(tx)
		.await
}

#[async_trait::async_trait]
impl aidash_server::store::WorkspaceLimits for Limits {
	async fn admit(
		&self,
		tx: &mut AtomicTransaction,
		before: &WorkspaceState,
		after: &WorkspaceState,
		now: DateTime<Utc>,
	) -> aidash_application::Result<()> {
		// A reduction blocks new leases, never the return of a Slot, a
		// heartbeat or a late receipt on an already dispatched attempt.
		let live = after
			.tasks
			.values()
			.flat_map(|t| t.runs.values())
			.filter(|r| r.phase == RunPhase::Running && !r.lease_has_expired(now));
		let acquired = live.clone().any(|r| {
			before
				.tasks
				.get(&r.task_id)
				.and_then(|t| t.runs.get(&r.id))
				.is_none_or(|old| old.execution_generation != r.execution_generation)
		});
		let reserved: Vec<Purpose> = after
			.reservations
			.iter()
			.filter(|(id, _)| !before.reservations.contains_key(id))
			.map(|(_, new)| new.purpose)
			.collect();
		if !acquired && reserved.is_empty() {
			return Ok(());
		}
		// The count takes the lock under which the ceiling is read.
		let siblings = if acquired {
			sibling_slots(tx, now).await?
		} else {
			0
		};
		let Some(billing) = Billing::load(tx, after.tenant.id).await? else {
			return Ok(());
		};
		if acquired
			&& let Some(cap) = billing.effective_slots(now)
			&& siblings.saturating_add(live.count() as i64) > i64::from(cap)
		{
			return Err(aidash_application::Error::Conflict(
				"No free Tenant Slot".into(),
			));
		}
		// `after` counts the new reservations already, so nothing more has to fit.
		let spending = after
			.tenant_share(now)
			.and(after.elsewhere)
			.under(billing.monthly_cap_nanocredits);
		if reserved
			.into_iter()
			.any(|purpose| !spending.has_room(purpose, 0))
		{
			return Err(aidash_application::Error::BudgetExhausted {
				stop: false,
				message: "The plan of the Tenant has no money left this month".into(),
			});
		}
		Ok(())
	}

	async fn admit_tenant(
		&self,
		tx: &mut AtomicTransaction,
		before: &aidash_application::tenants::TenantState,
		after: &aidash_application::tenants::TenantState,
		_now: DateTime<Utc>,
	) -> aidash_application::Result<()> {
		if after.spending.reserved_nanocredits <= before.spending.reserved_nanocredits {
			return Ok(());
		}
		let Some(billing) = Billing::load(tx, after.tenant.id).await? else {
			return Ok(());
		};
		if !after
			.spending
			.under(billing.monthly_cap_nanocredits)
			.has_room(Purpose::Participant, 0)
		{
			return Err(aidash_application::Error::BudgetExhausted {
				stop: true,
				message: "The plan of the Tenant has no money left this month".into(),
			});
		}
		Ok(())
	}

	fn slots(&self) -> aidash_application::Result<u64> {
		// A Worker serves many independent Tenants. Applying one
		// subscription to the Pod would throttle every other Tenant.
		Ok(u64::MAX)
	}
}
