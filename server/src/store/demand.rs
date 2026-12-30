//! What waits for a Worker, over all Workspaces.
//!
//! KEDA and every Worker ask every few seconds, so a scan takes no lock and writes nothing: nobody
//! who changes a Workspace holds it up. Its answer may be out of date at once. Nothing starts by it,
//! since acquisition decides again under the locks. Only ids and numbers leave the System scope.
use super::*;
use crate::database::scope::SystemScan;
use aidash_application::ports::WorkerScan;
use aidash_domain::scaling::{ActionableUnits, SlotFacts, WorkerDemand};
use std::collections::BTreeSet;
use uuid::Uuid;

/// What the autoscaler may ask for in total (ADR 0287).
const MAX_SLOTS: u64 = 1024;

/// What waits in `ws`, or `None` if it was deleted after the scan found it.
async fn units(tx: &mut Tx, ws: WorkspaceId) -> app::Result<Option<ActionableUnits>> {
	let mut looks = 1;
	let state = loop {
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
				for ws in ids {
					if let Some(row) = units(tx, ws).await? {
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
