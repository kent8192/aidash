//! Resolve permanent claims on the original database before opening a data
//! transaction. Only pool handles are cached; a placement is read afresh.
use super::{native, native::Pool, runtime::ProcessPools};
use crate::{Error, Result};
use aidash_application::tenancy::TenancyScope;
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::query::{
	Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use std::{collections::BTreeMap, panic::Location, sync::Arc};
use tokio::sync::{OnceCell, OwnedSemaphorePermit};

#[derive(Clone, Default)]
pub(crate) struct Cells {
	// Only the server constructs a Directory. Workers use Cells::default().
	directory: bool,
	groups: BTreeMap<String, (String, Arc<OnceCell<ProcessPools>>)>,
}

#[derive(Clone)]
pub(crate) struct Placement {
	pub cell: String,
	pub home: Option<String>,
	pub moved: bool,
}

/// Credentials carry a Tenant but no Node. Take a single Directory snapshot
/// for the search, then verify the owner's receipt in the selected Cell.
#[derive(Clone)]
pub(crate) struct TenantPlacements {
	pub home: String,
	/// Only exceptions to the original home placement. A Node that returned
	/// home still has a move receipt and must prove it is active.
	pub nodes: BTreeMap<String, Placement>,
}

/// Semantic role of a participating Cell in a Cross-Cell operation (ADR 0234).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum CellRole {
	Directory,
	NodeOwner,
}

/// Every Cell one operation works in, named before the first of them is
/// opened (ADR 0234).
///
/// A Cell takes part once, whatever its roles, so a Directory that also owns
/// Nodes uses one transaction for both. Locks follow one order: home, then the
/// Directory, then the owners by name. [`Self::open`] reserves a connection
/// for all of them first, so an operation never waits for a connection while
/// it holds a lock, and two operations never each hold a part of what the
/// other needs.
#[derive(Clone)]
pub(crate) struct CrossCellPlan {
	home: (String, Pool),
	others: BTreeMap<String, (CellRole, Pool)>,
}

impl CrossCellPlan {
	pub(crate) fn at_home(cell: &str, pool: &Pool) -> Self {
		Self {
			home: (cell.to_owned(), pool.clone()),
			others: BTreeMap::new(),
		}
	}

	pub(crate) fn with(mut self, cell: &str, role: CellRole, pool: &Pool) -> Self {
		if cell != self.home.0 {
			self.others
				.entry(cell.to_owned())
				.and_modify(|(existing, _)| *existing = role.min(*existing))
				.or_insert_with(|| (role, pool.clone()));
		}
		self
	}

	/// Open a transaction in every Cell but home. The caller opens home with
	/// [`CrossCellPrepared::home`] before it takes any lock; its
	/// connection is already reserved.
	pub(crate) async fn open(self, scope: &TenancyScope) -> Result<CrossCellPrepared> {
		if self.others.is_empty() {
			return Ok(CrossCellPrepared::empty());
		}
		let mut prepared = CrossCellPrepared::empty();
		prepared._reservation = {
			let (home, pool) = &self.home;
			let others = self
				.others
				.iter()
				.map(|(cell, (_, pool))| (cell.as_str(), pool));
			let participants: Vec<_> = std::iter::once((home.as_str(), pool))
				.chain(others)
				.collect();
			reserve(&participants).await?
		};
		for (cell, (role, pool)) in self.others {
			match pool.open_unlent(scope, false, Location::caller()).await {
				Ok(tx) => prepared.guards.push(CellGuard {
					cell,
					role,
					tx: Some(tx),
				}),
				Err(error) => {
					if let Err(rollback) = prepared.rollback_all().await {
						tracing::warn!(error = %rollback, "Cross-Cell rollback failed");
					}
					return Err(error);
				}
			}
		}
		Ok(prepared)
	}

	/// [`Self::open`] for an operation that owns its home transaction.
	pub(crate) async fn open_with_home(
		self,
		scope: &TenancyScope,
	) -> Result<(native::Transaction, CrossCellPrepared)> {
		let pool = self.home.1.clone();
		let prepared = self.open(scope).await?;
		match pool.open_unlent(scope, false, Location::caller()).await {
			Ok(tx) => Ok((tx, prepared)),
			Err(error) => {
				if let Err(rollback) = prepared.rollback_all().await {
					tracing::warn!(error = %rollback, "Cross-Cell rollback failed");
				}
				Err(error)
			}
		}
	}
}

/// Reserve one connection for each participant, together for all that share a
/// backend, before any of them is opened. Every operation takes the backends
/// in the same order.
async fn reserve(participants: &[(&str, &Pool)]) -> Result<Vec<OwnedSemaphorePermit>> {
	let mut backends: Vec<(&Pool, Vec<&str>)> = Vec::new();
	for &(cell, pool) in participants {
		match backends
			.iter_mut()
			.find(|(known, _)| Arc::ptr_eq(known.cross_cell_permits(), pool.cross_cell_permits()))
		{
			Some((_, cells)) => cells.push(cell),
			None => backends.push((pool, vec![cell])),
		}
	}
	for (pool, cells) in &backends {
		let (required, max) = (cells.len(), pool.usage().max as usize);
		if required > max {
			return Err(Error::Unavailable(format!(
				"Cross-Cell connection budget exceeded for {} (required {required}, max {max})",
				cells.join(",")
			)));
		}
	}
	backends.sort_by_key(|(pool, _)| Arc::as_ptr(pool.cross_cell_permits()).addr());
	let mut permits = Vec::with_capacity(backends.len());
	for (pool, cells) in backends {
		let wait = pool
			.cross_cell_permits()
			.clone()
			.acquire_many_owned(cells.len() as u32);
		match tokio::time::timeout(super::fair_share::ACQUIRE_TIMEOUT, wait).await {
			Ok(permit) => permits.push(
				permit.map_err(|_| Error::Unavailable("Cross-Cell operations ended".into()))?,
			),
			Err(_) => {
				let size = pool.usage().max as usize;
				return Err(super::fair_share::pool_busy("cross_cell", size).into());
			}
		}
	}
	Ok(permits)
}

/// One acquired Cell transaction owned by [`CrossCellPrepared`].
pub(crate) struct CellGuard {
	cell: String,
	role: CellRole,
	tx: Option<native::Transaction>,
}

impl std::ops::Deref for CellGuard {
	type Target = native::Transaction;
	fn deref(&self) -> &Self::Target {
		self.tx
			.as_ref()
			.expect("CellGuard holds an active transaction")
	}
}

impl std::ops::DerefMut for CellGuard {
	fn deref_mut(&mut self) -> &mut Self::Target {
		self.tx
			.as_mut()
			.expect("CellGuard holds an active transaction")
	}
}

impl CellGuard {
	#[cfg(test)]
	pub(crate) fn cell(&self) -> &str {
		&self.cell
	}

	pub(crate) fn role(&self) -> CellRole {
		self.role
	}

	pub(crate) async fn commit(mut self) -> Result<()> {
		if let Some(tx) = self.tx.take() {
			tx.commit().await?;
		}
		Ok(())
	}

	pub(crate) async fn rollback(mut self) -> Result<()> {
		if let Some(tx) = self.tx.take() {
			tx.rollback().await?;
		}
		Ok(())
	}

	fn into_transaction(mut self) -> native::Transaction {
		self.tx
			.take()
			.expect("CellGuard holds an active transaction")
	}
}

/// Partial failure details from [`CrossCellPrepared::commit_all`], naming
/// already-committed Cells so idempotent retry or recovery can finish the rest.
#[derive(Debug)]
pub(crate) struct CrossCellCommitFailure {
	pub committed: Vec<String>,
	pub failed_cell: String,
	pub error: Error,
}

/// Leave to open home from [`CrossCellPrepared::home`]. It carries no borrow of
/// the plan, so the work at home can use the other Cells.
#[derive(Clone, Copy)]
pub(crate) struct Home {
	beside: bool,
}

impl Home {
	/// [`Pool::atomic_with`] for home. The token opens nothing while other Cells
	/// are open, so beside them it is only borrowed: to refuse after an
	/// unconfirmed disposal, and to record one.
	pub(crate) async fn atomic<T>(
		self,
		outside: &mut aidash_application::OutsideTx,
		pool: &Pool,
		scope: &TenancyScope,
		work: impl for<'t> AsyncFnOnce(&'t mut reinhardt::db::orm::AtomicTransaction) -> Result<T>,
	) -> Result<T> {
		if !self.beside {
			return pool.atomic_with(outside, scope, work).await;
		}
		outside
			.settle()
			.await
			.map_err(super::limits::refused_after_unconfirmed)?;
		outside
			.close("Cross-Cell home", async || {
				let result = pool.run_atomic(scope, work).await;
				let disposed = result
					.as_ref()
					.err()
					.is_none_or(|error| !native::is_unconfirmed_disposal(error));
				(result, disposed)
			})
			.await
	}
}

/// All acquired transactions of a Cross-Cell operation together with the
/// connections it reserved and the enclosing
/// [`aidash_application::task_group::DisposalHold`], released in reverse
/// acquisition order on rollback or cancellation.
pub(crate) struct CrossCellPrepared {
	guards: Vec<CellGuard>,
	_reservation: Vec<OwnedSemaphorePermit>,
	_disposal_hold: Option<aidash_application::task_group::DisposalHold>,
}

impl CrossCellPrepared {
	/// An operation that works at home alone.
	pub(crate) fn empty() -> Self {
		Self {
			guards: Vec::new(),
			_reservation: Vec::new(),
			_disposal_hold: aidash_application::task_group::current_disposal_hold(),
		}
	}

	/// The open transaction in `cell`. A Cell the plan did not name means that
	/// the placement moved after the plan was made.
	pub(crate) fn tx(&mut self, cell: &str) -> Result<&mut dyn TransactionExecutor> {
		match self.guards.iter_mut().find(|guard| guard.cell == cell) {
			Some(guard) => Ok(&mut ***guard),
			None => Err(placement_changed()),
		}
	}

	/// Take over the transaction in `cell`. Its connection stays reserved.
	pub(crate) fn take(&mut self, cell: &str) -> Result<native::Transaction> {
		let index = self
			.guards
			.iter()
			.position(|guard| guard.cell == cell)
			.ok_or_else(placement_changed)?;
		Ok(self.guards.remove(index).into_transaction())
	}

	/// End the transaction in `cell` as `result` says, before home ends. Without
	/// one, `result` stands.
	pub(crate) async fn finish<T>(&mut self, cell: &str, result: Result<T>) -> Result<T> {
		let Ok(tx) = self.take(cell) else {
			return result;
		};
		match result {
			Ok(value) => {
				tx.commit().await?;
				Ok(value)
			}
			Err(error) => Err(tx.abandon(error).await),
		}
	}

	/// How the operation opens home, which its work may use together with the
	/// Cells opened here.
	pub(crate) fn home(&self) -> Home {
		Home {
			beside: !self.guards.is_empty(),
		}
	}

	/// Commit the owners by name and the Directory last, so that no placement
	/// can move while an owner still has to commit.
	pub(crate) async fn commit_all(
		mut self,
	) -> std::result::Result<Vec<String>, CrossCellCommitFailure> {
		let mut committed = Vec::with_capacity(self.guards.len());
		let mut guards = std::mem::take(&mut self.guards);
		guards.sort_by_key(|guard| guard.role == CellRole::Directory);
		let mut iter = guards.into_iter();
		while let Some(guard) = iter.next() {
			let cell = guard.cell.clone();
			let role = guard.role();
			if let Err(error) = guard.commit().await {
				tracing::warn!(%cell, ?role, %error, "Cross-Cell participant commit failed");
				for remaining in iter.rev() {
					let _ = remaining.rollback().await;
				}
				return Err(CrossCellCommitFailure {
					committed,
					failed_cell: cell,
					error,
				});
			}
			committed.push(cell);
		}
		Ok(committed)
	}

	pub(crate) async fn rollback_all(mut self) -> Result<()> {
		let mut first_error = None;
		while let Some(guard) = self.guards.pop() {
			if let Err(error) = guard.rollback().await
				&& first_error.is_none()
			{
				first_error = Some(error);
			}
		}
		match first_error {
			Some(error) => Err(error),
			None => Ok(()),
		}
	}
}

pub(crate) fn placement_changed() -> Error {
	Error::Conflict("Credential placement changed".into())
}

#[cfg(test)]
impl CrossCellPrepared {
	pub(crate) fn guards(&self) -> &[CellGuard] {
		&self.guards
	}
}

impl Drop for CrossCellPrepared {
	fn drop(&mut self) {
		while self.guards.pop().is_some() {}
	}
}

/// Isolated search across Cells for an operation that holds no transaction yet
/// (ADR 0234).
pub(crate) struct CrossCellCoordinator;

impl CrossCellCoordinator {
	/// Search independent Cell pools in parallel inside one isolated
	/// `TaskGroup`, cancelling and joining remaining children as soon as
	/// `on_item` returns [`std::ops::ControlFlow::Break`].
	pub(crate) async fn search_cells<S, T, R, F>(
		tasks: Vec<F>,
		state: S,
		on_item: impl FnMut(&mut S, T) -> std::ops::ControlFlow<R> + Send + 'static,
	) -> Result<std::result::Result<R, S>>
	where
		S: Send + 'static,
		F: std::future::Future<Output = T> + Send + 'static,
		T: Send + 'static,
		R: Send + 'static,
	{
		let output = super::provider_io::search_isolated_tasks(tasks, state, on_item)
			.await
			.map_err(|_| Error::Unavailable("Cross-Cell search interrupted".into()))?;
		// Neither a hit nor "found nowhere" stands once the epoch moved.
		if output.visibility_stale {
			return Err(Error::StaleInference);
		}
		Ok(output.value)
	}
}

impl Cells {
	pub(crate) async fn tenant_placements(
		&self,
		outside: &mut aidash_application::OutsideTx,
		directory: &Pool,
		tenant: &str,
	) -> Result<TenantPlacements> {
		if !self.directory {
			return Ok(TenantPlacements {
				home: "default".into(),
				nodes: BTreeMap::new(),
			});
		}
		TenantPlacements::read(outside, directory, tenant).await
	}
}

impl TenantPlacements {
	pub(crate) async fn read(
		outside: &mut aidash_application::OutsideTx,
		directory: &Pool,
		tenant: &str,
	) -> Result<Self> {
		// The original Tenant tombstone is independent of the destination's
		// mirrored policy. A surviving local credential cannot resurrect it.
		let deleted = Query::select()
			.expr(Expr::value(1_i32))
			.from(Alias::new("tenant_deletions"))
			.and_where(Expr::col("tenant").eq(tenant))
			.and_where(Expr::col("restored_at").is_null())
			.to_owned();
		let sql = Query::select()
			.expr_as(Expr::exists(deleted), Alias::new("deleted"))
			.column(("tenants", "home_cell"))
			.column(("node_names", "name"))
			.column(("node_names", "cell"))
			.column(("node_names", "cell_generation"))
			.from(Alias::new("tenants"))
			.left_join(
				Alias::new("node_names"),
				Expr::col(("node_names", "tenant"))
					.eq(Expr::col(("tenants", "name")))
					.and(Expr::col(("node_names", "cell_generation")).ne(0_i64).or(
						Expr::col(("node_names", "cell")).ne(Expr::col(("tenants", "home_cell"))),
					)),
			)
			.and_where(Expr::col(("tenants", "name")).eq(tenant))
			.to_string(PostgresQueryBuilder);
		let rows = native::query(&sql)
			.fetch_all(directory.in_scope_with(outside, &TenancyScope::tenant(tenant)?))
			.await?;
		let first = rows
			.first()
			.ok_or_else(|| Error::NotFound("Tenant".into()))?;
		if first.try_get::<bool>("deleted")? {
			return Err(Error::TenantDeleted);
		}
		let home: String = first.try_get("home_cell")?;
		let mut nodes = BTreeMap::new();
		for row in rows {
			if let Some(node) = row.try_get::<Option<String>>("name")? {
				let cell: String = row.try_get("cell")?;
				nodes.insert(
					node,
					Placement {
						home: (cell != home).then(|| home.clone()),
						cell,
						moved: row.try_get::<i64>("cell_generation")? != 0,
					},
				);
			}
		}
		Ok(TenantPlacements { home, nodes })
	}
}

pub(crate) struct ThreadLocation {
	pub node: String,
	pub placement: Placement,
}

#[derive(Clone, Copy)]
pub(crate) enum Data<'a> {
	Tenant,
	Node(&'a str),
	/// The transaction takes the Tenant policy lock and writes Node data.
	TenantAndNode(&'a str),
}

impl Cells {
	pub(crate) fn new(groups: impl IntoIterator<Item = (String, String)>) -> Self {
		Self {
			directory: true,
			groups: groups
				.into_iter()
				.map(|(name, url)| (name, (url, Arc::new(OnceCell::new()))))
				.collect(),
		}
	}

	pub(crate) fn is_directory(&self) -> bool {
		self.directory
	}

	/// Require proof from PostgreSQL that a Cell-bound worker is connected to
	/// the Tenant's sole authoritative home Cell with no replica or move state
	/// (ADR 0198, #2285).
	pub(crate) async fn require_local_tenant_home(
		tx: &mut dyn TransactionExecutor,
		tenant: &str,
	) -> Result<()> {
		let sql = Query::select()
			.expr(Expr::cust_with_values(
				"public.aidash_tenant_home_local(?)",
				[Expr::value(tenant)],
			))
			.to_string(PostgresQueryBuilder);
		if !native::query_scalar::<bool>(&sql)
			.scalar_one(&mut *tx)
			.await?
		{
			return Err(placement_changed());
		}
		Ok(())
	}

	#[cfg(test)]
	pub(crate) async fn work(
		&self,
		outside: &mut aidash_application::OutsideTx,
		directory: &Pool,
		tenant: &str,
		data: Data<'_>,
	) -> Result<Pool> {
		Ok(self
			.work_with_home(outside, directory, tenant, data)
			.await?
			.0)
	}

	/// Defer connecting to home. A Node-owned bearer can authorize a local
	/// read even while the authority for Tenant-wide sessions is offline.
	pub(crate) async fn work_with_home(
		&self,
		outside: &mut aidash_application::OutsideTx,
		directory: &Pool,
		tenant: &str,
		data: Data<'_>,
	) -> Result<(Pool, Placement)> {
		let placement = resolve(outside, directory, tenant, data).await?;
		let pool = self.pool(directory, &placement.cell).await?;
		if let Data::TenantAndNode(node) = data
			&& (placement.moved || placement.home.is_some())
		{
			verify_active(outside, &pool, tenant, node).await?;
		}
		Ok((pool, placement))
	}

	pub(crate) async fn pool(&self, directory: &Pool, cell: &str) -> Result<Pool> {
		if cell == "default" {
			return Ok(directory.clone());
		}
		Ok(self
			.named(cell)
			.await?
			.work
			.clone()
			.with_dashboard_policy(directory.dashboard_policy()))
	}

	/// Thread IDs carry no Cell. Look only on Cells that own Nodes of this
	/// Tenant and never accept a retained source row as proof of placement.
	pub(crate) async fn thread(
		&self,
		outside: &mut aidash_application::OutsideTx,
		directory: &Pool,
		tenant: &str,
		thread: uuid::Uuid,
	) -> Result<ThreadLocation> {
		let scope = TenancyScope::tenant(tenant)?;
		let claims = Query::select()
			.columns(["name", "cell"].map(Alias::new))
			.from(Alias::new("node_names"))
			.and_where(Expr::col("tenant").eq(tenant))
			.to_string(PostgresQueryBuilder);
		let mut candidates = BTreeMap::<String, Vec<String>>::new();
		for row in native::query(&claims)
			.fetch_all(directory.in_scope_with(outside, &scope))
			.await?
		{
			candidates
				.entry(row.try_get("cell")?)
				.or_default()
				.push(row.try_get("name")?);
		}
		let tasks = candidates
			.into_iter()
			.map(|(cell, nodes)| {
				let cells = self.clone();
				let directory = directory.clone();
				let scope = scope.clone();
				let tenant = tenant.to_owned();
				async move {
					let pool = cells.pool(&directory, &cell).await?;
					let sql = Query::select()
						.column(Alias::new("node"))
						.from(Alias::new("threads"))
						.and_where(Expr::col("tenant").eq(tenant))
						.and_where(Expr::col("id").eq(Expr::value(thread)))
						.and_where(Expr::col("node").is_in(nodes))
						.to_string(PostgresQueryBuilder);
					let found: Option<String> =
						super::run_owner(super::run_root(async |outside| {
							native::query_scalar(&sql)
								.scalar_optional(pool.in_scope_with(outside, &scope))
								.await
						}))
						.await?;
					Ok::<_, Error>((cell, found))
				}
			})
			.collect();
		let outcome =
			CrossCellCoordinator::search_cells(tasks, false, |unavailable, result| match result {
				Ok((cell, Some(node))) => std::ops::ControlFlow::Break((cell, node)),
				Ok((_, None)) => std::ops::ControlFlow::Continue(()),
				Err(_) => {
					*unavailable = true;
					std::ops::ControlFlow::Continue(())
				}
			})
			.await?;
		match outcome {
			Ok((cell, node)) => {
				let placement = resolve(outside, directory, tenant, Data::Node(&node)).await?;
				if placement.cell != cell {
					return Err(Error::Unavailable("Thread placement changed".into()));
				}
				Ok(ThreadLocation { node, placement })
			}
			Err(true) => Err(Error::Unavailable(
				"Thread placement could not be confirmed".into(),
			)),
			Err(false) => Err(Error::NotFound("channel unavailable".into())),
		}
	}

	pub(crate) fn multiple(&self) -> bool {
		!self.groups.is_empty()
	}

	async fn refresh(
		&self,
		outside: &mut aidash_application::OutsideTx,
		directory: &Pool,
	) -> Result<()> {
		use aidash_application::tenancy::DeploymentScopeReason;
		let scope = TenancyScope::Deployment(DeploymentScopeReason::CellRefresh);
		let sql = Query::select()
			.columns(["tenant", "cell"].map(Alias::new))
			.column(("node_names", "name"))
			.column(("tenants", "home_cell"))
			.from(Alias::new("node_names"))
			.inner_join(
				Alias::new("tenants"),
				Expr::col(("node_names", "tenant")).eq(Expr::col(("tenants", "name"))),
			)
			.and_where(Expr::col("cell").ne(Expr::col("home_cell")))
			.to_string(PostgresQueryBuilder);
		let rows = native::query(&sql)
			.fetch_all(directory.in_scope_with(outside, &scope))
			.await?;
		// One unavailable Cell must not consume every other Node's five-second
		// lease. Run the independent renewals in isolated tasks and bound each.
		let mut tasks = Vec::with_capacity(rows.len());
		for row in rows {
			let tenant: String = row.try_get("tenant")?;
			let node: String = row.try_get("name")?;
			let home: String = row.try_get("home_cell")?;
			let cell: String = row.try_get("cell")?;
			let cells = self.clone();
			let directory = directory.clone();
			tasks.push(async move {
				let update = async {
					// Named sources use recovery capacity. Opposite moves
					// must never hold both sides' last work connections
					// while waiting for each other.
					let from = if home == "default" {
						directory.clone()
					} else {
						cells.named(&home).await?.recovery.clone()
					};
					let to = cells.pool(&directory, &cell).await?;
					crate::database::run_owner(crate::database::run_root(async |outside| {
						crate::apps::identity::services::node_purge::copy::shared::refresh(
							outside,
							&from,
							&to,
							&tenant,
							&node,
							crate::apps::identity::services::node_purge::copy::shared::TenantRow::Local,
						)
						.await
					}))
					.await
					.map(|_| ())
				};
				match tokio::time::timeout(std::time::Duration::from_secs(2), update).await {
					Ok(Ok(())) => {}
					Ok(Err(error)) => tracing::warn!(%error, %node, "Tenant copy waiting for home"),
					Err(_) => tracing::warn!(%node, "Tenant copy refresh timed out"),
				}
			});
		}
		let limit = tasks.len().max(1);
		let _ = super::provider_io::join_isolated_tasks_ordered(tasks, limit)
			.await
			.map_err(|_| Error::Unavailable("Cell refresh interrupted".into()))?;
		Ok(())
	}
	pub(crate) async fn named(&self, cell: &str) -> Result<&ProcessPools> {
		let (url, pools) = self.groups.get(cell).ok_or_else(|| {
			Error::Unavailable("Cell has no configured PostgreSQL endpoint".into())
		})?;
		pools
			.get_or_try_init(|| super::native::in_other_cell(ProcessPools::connect(url)))
			.await
	}
}

/// Renew the verified policy leases of Nodes served outside their Tenant home.
pub async fn follow(store: crate::store::Store) -> Result<()> {
	loop {
		let pass = super::run_owner(super::run_root(async |outside| {
			store.cells.refresh(outside, &store.pool).await
		}));
		if let Err(error) = pass.await {
			tracing::warn!(%error,"Cell Directory refresh unavailable");
		}
		tokio::time::sleep(std::time::Duration::from_secs(1)).await;
	}
}

impl Placement {
	/// Serialize admission with retirement, including a return to home. Only
	/// the original home placement can legitimately have no receipt. A caller
	/// that already locked its credential is refused instead of waiting for a
	/// retirement (ADR 0256).
	pub(crate) async fn lock_serving(
		&self,
		tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
		tenant: &str,
		node: &str,
	) -> Result<()> {
		let query = Query::select()
			.columns(["phase", "shared_revision"].map(Alias::new))
			.from(Alias::new("cell_node_copies"))
			.and_where(Expr::col("tenant").eq(tenant))
			.and_where(Expr::col("node").eq(node))
			.to_owned();
		let active = match super::lock_order::late::query_optional(
			tx,
			super::lock_order::LockResource::CellNodeCopies,
			vec![super::lock_order::LockKey::Text(format!("{tenant}:{node}"))],
			super::lock_order::LockMode::Share,
			query,
		)
		.await?
		{
			Some(row) => {
				row.try_get::<String>("phase")? == "active"
					&& (self.home.is_none()
						|| row
							.try_get::<Option<uuid::Uuid>>("shared_revision")?
							.is_some())
			}
			None => !self.moved && self.home.is_none(),
		};
		if !active {
			return Err(Error::Unavailable("Node copy is not active".into()));
		}
		Ok(())
	}
}

pub(crate) async fn verify_active(
	outside: &mut aidash_application::OutsideTx,
	pool: &Pool,
	tenant: &str,
	node: &str,
) -> Result<()> {
	let scope = TenancyScope::tenant(tenant)?;
	let sql = Query::select()
		.column(Alias::new("phase"))
		.from(Alias::new("cell_node_copies"))
		.and_where(Expr::col("tenant").eq(tenant))
		.and_where(Expr::col("node").eq(node))
		.and_where(Expr::col("phase").eq("active"))
		.to_string(PostgresQueryBuilder);
	if native::query(&sql)
		.fetch_optional(pool.in_scope_with(outside, &scope))
		.await?
		.is_none()
	{
		return Err(Error::Conflict(
			"Node has no verified local Tenant copy".into(),
		));
	}
	Ok(())
}

pub(crate) async fn resolve(
	outside: &mut aidash_application::OutsideTx,
	directory: &Pool,
	tenant: &str,
	data: Data<'_>,
) -> Result<Placement> {
	let scope = TenancyScope::tenant(tenant)?;
	directory
		.atomic_with(outside, &scope, async |tx| {
			let mut query = Query::select();
			query
				.column((Alias::new("tenants"), Alias::new("home_cell")))
				.from(Alias::new("tenants"))
				.and_where(Expr::col(("tenants", "name")).eq(tenant));
			if let Data::Node(node) | Data::TenantAndNode(node) = data {
				query
					.column((Alias::new("node_names"), Alias::new("cell")))
					.column(("node_names", "cell_generation"))
					.inner_join(
						Alias::new("node_names"),
						Expr::col(("node_names", "tenant")).eq(Expr::col(("tenants", "name"))),
					)
					.and_where(Expr::col(("node_names", "name")).eq(node));
			}
			let row = native::query(&query.to_string(PostgresQueryBuilder))
				.fetch_optional(tx)
				.await?
				.ok_or_else(|| Error::NotFound("placement not found".into()))?;
			let home: String = row.try_get("home_cell")?;
			match data {
				Data::Node(_) | Data::TenantAndNode(_) => {
					let cell: String = row.try_get("cell")?;
					let separate = (cell != home).then_some(home);
					Ok(Placement {
						cell,
						home: separate,
						moved: row.try_get::<i64>("cell_generation")? != 0,
					})
				}
				Data::Tenant => Ok(Placement {
					cell: home,
					home: None,
					moved: false,
				}),
			}
		})
		.await
}

pub(crate) fn endpoint(
	settings: &crate::config::settings::ProjectSettings,
	default_url: &str,
	cell: &str,
) -> Result<String> {
	if cell == "default" {
		return Ok(default_url.to_owned());
	}
	settings
		.core
		.databases
		.get(&format!("cell_{cell}"))
		.map(|db| db.to_url())
		.ok_or_else(|| Error::Invalid("unknown Cell".into()))
}

/// One-shot commands use the unprivileged host login even on a named Cell.
pub(crate) async fn command_pool(url: &str) -> Result<Pool> {
	let db = super::runtime::connect_command(url, 4).await?;
	Ok(Pool::from(db.into_postgres().ok_or(Error::Internal(
		"the command connection is not PostgreSQL".into(),
	))?))
}

/// One-shot Tenant commands open just the work pool on the authoritative home.
pub(crate) async fn command_home(
	outside: &mut aidash_application::OutsideTx,
	settings: &crate::config::settings::ProjectSettings,
	default_url: &str,
	tenant: &str,
) -> Result<Pool> {
	let directory = command_pool(default_url).await?;
	let home = resolve(outside, &directory, tenant, Data::Tenant)
		.await?
		.cell;
	if home == "default" {
		return Ok(directory);
	}
	directory.close().await;
	command_pool(&endpoint(settings, default_url, &home)?).await
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::apps::execution::test_database::{DatabaseFixture, database};
	use crate::apps::identity::repositories::standing_instructions::{
		self as instructions, Target,
	};
	use crate::database::{fixture::PoolFixture as _, test_root};
	use aidash_domain::nodes::NodeName;

	#[rstest::rstest]
	#[tokio::test]
	async fn cell_migrations_apply_to_both_groups_then_transactions_follow_placement(
		#[future] database: DatabaseFixture,
		#[future]
		#[from(database)]
		second: DatabaseFixture,
	) {
		let home = database.await;
		let second = second.await;
		let scope = home.tenant("placed").await;
		second.tenant("placed").await;
		let node = NodeName::derived("placed");
		let directory = home.pool().await;
		let cells = Cells::new([("second".to_owned(), second.url.clone())]);
		let mut admin = home.begin_fixture().await;
		native::query("INSERT INTO cell_directory_cells (name) VALUES ('second')")
			.execute(&mut *admin)
			.await
			.unwrap();
		native::query("UPDATE node_names SET cell='second' WHERE tenant='placed'")
			.execute(&mut *admin)
			.await
			.unwrap();
		admin.commit().await.unwrap();

		let refused = crate::database::test_root(async |outside| {
			cells
				.work(
					outside,
					&directory,
					"placed",
					Data::TenantAndNode(node.as_str()),
				)
				.await
		})
		.await;
		assert!(matches!(refused, Err(Error::Conflict(_))));
		let node_target = Target::Node(node.as_str());
		for (where_to, target, text) in [
			(Data::Tenant, Target::Tenant, "home only"),
			(Data::Node(node.as_str()), node_target, "node only"),
		] {
			let pool = crate::database::test_root(async |outside| {
				cells.work(outside, &directory, "placed", where_to).await
			})
			.await
			.unwrap();
			crate::database::test_root(async |outside| {
				pool.atomic_with(outside, &scope, async |tx| {
					instructions::set(tx, "placed", target, text, 0, "operator").await
				})
				.await
			})
			.await
			.unwrap();
		}
		for (db, home_text, node_text) in [(&home, "home only", ""), (&second, "", "node only")] {
			let mut tx = db.begin_in(&scope).await;
			assert_eq!(
				instructions::get(&mut *tx, "placed", Target::Tenant)
					.await
					.unwrap()
					.text,
				home_text
			);
			assert_eq!(
				instructions::get(&mut *tx, "placed", node_target)
					.await
					.unwrap()
					.text,
				node_text
			);
			tx.commit().await.unwrap();
		}
	}

	#[rstest::rstest]
	#[tokio::test]
	async fn refresh_restores_an_expired_lease_while_another_cell_stalls(
		#[future] database: DatabaseFixture,
		#[future]
		#[from(database)]
		second: DatabaseFixture,
	) {
		use reinhardt::query::IntoValue;
		let home = database.await;
		let second = second.await;
		let scope = home.tenant("healthy").await;
		home.tenant("blocked").await;
		second.tenant("healthy").await;
		// The matching receipt represents a policy already mirrored to the
		// destination before Cell refresh began retaining audit revisions.
		let policy = serde_json::json!({"tenant":"healthy","subjects":{},"policies":[]});
		let bundle = Query::insert()
			.into_table("authorization_bundles")
			.columns(["tenant", "revision", "document"])
			.values_panic([
				Expr::value("healthy"),
				Expr::value(1_i64),
				Expr::value(policy.clone()),
			])
			.to_string(PostgresQueryBuilder);
		for cell in [&home, &second] {
			let mut tx = cell.begin_in(&scope).await;
			native::query(&bundle).execute(&mut *tx).await.unwrap();
			tx.commit().await.unwrap();
		}
		let node = NodeName::derived("healthy");
		let directory = home.pool().await;
		let revision = uuid::Uuid::new_v4();
		let mut admin = home.begin_fixture().await;
		let register = Query::insert()
			.into_table(Alias::new("cell_directory_cells"))
			.columns(["name"])
			.values_panic(["stalled"])
			.values_panic(["second"])
			.to_string(PostgresQueryBuilder);
		native::query(&register).execute(&mut *admin).await.unwrap();
		for (tenant, cell) in [("blocked", "stalled"), ("healthy", "second")] {
			let switch = Query::update()
				.table(Alias::new("node_names"))
				.value("cell", cell)
				.and_where(Expr::col("tenant").eq(tenant))
				.to_string(PostgresQueryBuilder);
			native::query(&switch).execute(&mut *admin).await.unwrap();
		}
		let subscribe = Query::insert()
			.into_table(Alias::new("cell_home_revisions"))
			.columns(["tenant", "revision"])
			.values_panic(["healthy".into_value(), revision.into_value()])
			.to_string(PostgresQueryBuilder);
		native::query(&subscribe)
			.execute(&mut *admin)
			.await
			.unwrap();
		admin.commit().await.unwrap();
		let mut tx = second.begin_in(&scope).await;
		let expired = Query::insert()
			.into_table(Alias::new("cell_node_copies"))
			.columns(["tenant", "node", "phase", "move_key", "shared_revision"])
			.values_panic([
				"healthy".into_value(),
				node.as_str().into_value(),
				"active".into_value(),
				"moved".into_value(),
				revision.into_value(),
			])
			.to_string(PostgresQueryBuilder);
		native::query(&expired).execute(&mut *tx).await.unwrap();
		tx.commit().await.unwrap();
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let mut stalled = reqwest::Url::parse(&second.url).unwrap();
		stalled.set_host(Some("127.0.0.1")).unwrap();
		stalled
			.set_port(Some(listener.local_addr().unwrap().port()))
			.unwrap();
		let cells = Cells::new([
			("stalled".into(), stalled.to_string()),
			("second".into(), second.url.clone()),
		]);
		let writable = Query::select()
			.expr(Expr::cust_with_values(
				"public.aidash_node_writable(?, ?)",
				[Expr::value("healthy"), Expr::value(node.as_str())],
			))
			.to_string(PostgresQueryBuilder);
		let local = second.pool().await;
		let can_write = async || {
			native::query_scalar::<bool>(&writable)
				.scalar_one(local.in_scope(&scope))
				.await
				.unwrap()
		};
		assert!(!can_write().await);
		tokio::time::timeout(
			std::time::Duration::from_secs(4),
			crate::database::test_root(async |outside| cells.refresh(outside, &directory).await),
		)
		.await
		.unwrap()
		.unwrap();
		assert!(can_write().await);
		let history = Query::select()
			.column("document")
			.from("authorization_revisions")
			.and_where(Expr::col("tenant").eq("healthy"))
			.and_where(Expr::col("revision").eq(1_i64))
			.to_string(PostgresQueryBuilder);
		let retained: serde_json::Value = native::query_scalar(&history)
			.scalar_one(local.in_scope(&scope))
			.await
			.unwrap();
		assert_eq!(retained, policy);
	}

	#[tokio::test]
	async fn cross_cell_prepared_empty_commits_cleanly() {
		let committed = CrossCellPrepared::empty().commit_all().await.unwrap();
		assert!(committed.is_empty());
	}

	async fn sized(db: &DatabaseFixture, connections: u32) -> Pool {
		let options = db.pool().await.connect_options();
		Pool::from(
			sqlx::postgres::PgPoolOptions::new()
				.max_connections(connections)
				.acquire_timeout(std::time::Duration::from_secs(10))
				.connect_with(options.as_ref().clone())
				.await
				.unwrap(),
		)
	}

	#[rstest::rstest]
	#[tokio::test]
	async fn cross_cell_budget_rejects_undersized_pool_before_opening_any_cell(
		#[future] database: DatabaseFixture,
	) {
		let db = database.await;
		let scope = db.tenant("budget-exceeded").await;
		// Home and the owner are two names for one backend of one connection.
		let pool = sized(&db, 1).await;
		let error = CrossCellPlan::at_home("home", &pool)
			.with("owner", CellRole::NodeOwner, &pool)
			.open(&scope)
			.await
			.err()
			.expect("oversized Cross-Cell plan must be refused");
		assert!(
			matches!(error, Error::Unavailable(ref message) if message.contains("connection budget")),
			"unexpected error: {error}"
		);
		assert_eq!(pool.cross_cell_permits().available_permits(), 1);
	}

	#[rstest::rstest]
	#[tokio::test]
	async fn cross_cell_plan_opens_each_cell_once_and_commits_the_directory_last(
		#[future] database: DatabaseFixture,
		#[future]
		#[from(database)]
		second: DatabaseFixture,
		#[future]
		#[from(database)]
		third: DatabaseFixture,
	) {
		let (home, directory, owner) = (database.await, second.await, third.await);
		let scope = home.tenant("cross-cell-order").await;
		directory.tenant("cross-cell-order").await;
		owner.tenant("cross-cell-order").await;
		let (home, directory, owner) = (
			home.pool().await,
			directory.pool().await,
			owner.pool().await,
		);
		let plan = CrossCellPlan::at_home("cell-h", &home)
			.with("cell-h", CellRole::NodeOwner, &home)
			.with("cell-z", CellRole::NodeOwner, &owner)
			.with("default", CellRole::NodeOwner, &directory)
			.with("default", CellRole::Directory, &directory);
		let max = |pool: &Pool| pool.usage().max as usize;
		let (home_tx, prepared) = plan.clone().open_with_home(&scope).await.unwrap();
		assert_eq!(
			prepared
				.guards()
				.iter()
				.map(|guard| (guard.cell(), guard.role()))
				.collect::<Vec<_>>(),
			vec![
				("cell-z", CellRole::NodeOwner),
				("default", CellRole::Directory),
			]
		);
		for pool in [&home, &directory, &owner] {
			assert_eq!(pool.cross_cell_permits().available_permits(), max(pool) - 1);
		}
		assert_eq!(
			prepared.commit_all().await.unwrap(),
			vec!["cell-z".to_owned(), "default".to_owned()]
		);
		home_tx.commit().await.unwrap();

		let ordered = CrossCellPlan::at_home("cell-h", &home)
			.with("cell-a", CellRole::Directory, &directory)
			.with("cell-z", CellRole::NodeOwner, &owner);
		assert_eq!(
			ordered
				.open(&scope)
				.await
				.unwrap()
				.commit_all()
				.await
				.unwrap(),
			vec!["cell-z".to_owned(), "cell-a".to_owned()],
			"the Directory commits last even when its name sorts first"
		);

		// The token opens nothing while the other Cells are open, so home opens
		// through the plan, and the token works again afterwards.
		let committed = crate::database::test_root(async |outside| {
			let prepared = plan.clone().open(&scope).await?;
			let committed = prepared
				.home()
				.atomic(outside, &home, &scope, async |_tx| {
					prepared.commit_all().await.map_err(|failure| failure.error)
				})
				.await?;
			home.atomic_with(outside, &scope, async |_tx| Ok(()))
				.await?;
			Ok::<_, Error>(committed)
		})
		.await
		.unwrap();
		assert_eq!(committed, ["cell-z", "default"]);

		let (home_tx, prepared) = plan.open_with_home(&scope).await.unwrap();
		prepared.rollback_all().await.unwrap();
		home_tx.rollback().await.unwrap();
		for pool in [&home, &directory, &owner] {
			assert_eq!(pool.cross_cell_permits().available_permits(), max(pool));
		}
	}

	/// Each operation has the other's home as its owner. Without a common
	/// reservation both would open one Cell and wait for the second.
	#[rstest::rstest]
	#[tokio::test]
	async fn opposite_cross_cell_operations_never_hold_half_of_each_others_connections(
		#[future] database: DatabaseFixture,
		#[future]
		#[from(database)]
		second: DatabaseFixture,
	) {
		let (first, second) = (database.await, second.await);
		let scope = first.tenant("opposite-cells").await;
		second.tenant("opposite-cells").await;
		let left = sized(&first, 1).await;
		let right = sized(&second, 1).await;
		let operation = async |home: (&'static str, Pool), owner: (&'static str, Pool)| {
			for _ in 0..20 {
				let (home_tx, prepared) = CrossCellPlan::at_home(home.0, &home.1)
					.with(owner.0, CellRole::NodeOwner, &owner.1)
					.open_with_home(&scope)
					.await?;
				tokio::task::yield_now().await;
				prepared
					.commit_all()
					.await
					.map_err(|failure| failure.error)?;
				home_tx.commit().await?;
			}
			Ok::<_, Error>(())
		};
		tokio::time::timeout(std::time::Duration::from_secs(8), async {
			tokio::try_join!(
				operation(("left", left.clone()), ("right", right.clone())),
				operation(("right", right.clone()), ("left", left.clone())),
			)
		})
		.await
		.expect("neither operation may wait for a connection the other one holds")
		.unwrap();
	}

	#[tokio::test]
	async fn cross_cell_search_cancels_remaining_tasks_on_first_match() {
		let (started_tx, started_rx) = tokio::sync::oneshot::channel();
		let (dropped_tx, dropped_rx) = tokio::sync::oneshot::channel();

		struct NotifyOnDrop(Option<tokio::sync::oneshot::Sender<()>>);
		impl Drop for NotifyOnDrop {
			fn drop(&mut self) {
				if let Some(tx) = self.0.take() {
					let _ = tx.send(());
				}
			}
		}

		type Search =
			std::pin::Pin<Box<dyn std::future::Future<Output = Option<&'static str>> + Send>>;
		let slow: Search = Box::pin(async move {
			let _guard = NotifyOnDrop(Some(dropped_tx));
			let _ = started_tx.send(());
			std::future::pending::<Option<&'static str>>().await
		});
		let fast: Search = Box::pin(async move {
			let _ = started_rx.await;
			Some("found")
		});
		let outcome =
			CrossCellCoordinator::search_cells(vec![slow, fast], (), |_, item| match item {
				Some(found) => std::ops::ControlFlow::Break(found),
				None => std::ops::ControlFlow::Continue(()),
			})
			.await
			.unwrap();
		assert_eq!(outcome, Ok("found"));
		tokio::time::timeout(std::time::Duration::from_secs(2), dropped_rx)
			.await
			.expect("losing Cross-Cell search task must be cancelled and dropped")
			.unwrap();
	}

	#[rstest::rstest]
	#[tokio::test]
	async fn worker_tenant_pool_refuses_non_home_replica_while_server_routes_to_home(
		#[future] database: DatabaseFixture,
		#[future]
		#[from(database)]
		second: DatabaseFixture,
	) {
		let home = database.await;
		let second = second.await;
		let scope = home.tenant("two-cell-tenant").await;
		second.tenant("two-cell-tenant").await;
		let node = NodeName::derived("two-cell-tenant");

		// Register Cell B in Home A's Directory and mark Cell B as an active
		// non-home replica for the moved Node.
		let mut admin = home.begin_fixture().await;
		native::query("INSERT INTO cell_directory_cells (name) VALUES ('second')")
			.execute(&mut *admin)
			.await
			.unwrap();
		native::query(
			"UPDATE node_names SET cell = 'second', cell_generation = 1 WHERE tenant = 'two-cell-tenant'",
		)
		.execute(&mut *admin)
		.await
		.unwrap();
		admin.commit().await.unwrap();

		let mut replica_tx = second.begin_in(&scope).await;
		native::query(
			"INSERT INTO cell_node_copies (node, tenant, move_key, phase, home_seen_at, shared_revision)
			 VALUES ($1, 'two-cell-tenant', 'moved-to-second', 'active', now(), gen_random_uuid())",
		)
		.bind(node.as_str())
		.execute(&mut *replica_tx)
		.await
		.unwrap();
		replica_tx.commit().await.unwrap();

		// A worker (`Cells::default()`) on Cell B refuses Tenant writes even
		// though its moved Node is active, and also refuses on Home A while
		// multi-Cell placement exists.
		let second_pool = second.pool().await;
		let home_pool = home.pool().await;
		for pool in [&second_pool, &home_pool] {
			let refused = crate::database::test_root(async |outside| {
				pool.atomic_with(outside, &scope, async |tx| {
					Cells::require_local_tenant_home(tx, "two-cell-tenant").await
				})
				.await
			})
			.await;
			assert!(matches!(refused, Err(Error::Conflict(_))));
		}

		// The server with Directory access resolves Home Cell A and writes
		// authoritatively there.
		let server_cells = Cells::new([("second".to_owned(), second.url.clone())]);
		let resolved = crate::database::test_root(async |outside| {
			server_cells
				.work(outside, &home_pool, "two-cell-tenant", Data::Tenant)
				.await
		})
		.await
		.unwrap();
		crate::database::test_root(async |outside| {
			resolved
				.atomic_with(outside, &scope, async |tx| {
					instructions::set(
						tx,
						"two-cell-tenant",
						Target::Tenant,
						"from server",
						0,
						"op",
					)
					.await
				})
				.await
		})
		.await
		.unwrap();
		let mut check = home.begin_in(&scope).await;
		assert_eq!(
			instructions::get(&mut *check, "two-cell-tenant", Target::Tenant)
				.await
				.unwrap()
				.text,
			"from server"
		);
		check.commit().await.unwrap();
	}

	/// Each of the five replicated `tenants` setting columns must independently
	/// advance `cell_home_revisions` when updated at Home Cell A and propagate
	/// to a moved Node's Cell B replica via `Cells::refresh` without touching
	/// placement columns (#2285, ADR 0198).
	#[rstest::rstest]
	#[tokio::test]
	async fn tenant_settings_home_writes_advance_revision_and_refresh_moved_node_replica(
		#[future] database: DatabaseFixture,
		#[future]
		#[from(database)]
		second: DatabaseFixture,
	) {
		use crate::apps::identity::{
			models::Tenant,
			repositories::{conductor_model, goal_judge, tenants, time_zones},
		};
		use aidash_domain::{TaskModel, identity::time_zones::TimeZoneName, registry::EntityRef};
		use reinhardt::query::IntoValue;

		let home = database.await;
		let second = second.await;
		let tenant = "replicated-settings";
		let scope = home.tenant(tenant).await;
		second.tenant(tenant).await;
		let node = NodeName::derived(tenant);

		let policy = serde_json::json!({"tenant": tenant, "subjects": {}, "policies": []});
		let bundle = Query::insert()
			.into_table("authorization_bundles")
			.columns(["tenant", "revision", "document"])
			.values_panic([Expr::value(tenant), Expr::value(1_i64), Expr::value(policy)])
			.to_string(PostgresQueryBuilder);
		for cell in [&home, &second] {
			let mut tx = cell.begin_in(&scope).await;
			native::query(&bundle).execute(&mut *tx).await.unwrap();
			tx.commit().await.unwrap();
		}

		let model_meta = serde_json::json!({
			"id": "home-replicated-model",
			"version": "1.0.0",
			"kind": "model",
			"name": {"en": "Home model"},
			"description": {"en": "Replicated model"},
			"schema": {"type": "object"},
			"config": {
				"provider": "openai_compatible",
				"model_id": "fixture",
				"endpoint": "http://127.0.0.1:1/v1",
				"context_window": 262144,
				"provider_max_output_tokens": 4096,
				"modalities": ["text"],
				"cost": {}
			}
		});
		let mut reg_tx = home.begin_in(&scope).await;
		native::query(
			"INSERT INTO registry (tenant, id, version, kind, metadata)
			 VALUES ($1, 'home-replicated-model', '1.0.0', 'model', $2)",
		)
		.bind(tenant)
		.bind(model_meta)
		.execute(&mut *reg_tx)
		.await
		.unwrap();
		reg_tx.commit().await.unwrap();

		let initial_rev = uuid::Uuid::new_v4();
		let mut admin = home.begin_fixture().await;
		native::query("INSERT INTO cell_directory_cells (name) VALUES ('second')")
			.execute(&mut *admin)
			.await
			.unwrap();
		native::query(
			"UPDATE node_names SET cell = 'second', cell_generation = 1 WHERE tenant = $1",
		)
		.bind(tenant)
		.execute(&mut *admin)
		.await
		.unwrap();
		native::query("INSERT INTO cell_home_revisions (tenant, revision) VALUES ($1, $2)")
			.bind(tenant)
			.bind(initial_rev)
			.execute(&mut *admin)
			.await
			.unwrap();
		admin.commit().await.unwrap();

		let mut replica_setup = second.begin_in(&scope).await;
		let copy_insert = Query::insert()
			.into_table(Alias::new("cell_node_copies"))
			.columns(["tenant", "node", "phase", "move_key", "shared_revision"])
			.values_panic([
				tenant.into_value(),
				node.as_str().into_value(),
				"active".into_value(),
				"moved".into_value(),
				initial_rev.into_value(),
			])
			.to_string(PostgresQueryBuilder);
		native::query(&copy_insert)
			.execute(&mut *replica_setup)
			.await
			.unwrap();
		replica_setup.commit().await.unwrap();

		let directory = home.pool().await;
		let cells = Cells::new([("second".to_owned(), second.url.clone())]);
		let read_home_rev = async || -> uuid::Uuid {
			let mut tx = home.begin_in(&scope).await;
			let rev: uuid::Uuid =
				native::query_scalar("SELECT revision FROM cell_home_revisions WHERE tenant = $1")
					.bind(tenant)
					.scalar_one(&mut *tx)
					.await
					.unwrap();
			tx.commit().await.unwrap();
			rev
		};

		let mut last_rev = initial_rev;
		let model_ref = EntityRef {
			id: "home-replicated-model".into(),
			version: "1.0.0".into(),
		};
		let task_model = TaskModel {
			model: model_ref.clone(),
			reasoning_effort: None,
		};

		// 1. label
		{
			let mut tx = home.begin_in(&scope).await;
			tenants::relabel(&mut *tx, tenant, "Canonical Label")
				.await
				.unwrap();
			tx.commit().await.unwrap();
		}
		let rev = read_home_rev().await;
		assert_ne!(
			rev, last_rev,
			"label update must advance cell_home_revisions"
		);
		last_rev = rev;
		test_root(async |outside| cells.refresh(outside, &directory).await)
			.await
			.unwrap();
		{
			let mut tx = second.begin_in(&scope).await;
			let replicated: Option<String> =
				native::query_scalar("SELECT label FROM tenants WHERE name = $1")
					.bind(tenant)
					.scalar_one(&mut *tx)
					.await
					.unwrap();
			assert_eq!(replicated.as_deref(), Some("Canonical Label"));
			tx.commit().await.unwrap();
		}

		// 2. default_time_zone
		{
			let mut tx = home.begin_in(&scope).await;
			let zone = TimeZoneName::parse("Asia/Tokyo").unwrap();
			time_zones::set_tenant(&mut *tx, tenant, &zone)
				.await
				.unwrap();
			tx.commit().await.unwrap();
		}
		let rev = read_home_rev().await;
		assert_ne!(
			rev, last_rev,
			"default_time_zone update must advance cell_home_revisions"
		);
		last_rev = rev;
		test_root(async |outside| cells.refresh(outside, &directory).await)
			.await
			.unwrap();
		{
			let mut tx = second.begin_in(&scope).await;
			assert_eq!(
				time_zones::tenant(&mut *tx, tenant)
					.await
					.unwrap()
					.as_deref(),
				Some("Asia/Tokyo")
			);
			tx.commit().await.unwrap();
		}

		// 3. goal_judge_model
		{
			let mut tx = home.begin_in(&scope).await;
			goal_judge::set(
				&mut *tx,
				tenant,
				&aidash_domain::goal::GoalJudgePolicy {
					models: vec![model_ref.clone()],
					require_distinct_judge_family: true,
				},
			)
			.await
			.unwrap();
			tx.commit().await.unwrap();
		}
		let rev = read_home_rev().await;
		assert_ne!(
			rev, last_rev,
			"goal_judge_model update must advance cell_home_revisions"
		);
		last_rev = rev;
		test_root(async |outside| cells.refresh(outside, &directory).await)
			.await
			.unwrap();
		{
			let mut tx = second.begin_in(&scope).await;
			assert_eq!(
				goal_judge::read_policy(&mut *tx, tenant).await.unwrap(),
				aidash_domain::goal::GoalJudgePolicy {
					models: vec![model_ref.clone()],
					require_distinct_judge_family: true
				}
			);
			tx.commit().await.unwrap();
		}

		// 4. conductor_model
		{
			let mut tx = home.begin_in(&scope).await;
			conductor_model::set(&mut *tx, tenant, Some(&task_model))
				.await
				.unwrap();
			tx.commit().await.unwrap();
		}
		let rev = read_home_rev().await;
		assert_ne!(
			rev, last_rev,
			"conductor_model update must advance cell_home_revisions"
		);
		last_rev = rev;
		test_root(async |outside| cells.refresh(outside, &directory).await)
			.await
			.unwrap();
		{
			let mut tx = second.begin_in(&scope).await;
			assert_eq!(
				conductor_model::read(&mut *tx, tenant).await.unwrap(),
				Some(task_model.clone())
			);
			tx.commit().await.unwrap();
		}

		// 5. credential_max_seconds
		{
			let mut tx = home.begin_in(&scope).await;
			native::query("UPDATE tenants SET credential_max_seconds = 7200 WHERE name = $1")
				.bind(tenant)
				.execute(&mut *tx)
				.await
				.unwrap();
			tx.commit().await.unwrap();
		}
		let rev = read_home_rev().await;
		assert_ne!(
			rev, last_rev,
			"credential_max_seconds update must advance cell_home_revisions"
		);
		test_root(async |outside| cells.refresh(outside, &directory).await)
			.await
			.unwrap();
		{
			let mut tx = second.begin_in(&scope).await;
			assert_eq!(
				Tenant::credential_maximum(&mut *tx, tenant, 86400, false)
					.await
					.unwrap(),
				7200
			);
			let home_cell: String =
				native::query_scalar("SELECT home_cell FROM tenants WHERE name = $1")
					.bind(tenant)
					.scalar_one(&mut *tx)
					.await
					.unwrap();
			assert_eq!(home_cell, "default");
			tx.commit().await.unwrap();
		}
	}

	/// Moving a Node from a named Home Cell (`second`) to the `default` Cell
	/// (which is also the Directory database) must complete without waiting on
	/// `move-node`'s own Directory `claim` lock, preserve the Directory claim
	/// and `home_cell`, and mirror Tenant settings updated at Home across a
	/// copy-to-refresh barrier (ADR 0198, ADR 0256, #2285).
	#[rstest::rstest]
	#[tokio::test]
	async fn move_node_from_named_home_to_default_mirrors_post_barrier_tenant_settings(
		#[future] database: DatabaseFixture,
		#[future]
		#[from(database)]
		second: DatabaseFixture,
	) {
		use crate::apps::identity::{
			models::Tenant,
			repositories::{conductor_model, goal_judge, tenants, time_zones},
			services::node_purge::copy::{MoveRequest, move_node_with_barrier},
		};
		use aidash_domain::{
			TaskModel, identity::time_zones::TimeZoneName, nodes::DeploymentId, registry::EntityRef,
		};

		let default_db = database.await;
		let second_db = second.await;
		let tenant = "named-home-to-default";
		let scope = TenancyScope::tenant(tenant).unwrap();
		let node = NodeName::derived(tenant);

		let model_meta = serde_json::json!({
			"id": "home-replicated-model",
			"version": "1.0.0",
			"kind": "model",
			"name": {"en": "Home model"},
			"description": {"en": "Replicated model"},
			"schema": {"type": "object"},
			"config": {
				"provider": "openai_compatible",
				"model_id": "fixture",
				"endpoint": "http://127.0.0.1:1/v1",
				"context_window": 262144,
				"provider_max_output_tokens": 4096,
				"modalities": ["text"],
				"cost": {}
			}
		});
		let model_ref = EntityRef {
			id: "home-replicated-model".into(),
			version: "1.0.0".into(),
		};
		let task_model = TaskModel {
			model: model_ref.clone(),
			reasoning_effort: None,
		};

		// Provision Directory / destination (`default`) with `home_cell = 'second'`
		// and stale Tenant settings, plus the Node's permanent name claim (`cell = 'second'`).
		{
			let mut tx = default_db.begin_fixture().await;
			native::query("INSERT INTO cell_directory_cells (name) VALUES ('second')")
				.execute(&mut *tx)
				.await
				.unwrap();
			native::query(
				"INSERT INTO tenants (name, label, default_time_zone, credential_max_seconds, home_cell, personal, created_at, created_by_kind)
				 VALUES ($1, 'Stale Directory Label', 'UTC', 3600, 'second', false, now(), 'deployment_administrator')",
			)
			.bind(tenant)
			.execute(&mut *tx)
			.await
			.unwrap();
			native::query(
				"INSERT INTO node_names (name, tenant, cell, cell_generation, created_at)
				 VALUES ($1, $2, 'second', 0, now())",
			)
			.bind(node.as_str())
			.bind(tenant)
			.execute(&mut *tx)
			.await
			.unwrap();
			native::query(
				"INSERT INTO authorization_bundles (tenant, revision, document)
				 VALUES ($1, 1, $2)",
			)
			.bind(tenant)
			.bind(serde_json::json!({"tenant": tenant, "subjects": {}, "policies": []}))
			.execute(&mut *tx)
			.await
			.unwrap();
			tx.commit().await.unwrap();
		}

		// Provision named Home / source (`second`) with different initial Tenant
		// settings, authoritative policy, registered model, and the Node row.
		{
			let mut tx = second_db.begin_fixture().await;
			native::query(
				"INSERT INTO tenants (name, label, default_time_zone, credential_max_seconds, personal, created_at, created_by_kind)
				 VALUES ($1, 'Initial Home Label', 'America/New_York', 1800, false, now(), 'deployment_administrator')",
			)
			.bind(tenant)
			.execute(&mut *tx)
			.await
			.unwrap();
			native::query(
				"INSERT INTO node_names (name, tenant, created_at)
				 VALUES ($1, $2, now())",
			)
			.bind(node.as_str())
			.bind(tenant)
			.execute(&mut *tx)
			.await
			.unwrap();
			native::query(
				"INSERT INTO nodes (tenant, name, label, is_default, created_at, created_by_kind)
				 VALUES ($1, $2, 'Source Node', false, now(), 'deployment_administrator')",
			)
			.bind(tenant)
			.bind(node.as_str())
			.execute(&mut *tx)
			.await
			.unwrap();
			native::query(
				"INSERT INTO authorization_bundles (tenant, revision, document)
				 VALUES ($1, 2, $2)",
			)
			.bind(tenant)
			.bind(serde_json::json!({
				"tenant": tenant,
				"subjects": {"alice": {"kind": "user"}},
				"policies": []
			}))
			.execute(&mut *tx)
			.await
			.unwrap();
			native::query(
				"INSERT INTO authorization_revisions (tenant, revision, document, actor)
				 SELECT tenant, revision, document, 'fixture'
				 FROM authorization_bundles
				 WHERE tenant = $1",
			)
			.bind(tenant)
			.execute(&mut *tx)
			.await
			.unwrap();
			native::query(
				"INSERT INTO registry (tenant, id, version, kind, metadata)
				 VALUES ($1, 'home-replicated-model', '1.0.0', 'model', $2)",
			)
			.bind(tenant)
			.bind(model_meta)
			.execute(&mut *tx)
			.await
			.unwrap();
			tx.commit().await.unwrap();
		}

		let deployment = DeploymentId::parse("aidash://cell-move-fixture").unwrap();
		let default_owner = default_db.owner_url.clone();
		let second_owner = second_db.owner_url.clone();
		let endpoint = move |cell: &str| match cell {
			"default" => Ok(default_owner.clone()),
			"second" => Ok(second_owner.clone()),
			_ => Err(Error::Invalid("unknown Cell".into())),
		};

		let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
		let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
		let request = MoveRequest {
			tenant,
			node: &node,
			source: "second",
			target: "default",
			generation: 0,
			deployment: &deployment,
			directory_url: &default_db.owner_url,
		};

		let move_fut = tokio::time::timeout(
			std::time::Duration::from_secs(15),
			move_node_with_barrier(request, endpoint, async move || {
				entered_tx.send(()).unwrap();
				release_rx.await.unwrap();
				Ok(())
			}),
		);

		let barrier_fut = async {
			let arrived = tokio::time::timeout(std::time::Duration::from_secs(15), entered_rx)
				.await
				.expect("move-node must reach copy-to-refresh barrier");
			if arrived.is_err() {
				return;
			}
			// Before refresh runs, the Directory claim still points to `second`
			// and `default`'s Tenant settings remain stale.
			{
				let mut check = default_db.begin_fixture().await;
				let row = native::query(
					"SELECT cell, cell_generation FROM node_names WHERE tenant = $1 AND name = $2",
				)
				.bind(tenant)
				.bind(node.as_str())
				.fetch_one(&mut *check)
				.await
				.unwrap();
				assert_eq!(row.try_get::<String>("cell").unwrap(), "second");
				assert_eq!(row.try_get::<i64>("cell_generation").unwrap(), 0);
				let stale_label: Option<String> =
					native::query_scalar("SELECT label FROM tenants WHERE name = $1")
						.bind(tenant)
						.scalar_one(&mut *check)
						.await
						.unwrap();
				assert_eq!(stale_label.as_deref(), Some("Stale Directory Label"));
				check.commit().await.unwrap();
			}
			// Mutate all five replicated Tenant settings on named Home Cell
			// `second` between copy commit and refresh.
			{
				let mut tx = second_db.begin_in(&scope).await;
				tenants::relabel(&mut *tx, tenant, "Post-Barrier Home Label")
					.await
					.unwrap();
				tx.commit().await.unwrap();
			}
			{
				let mut tx = second_db.begin_in(&scope).await;
				let zone = TimeZoneName::parse("Asia/Tokyo").unwrap();
				time_zones::set_tenant(&mut *tx, tenant, &zone)
					.await
					.unwrap();
				tx.commit().await.unwrap();
			}
			{
				let mut tx = second_db.begin_in(&scope).await;
				goal_judge::set(
					&mut *tx,
					tenant,
					&aidash_domain::goal::GoalJudgePolicy {
						models: vec![model_ref.clone()],
						require_distinct_judge_family: true,
					},
				)
				.await
				.unwrap();
				tx.commit().await.unwrap();
			}
			{
				let mut tx = second_db.begin_in(&scope).await;
				conductor_model::set(&mut *tx, tenant, Some(&task_model))
					.await
					.unwrap();
				tx.commit().await.unwrap();
			}
			{
				let mut tx = second_db.begin_in(&scope).await;
				native::query("UPDATE tenants SET credential_max_seconds = 7200 WHERE name = $1")
					.bind(tenant)
					.execute(&mut *tx)
					.await
					.unwrap();
				tx.commit().await.unwrap();
			}
			let _ = release_tx.send(());
		};

		let (move_result, ()) = tokio::join!(move_fut, barrier_fut);
		move_result
			.expect("move-node to default must complete without waiting on its own Directory claim")
			.unwrap();

		// Verify Directory claim switched cleanly once, `home_cell` stayed
		// `second`, and all five post-barrier Home settings are live on `default`.
		let home_rev: uuid::Uuid = {
			let mut tx = second_db.begin_in(&scope).await;
			let rev =
				native::query_scalar("SELECT revision FROM cell_home_revisions WHERE tenant = $1")
					.bind(tenant)
					.scalar_one(&mut *tx)
					.await
					.unwrap();
			tx.commit().await.unwrap();
			rev
		};
		{
			let mut tx = default_db.begin_fixture().await;
			let placement = native::query(
				"SELECT cell, cell_generation FROM node_names WHERE tenant = $1 AND name = $2",
			)
			.bind(tenant)
			.bind(node.as_str())
			.fetch_one(&mut *tx)
			.await
			.unwrap();
			assert_eq!(placement.try_get::<String>("cell").unwrap(), "default");
			assert_eq!(placement.try_get::<i64>("cell_generation").unwrap(), 1);
			let home_cell: String =
				native::query_scalar("SELECT home_cell FROM tenants WHERE name = $1")
					.bind(tenant)
					.scalar_one(&mut *tx)
					.await
					.unwrap();
			assert_eq!(home_cell, "second");
			let copy_row = native::query(
				"SELECT phase, shared_revision FROM cell_node_copies WHERE tenant = $1 AND node = $2",
			)
			.bind(tenant)
			.bind(node.as_str())
			.fetch_one(&mut *tx)
			.await
			.unwrap();
			assert_eq!(copy_row.try_get::<String>("phase").unwrap(), "active");
			assert_eq!(
				copy_row
					.try_get::<Option<uuid::Uuid>>("shared_revision")
					.unwrap(),
				Some(home_rev)
			);
			let writable: bool = native::query_scalar("SELECT public.aidash_node_writable($1, $2)")
				.bind(tenant)
				.bind(node.as_str())
				.scalar_one(&mut *tx)
				.await
				.unwrap();
			assert!(writable);
			tx.commit().await.unwrap();
		}
		{
			let mut tx = default_db.begin_in(&scope).await;
			let replicated_label: Option<String> =
				native::query_scalar("SELECT label FROM tenants WHERE name = $1")
					.bind(tenant)
					.scalar_one(&mut *tx)
					.await
					.unwrap();
			assert_eq!(replicated_label.as_deref(), Some("Post-Barrier Home Label"));
			assert_eq!(
				time_zones::tenant(&mut *tx, tenant)
					.await
					.unwrap()
					.as_deref(),
				Some("Asia/Tokyo")
			);
			assert_eq!(
				goal_judge::read_policy(&mut *tx, tenant).await.unwrap(),
				aidash_domain::goal::GoalJudgePolicy {
					models: vec![model_ref.clone()],
					require_distinct_judge_family: true
				}
			);
			assert_eq!(
				conductor_model::read(&mut *tx, tenant).await.unwrap(),
				Some(task_model.clone())
			);
			assert_eq!(
				Tenant::credential_maximum(&mut *tx, tenant, 86400, false)
					.await
					.unwrap(),
				7200
			);
			tx.commit().await.unwrap();
		}

		// Subsequent Home setting change also refreshes `default` cleanly via
		// standalone `Cells::refresh` (strict ADR 0256 order: 140 -> 160 -> 230).
		{
			let mut tx = second_db.begin_in(&scope).await;
			tenants::relabel(&mut *tx, tenant, "Post-Move Refreshed Label")
				.await
				.unwrap();
			tx.commit().await.unwrap();
		}
		let directory = default_db.pool().await;
		let cells = Cells::new([("second".to_owned(), second_db.url.clone())]);
		test_root(async |outside| cells.refresh(outside, &directory).await)
			.await
			.unwrap();
		{
			let mut tx = default_db.begin_in(&scope).await;
			let replicated_label: Option<String> =
				native::query_scalar("SELECT label FROM tenants WHERE name = $1")
					.bind(tenant)
					.scalar_one(&mut *tx)
					.await
					.unwrap();
			assert_eq!(
				replicated_label.as_deref(),
				Some("Post-Move Refreshed Label")
			);
			let home_cell: String =
				native::query_scalar("SELECT home_cell FROM tenants WHERE name = $1")
					.bind(tenant)
					.scalar_one(&mut *tx)
					.await
					.unwrap();
			assert_eq!(home_cell, "second");
			tx.commit().await.unwrap();
		}
	}
}
