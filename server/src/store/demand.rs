//! What waits for a Worker, over all Workspaces.
//!
//! KEDA and every Worker ask every few seconds, so a scan takes no lock and writes nothing: nobody
//! who changes a Workspace holds it up. Its answer may be out of date at once. Nothing starts by it,
//! since acquisition decides again under the locks. Only ids and numbers leave the System scope.
use super::*;
use crate::database::scope::SystemScan;
use aidash_application::{coordination::Spending, ports::WorkerScan};
use aidash_domain::{
	TaskStatus,
	scaling::{ActionableUnits, SlotFacts, WorkerDemand},
};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

/// What the autoscaler may ask for in total (ADR 0287).
const MAX_SLOTS: u64 = 1024;
/// The Tasks that keep something for their Goal judges.
const OPEN: [TaskStatus; 2] = [TaskStatus::Active, TaskStatus::WaitingForHuman];

/// What the calls of one month hold and cost.
#[derive(Default)]
struct Calls {
	reserved: i64,
	settled: i64,
}

/// What [`tenants::spending`] gives, without its lock on the Tenant. In the System scope that
/// function has no Tenant to add up, so the sum is made here. The migration `execution/0004` says
/// why each part counts.
async fn spending(tx: &mut Tx, tenant: TenantId, month: BudgetMonth) -> Result<Spending> {
	let (start, end) = (month.starts_at(), month.ends_at());
	let mut total = Spending::default();
	for turn in ConfiguratorMessages::objects()
		.filter(ConfiguratorMessages::field_tenant_id().eq(tenant.get()))
		.filter(ConfiguratorMessages::field_created_at().gte(start))
		.filter(ConfiguratorMessages::field_created_at().lt(end))
		.all_with_executor(tx)
		.await?
	{
		total = total.and(Spending {
			settled_nanocredits: turn.settled_nanocredits.unwrap_or_default(),
			reserved_nanocredits: turn.reserved_nanocredits.unwrap_or_default(),
			judge_headroom_nanocredits: 0,
		});
	}
	let mut calls = BTreeMap::<Uuid, Calls>::new();
	for call in InferenceAttempts::objects()
		.filter(InferenceAttempts::field_tenant_id().eq(tenant.get()))
		.filter(InferenceAttempts::field_created_at().gte(start))
		.filter(InferenceAttempts::field_created_at().lt(end))
		.all_with_executor(tx)
		.await?
	{
		let of = calls.entry(call.workspace_id).or_default();
		match call.settled_nanocredits {
			Some(cost) => of.settled = of.settled.saturating_add(cost),
			None => of.reserved = of.reserved.saturating_add(call.reserved_nanocredits),
		}
	}
	let workspaces = Workspaces::objects()
		.filter(Workspaces::field_tenant_id().eq(tenant.get()))
		.all_with_executor(tx)
		.await?;
	let mut asked = BTreeMap::<Uuid, i64>::new();
	for task in Tasks::objects()
		.filter(Tasks::field_workspace_id().is_in(workspaces.iter().map(|row| row.id)))
		.filter(Tasks::field_status().is_in(OPEN.map(|status| status.to_string())))
		.all_with_executor(tx)
		.await?
	{
		let of = asked.entry(task.workspace_id).or_default();
		*of = of.saturating_add(task.judge_headroom_nanocredits);
	}
	for workspace in workspaces {
		let Calls { reserved, settled } = calls.remove(&workspace.id).unwrap_or_default();
		// The judges of a Workspace cannot spend more than is left of its own Budget.
		let left = workspace
			.monthly_budget_nanocredits
			.map_or(i64::MAX, |limit| {
				limit
					.saturating_sub(reserved)
					.saturating_sub(settled)
					.max(0)
			});
		let asked = asked.remove(&workspace.id).unwrap_or_default();
		total = total.and(Spending {
			settled_nanocredits: settled,
			reserved_nanocredits: reserved,
			judge_headroom_nanocredits: asked.min(left),
		});
	}
	Ok(total)
}

/// What waits in `ws`, or `None` if it was deleted after the scan found it.
async fn units(
	tx: &mut Tx,
	ws: WorkspaceId,
	spent: &mut HashMap<(TenantId, BudgetMonth), Spending>,
) -> app::Result<Option<ActionableUnits>> {
	let mut looks = 1;
	let mut state = loop {
		match Box::pin(load(tx, ws)).await.map_err(app::Error::from) {
			Ok((state, _)) => break state,
			Err(app::Error::NotFound(what)) if ["Workspace", "Tenant"].contains(&&*what) => {
				return Ok(None);
			}
			// A commit came between the tables. Every statement sees what is committed by then.
			Err(error) if looks < UNLOCKED_READS && is_torn(&error) => {
				tracing::debug!(workspace = %ws, %error, "a commit came between the parts of a scan");
				looks += 1;
			}
			Err(error) => return Err(error),
		}
	};
	let now = clock(tx).await?;
	// Without a Budget of the Tenant, what its other Workspaces spend stops nothing here.
	if state.tenant.monthly_budget_nanocredits.is_some() {
		let key = (state.tenant.id, BudgetMonth::of(now));
		let sum = match spent.get(&key) {
			Some(sum) => *sum,
			None => {
				let sum = spending(tx, key.0, key.1).await?;
				spent.insert(key, sum);
				sum
			}
		};
		state.share_tenant_spending(sum, now);
	}
	Ok(Some(state.actionable_units(now)?))
}

impl Store {
	async fn scan(
		&self,
		outside: &mut OutsideTx,
		scan: SystemScan,
	) -> app::Result<Vec<(WorkspaceId, ActionableUnits)>> {
		let scope = DatabaseScope::System(scan);
		let units = self
			.pool
			.atomic_with(outside, &scope, async |tx| {
				// orm-query-exception: DISTINCT scheduler keys across the three sources.
				let mut ids = BTreeSet::new();
				for table in ["tasks", "duties", "uploads"] {
					let (sql, args) = Query::select()
						.distinct()
						.column(Alias::new("workspace_id"))
						.from(Alias::new(table))
						.build(PostgresQueryBuilder);
					for row in
						TransactionExecutor::fetch_all(tx, &sql, convert_values(args)).await?
					{
						ids.insert(WorkspaceId::from(row.get::<Uuid>("workspace_id")?));
					}
				}
				let mut found = Vec::with_capacity(ids.len());
				let mut spent = HashMap::new();
				for ws in ids {
					if let Some(row) = units(tx, ws, &mut spent).await? {
						found.push((ws, row));
					}
				}
				Ok(found)
			})
			.await?;
		Ok(units)
	}
	pub async fn actionable(&self, outside: &mut OutsideTx) -> app::Result<Vec<WorkspaceId>> {
		let mut work = self.scan(outside, SystemScan::ReadyRuns).await?;
		work.sort_by_key(|(_, row)| std::cmp::Reverse(row.oldest_wait));
		Ok(work
			.into_iter()
			.filter(|(_, row)| *row != ActionableUnits::NONE)
			.map(|(ws, _)| ws)
			.collect())
	}
	pub async fn worker_demand(&self, outside: &mut OutsideTx) -> Result<WorkerDemand> {
		let units = self.demand(outside).await?;
		let active = units.iter().map(|u| u.active_runs).sum();
		let read = |key: &str, default: u64| -> Result<u64> {
			match std::env::var(key) {
				Ok(s) => s
					.parse()
					.map_err(|_| Error::Invalid(format!("invalid {key}"))),
				Err(std::env::VarError::NotPresent) => Ok(default),
				Err(e) => Err(Error::Invalid(e.to_string())),
			}
		};
		let most = read("AIDASH_WORKER_CPU_SLOTS", u64::MAX)?
			.min(read("AIDASH_WORKER_MEMORY_SLOTS", u64::MAX)?)
			// Of the whole deployment. The connections of this process say nothing about how many
			// Workers there may be, since each brings its own.
			.min(read("AIDASH_WORKER_MAX_SLOTS", MAX_SLOTS)?);
		let most = if let Some(limits) = &self.limits {
			most.min(limits.slots()?)
		} else {
			most
		};
		let effective_ready = read("AIDASH_EFFECTIVE_READY_SLOTS", active)?.min(most);
		Ok(app::coordination::worker_demand(
			units,
			SlotFacts {
				effective_ready,
				most,
			},
		))
	}
}
#[async_trait::async_trait]
impl WorkerScan for Store {
	async fn demand(&self, outside: &mut OutsideTx) -> app::Result<Vec<ActionableUnits>> {
		Ok(self
			.scan(outside, SystemScan::WorkerDemand)
			.await?
			.into_iter()
			.map(|(_, u)| u)
			.collect())
	}
}

#[cfg(test)]
mod tests;
