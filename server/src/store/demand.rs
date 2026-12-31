//! What waits for a Worker, over all Workspaces.
//!
//! Discovery reads without writer locks. Acquisition rechecks eligibility
//! under the Task lock. Only scheduling facts leave the System scope.
use super::*;
use crate::database::scope::SystemScan;
use aidash_application::{coordination::RunCensus, ports::WorkerScan};
use aidash_domain::scaling::{ActionableUnits, SlotFacts, WorkerDemand};
use std::collections::BTreeSet;
use uuid::Uuid;

/// What the autoscaler may ask for in total (ADR 0287).
const MAX_SLOTS: u64 = 1024;

mod index;
type Time = DateTime<Utc>;
const PAGE: u64 = 256;

#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Cursor {
	tasks: Option<Uuid>,
	duties: Option<Uuid>,
	uploads: Option<Uuid>,
}

#[derive(Default, Clone, Copy)]
struct Scan {
	cursor: Cursor,
	hint: Option<(WorkspaceId, TaskId)>,
	bounded: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum CandidateTarget {
	Task(TaskId),
	Duty(Uuid),
	Upload(Uuid),
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Candidate {
	pub tenant: TenantId,
	pub workspace: WorkspaceId,
	pub target: CandidateTarget,
	pub oldest_wait: Time,
	pub units: ActionableUnits,
}

#[derive(Default)]
pub(crate) struct Page {
	pub next: Cursor,
	pub candidates: Vec<Candidate>,
}

impl Page {
	fn add(
		&mut self,
		tenant: TenantId,
		workspace: WorkspaceId,
		target: CandidateTarget,
		units: ActionableUnits,
		now: Time,
	) {
		if units != ActionableUnits::NONE {
			self.candidates.push(Candidate {
				tenant,
				workspace,
				target,
				oldest_wait: now - units.oldest_wait,
				units,
			});
		}
	}
}

impl Store {
	async fn scan(
		&self,
		outside: &mut OutsideTx,
		mode: SystemScan,
		scan: Scan,
	) -> app::Result<Page> {
		let scope = DatabaseScope::System(mode);
		Ok(self
			.pool
			.atomic_with(outside, &scope, async |tx| {
				Box::pin(index::read(tx, scan)).await
			})
			.await?)
	}

	pub(crate) async fn work_candidates(
		&self,
		outside: &mut OutsideTx,
		cursor: Cursor,
		hint: Option<(WorkspaceId, TaskId)>,
	) -> app::Result<Page> {
		self.scan(
			outside,
			SystemScan::ReadyRuns,
			Scan {
				cursor,
				hint,
				bounded: true,
			},
		)
		.await
	}

	pub async fn earliest_deadline(&self, outside: &mut OutsideTx) -> Result<Option<Time>> {
		self.pool
			.atomic_with(
				outside,
				&DatabaseScope::System(SystemScan::WorkerDemand),
				async |tx| index::deadline(tx).await,
			)
			.await
	}

	pub async fn actionable(&self, outside: &mut OutsideTx) -> app::Result<Vec<WorkspaceId>> {
		let mut page = self
			.scan(outside, SystemScan::ReadyRuns, Scan::default())
			.await?;
		page.candidates.sort_by_key(|row| row.oldest_wait);
		let mut seen = BTreeSet::new();
		Ok(page
			.candidates
			.into_iter()
			.map(|row| row.workspace)
			.filter(|id| seen.insert(*id))
			.collect())
	}

	/// Count only Tasks with live Runs. Alert evaluation needs their current tracker and attempts.
	pub(crate) async fn census(&self, outside: &mut OutsideTx) -> app::Result<(RunCensus, u64)> {
		let scope = DatabaseScope::System(SystemScan::ReadyRuns);
		let tasks = self
			.pool
			.atomic_with(outside, &scope, async |tx| {
				// orm-query-exception: DISTINCT live Task keys, without historical Run contexts.
				let (sql, args) = Query::select()
					.distinct()
					.columns(["workspace_id", "task_id"].map(Alias::new))
					.from(Alias::new("task_runs"))
					.and_where(Expr::cust(
						"phase IN ('running','ready','waiting_for_operation','waiting_for_human')",
					))
					.build(PostgresQueryBuilder);
				let mut live = Vec::new();
				for row in TransactionExecutor::fetch_all(tx, &sql, convert_values(args)).await? {
					live.push((
						WorkspaceId::from(row.get::<Uuid>("workspace_id")?),
						TaskId::from(row.get::<Uuid>("task_id")?),
					));
				}
				Ok(live)
			})
			.await?;
		let mut census = RunCensus::default();
		let mut peer_waiting = 0;
		for (ws, task) in tasks {
			let (counts, peers) = self
				.read_task(outside, ws, task, move |state, now| {
					let peers = state
						.task(task)?
						.runs
						.values()
						.filter(|r| {
							!r.phase.has_ended()
								&& r.wait_reason == Some(aidash_domain::WaitReason::Peer)
						})
						.count() as u64;
					Ok((state.run_census(now)?, peers))
				})
				.await?;
			census.add(&counts);
			peer_waiting += peers;
		}
		Ok((census, peer_waiting))
	}

	pub async fn worker_demand(&self, outside: &mut OutsideTx) -> Result<WorkerDemand> {
		self.measure(outside)
			.await
			.inspect_err(crate::scaling::failed)
	}

	async fn measure(&self, outside: &mut OutsideTx) -> Result<WorkerDemand> {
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
		let page = self
			.scan(outside, SystemScan::WorkerDemand, Scan::default())
			.await?;
		let mut workspaces = std::collections::BTreeMap::new();
		for row in page.candidates {
			let total = workspaces
				.entry(row.workspace)
				.or_insert(ActionableUnits::NONE);
			let u = row.units;
			total.ready_runs += u.ready_runs;
			total.active_runs += u.active_runs;
			total.released_waits += u.released_waits;
			total.expired_leases += u.expired_leases;
			total.due_duties += u.due_duties;
			total.undelivered_outcomes += u.undelivered_outcomes;
			total.oldest_wait = total.oldest_wait.max(u.oldest_wait);
		}
		Ok(workspaces.into_values().collect())
	}
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod release_gates_tests;
