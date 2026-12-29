// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

//! Every charge belongs to its original attempt, even after a lease takeover.
use aidash_application::OutsideTx;
use aidash_domain::{
	WorkspaceId,
	budgets::{BudgetMonth, ReservationState},
};
use aidash_server::{
	Error, Result, Store,
	database::scope::DatabaseScope,
	http::{Actor, Reply, Request},
	lock_workspace,
	models::{InferenceAttempts, TaskRuns, WorkspaceMembers, Workspaces},
};
use chrono::{DateTime, Utc};
use reinhardt::{
	db::orm::{AtomicTransaction, Model},
	model,
};
use serde::{Deserialize, Serialize};
use std::num::NonZeroU16;
use uuid::Uuid;

#[model(app_label = "billing", table_name = "workspace_billing")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Billing {
	#[field(primary_key = true)]
	workspace_id: Uuid,
	#[field(null = true)]
	slot_limit: Option<i32>,
	#[field(field_type = "text", null = true)]
	tier: Option<String>,
	#[field(null = true)]
	subscription_slots: Option<i32>,
	#[field(field_type = "text", null = true)]
	status: Option<String>,
	#[field(null = true)]
	grace_ends_at: Option<DateTime<Utc>>,
}

impl Billing {
	fn unconfigured(ws: WorkspaceId) -> Self {
		Self {
			workspace_id: ws.get(),
			slot_limit: None,
			tier: None,
			subscription_slots: None,
			status: None,
			grace_ends_at: None,
		}
	}

	async fn load(tx: &mut AtomicTransaction, ws: WorkspaceId) -> Result<Option<Self>> {
		Ok(Self::objects()
			.filter(Self::field_workspace_id().eq(ws.get()))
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
	pub tier: String,
	pub slots: NonZeroU16,
	pub status: Status,
}

pub enum Status {
	Active,
	PastDue { grace_ends_at: DateTime<Utc> },
	Suspended,
	Canceled,
}

/// Reconciliation and lease acquisition serialize on the same Workspace.
pub async fn apply_subscription(
	store: &Store,
	outside: &mut OutsideTx,
	ws: WorkspaceId,
	subscription: Subscription,
) -> Result<()> {
	if subscription.tier.trim().is_empty() {
		return Err(Error::Invalid("Missing subscription tier".into()));
	}
	let (status, grace) = match subscription.status {
		Status::Active => ("active", None),
		Status::PastDue { grace_ends_at } => ("past_due", Some(grace_ends_at)),
		Status::Suspended => ("suspended", None),
		Status::Canceled => ("canceled", None),
	};
	store
		.pool
		.atomic_with(outside, &DatabaseScope::of(ws), async |tx| {
			lock_workspace(tx, ws).await?;
			let current = Billing::load(tx, ws).await?;
			let exists = current.is_some();
			let mut billing = current.unwrap_or_else(|| Billing::unconfigured(ws));
			billing.tier = Some(subscription.tier);
			billing.subscription_slots = Some(i32::from(subscription.slots.get()));
			billing.status = Some(status.into());
			billing.grace_ends_at = grace;
			billing.save(tx, exists).await
		})
		.await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Change {
	// A required, nullable field. An empty PATCH must never lift a limit.
	#[serde(deserialize_with = "Deserialize::deserialize")]
	slot_limit: Option<NonZeroU16>,
}

async fn statement(
	tx: &mut AtomicTransaction,
	workspace: Workspaces,
	billing: Billing,
	now: DateTime<Utc>,
) -> Result<Reply> {
	let month = BudgetMonth::of(now);
	let mut spent = 0_i64;
	let mut reserved = 0_i64;
	for row in InferenceAttempts::objects()
		.filter(InferenceAttempts::field_workspace_id().eq(workspace.id))
		.filter(InferenceAttempts::field_created_at().gte(month.starts_at()))
		.filter(InferenceAttempts::field_created_at().lt(month.ends_at()))
		.all_with_executor(tx)
		.await?
	{
		match row.outcome.parse()? {
			ReservationState::Completed => {
				spent = spent.saturating_add(row.settled_nanocredits.unwrap_or_default())
			}
			ReservationState::Dispatched | ReservationState::Unknown => {
				reserved = reserved.saturating_add(row.reserved_nanocredits)
			}
			ReservationState::Rejected => {}
		}
	}
	let active_slots = TaskRuns::objects()
		.filter(TaskRuns::field_workspace_id().eq(workspace.id))
		.filter(TaskRuns::field_phase().eq("running"))
		.filter(TaskRuns::field_lease_expires_at().gt(Some(now)))
		.count_with_executor(tx)
		.await?;
	Reply::json(serde_json::json!({
		"workspace_id":workspace.id, "month":month,
		"monthly_budget_nanocredits":workspace.monthly_budget_nanocredits,
		"spent_nanocredits":spent, "reserved_nanocredits":reserved,
		"slot_limit":billing.slot_limit, "effective_slots":billing.effective_slots(now),
		"active_slots":active_slots,
		"tier":billing.tier, "status":billing.status, "subscription_slots":billing.subscription_slots,
		"grace_ends_at":billing.grace_ends_at,
	}))
}

pub async fn handle(
	store: &Store,
	outside: &mut OutsideTx,
	actor: &Actor,
	ws: WorkspaceId,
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
		_ => return Err(Error::NotFound("Workspace billing".into())),
	};
	store
		.pool
		.atomic_with(outside, &DatabaseScope::of(ws), async |tx| {
			let now = lock_workspace(tx, ws).await?;
			let member = WorkspaceMembers::objects()
				.filter(WorkspaceMembers::field_workspace_id().eq(ws.get()))
				.filter(WorkspaceMembers::field_identity_id().eq(actor.person.get()))
				.all_with_executor(tx)
				.await?
				.pop()
				.ok_or_else(|| Error::NotFound("Workspace".into()))?;
			let workspace = Workspaces::rows(tx, ws.get())
				.await?
				.pop()
				.ok_or_else(|| Error::NotFound("Workspace".into()))?;
			let saved = Billing::load(tx, ws).await?;
			let exists = saved.is_some();
			let mut billing = saved.unwrap_or_else(|| Billing::unconfigured(ws));
			if let Some(change) = change {
				if workspace.owner_identity_id != actor.person.get() || member.role != "owner" {
					return Err(Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::OwnerOnly,
					));
				}
				billing.slot_limit = change.slot_limit.map(|slots| i32::from(slots.get()));
				billing.save(tx, exists).await?;
			}
			statement(tx, workspace, billing, now).await
		})
		.await
}

pub(crate) struct Limits;

/// Read the current ceiling while holding the same Workspace lock as the admission.
pub async fn effective_slots(
	tx: &mut AtomicTransaction,
	workspace: WorkspaceId,
	now: DateTime<Utc>,
) -> Result<Option<i32>> {
	Ok(Billing::load(tx, workspace)
		.await?
		.and_then(|row| row.effective_slots(now)))
}

#[async_trait::async_trait]
impl aidash_server::store::WorkspaceLimits for Limits {
	async fn admit(
		&self,
		tx: &mut AtomicTransaction,
		before: &aidash_application::coordination::WorkspaceState,
		after: &aidash_application::coordination::WorkspaceState,
		now: DateTime<Utc>,
	) -> aidash_application::Result<()> {
		// A reduction blocks new leases, never the return of a Slot, a
		// heartbeat or a late receipt on an already dispatched attempt.
		let live = after
			.tasks
			.values()
			.flat_map(|t| t.runs.values())
			.filter(|r| r.phase == aidash_domain::RunPhase::Running && !r.lease_has_expired(now));
		let acquired = live.clone().any(|r| {
			before
				.tasks
				.get(&r.task_id)
				.and_then(|t| t.runs.get(&r.id))
				.is_none_or(|old| old.execution_generation != r.execution_generation)
		});
		if acquired
			&& let Some(cap) = effective_slots(tx, after.workspace.id, now).await?
			&& live.count() > cap as usize
		{
			return Err(aidash_application::Error::Conflict(
				"No free Workspace Slot".into(),
			));
		}
		Ok(())
	}

	fn slots(&self) -> aidash_application::Result<u64> {
		// A Worker serves many independent Workspaces. Applying one
		// subscription to the Pod would throttle every other Workspace.
		Ok(u64::MAX)
	}
}
