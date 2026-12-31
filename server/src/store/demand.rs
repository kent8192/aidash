//! What waits for a Worker, over all Workspaces.
//!
//! KEDA and every Worker ask every few seconds, so a scan takes no lock and writes nothing: nobody
//! who changes a Workspace holds it up. Its answer may be out of date at once. Nothing starts by it,
//! since acquisition decides again under the locks. Only ids and numbers leave the System scope.
use super::*;
use crate::database::scope::SystemScan;
use aidash_application::{coordination::RunCensus, ports::WorkerScan};
use aidash_domain::scaling::{ActionableUnits, SlotFacts, WorkerDemand};
use std::collections::BTreeSet;
use uuid::Uuid;

/// What the autoscaler may ask for in total (ADR 0287).
const MAX_SLOTS: u64 = 1024;

/// The Workspaces with something to do, those that waited longest first.
fn in_order(mut work: Vec<(WorkspaceId, ActionableUnits)>) -> Vec<WorkspaceId> {
	work.sort_by_key(|(_, row)| std::cmp::Reverse(row.oldest_wait));
	work.into_iter()
		.filter(|(_, row)| *row != ActionableUnits::NONE)
		.map(|(ws, _)| ws)
		.collect()
}

/// The Workspaces with Runs that a Slot could take, in the same order, and how many each has.
fn to_take(mut work: Vec<(WorkspaceId, ActionableUnits)>) -> Vec<(WorkspaceId, u64)> {
	work.sort_by_key(|(_, row)| std::cmp::Reverse(row.oldest_wait));
	work.into_iter()
		.map(|(ws, row)| (ws, row.acquirable_runs()))
		.filter(|(_, count)| *count > 0)
		.collect()
}

/// What `look` sees in `ws`, or `None` if it was deleted after the scan found it.
async fn look_at<T>(
	tx: &mut Tx,
	ws: WorkspaceId,
	look: impl Fn(&WorkspaceState, DateTime<Utc>) -> app::Result<T>,
) -> app::Result<Option<T>> {
	let mut looks = 1;
	let state = loop {
		match load_to_read(tx, ws).await.map_err(app::Error::from) {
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
	Ok(Some(look(&state, now)?))
}

impl Store {
	/// What `look` sees in each Workspace of the deployment.
	async fn scan<T: Send + 'static>(
		&self,
		outside: &mut OutsideTx,
		scan: SystemScan,
		look: impl Fn(&WorkspaceState, DateTime<Utc>) -> app::Result<T> + Copy + Send,
	) -> app::Result<Vec<(WorkspaceId, T)>> {
		let scope = DatabaseScope::System(scan);
		let found = self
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
					if let Some(row) = look_at(tx, ws, look).await? {
						found.push((ws, row));
					}
				}
				Ok(found)
			})
			.await?;
		Ok(found)
	}
	/// Where a Slot finds a Run to take. A Workspace whose Runs are all at work, or where only
	/// maintenance has something to do, is not among them: going there locks its Tenant for nothing.
	pub async fn acquirable(
		&self,
		outside: &mut OutsideTx,
	) -> app::Result<Vec<(WorkspaceId, u64)>> {
		let units = |state: &WorkspaceState, now| state.actionable_units(now);
		Ok(to_take(
			self.scan(outside, SystemScan::ReadyRuns, units).await?,
		))
	}
	/// Where maintenance has something to look after, Runs at work included.
	pub async fn actionable(&self, outside: &mut OutsideTx) -> app::Result<Vec<WorkspaceId>> {
		let units = |state: &WorkspaceState, now| state.actionable_units(now);
		Ok(in_order(
			self.scan(outside, SystemScan::ReadyRuns, units).await?,
		))
	}
	/// The same, with how all Runs are doing. Whoever asks for it reads every Workspace anyway.
	pub(crate) async fn survey(
		&self,
		outside: &mut OutsideTx,
	) -> app::Result<(Vec<WorkspaceId>, RunCensus)> {
		let look = |state: &WorkspaceState, now| {
			Ok((state.actionable_units(now)?, state.run_census(now)?))
		};
		let mut census = RunCensus::default();
		let mut work = Vec::new();
		for (ws, (units, runs)) in self.scan(outside, SystemScan::ReadyRuns, look).await? {
			census.add(&runs);
			work.push((ws, units));
		}
		Ok((in_order(work), census))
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
			.scan(outside, SystemScan::WorkerDemand, |state, now| {
				state.actionable_units(now)
			})
			.await?
			.into_iter()
			.map(|(_, u)| u)
			.collect())
	}
}

#[cfg(test)]
mod tests;
