//! Only discovery crosses Workspace boundaries. Re-evaluate admission under
//! each Workspace lock with the same rules the Worker will use on acquisition.
use super::*;
use crate::database::scope::SystemScan;
use aidash_application::ports::WorkerScan;
use aidash_domain::scaling::{ActionableUnits, SlotFacts, WorkerDemand};
use std::collections::BTreeSet;
use uuid::Uuid;

/// What the autoscaler may ask for in total (ADR 0287).
const MAX_SLOTS: u64 = 1024;

impl Store {
	async fn scan(
		&self,
		outside: &mut OutsideTx,
		scan: SystemScan,
	) -> app::Result<Vec<(WorkspaceId, ActionableUnits)>> {
		let scope = DatabaseScope::System(scan);
		let ids = self
			.pool
			.atomic_with(outside, &scope, async |tx| {
				// orm-query-exception: DISTINCT scheduler keys across the three sources. No content leaves System scope.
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
				Ok(ids)
			})
			.await?;
		let mut units = Vec::with_capacity(ids.len());
		for ws in ids {
			// The same transaction as the one that acquires, so that both see the same Budget.
			match self
				.transact(outside, ws, |state, now| state.actionable_units(now))
				.await
			{
				Ok(row) => units.push((ws, row)),
				// It was deleted after the scan.
				Err(app::Error::NotFound(what)) if ["Workspace", "Tenant"].contains(&&*what) => {}
				Err(error) => return Err(error),
			}
		}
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
