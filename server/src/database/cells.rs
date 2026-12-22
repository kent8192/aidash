//! Resolve permanent claims on the original database before opening a data
//! transaction. Only pool handles are cached; a placement is read afresh.
use super::{native, native::Pool, runtime::ProcessPools};
use crate::{Error, Result};
use aidash_application::tenancy::TenancyScope;
use reinhardt::query::{
	Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use std::collections::BTreeMap;
use tokio::sync::OnceCell;

#[derive(Clone, Default)]
pub(crate) struct Cells {
	// Only the server constructs a Directory. Workers use Cells::default().
	directory: bool,
	groups: BTreeMap<String, (String, std::sync::Arc<OnceCell<ProcessPools>>)>,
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
	Home,
	NodeOwner,
}

/// Ordered participation plan for a Cross-Cell transaction.
///
/// The canonical lock order keeps an already-held Directory or Home anchor
/// first and sorts all newly acquired Cell names lexicographically with
/// duplicates merged so concurrent Cross-Cell operations acquire locks in one
/// global order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CrossCellPlan {
	anchor: Option<(String, CellRole)>,
	participants: BTreeMap<String, (CellRole, usize)>,
}

impl CrossCellPlan {
	pub(crate) fn new() -> Self {
		Self {
			anchor: None,
			participants: BTreeMap::new(),
		}
	}

	pub(crate) fn with_held_anchor(mut self, cell: impl Into<String>, role: CellRole) -> Self {
		self.anchor = Some((cell.into(), role));
		self
	}

	pub(crate) fn require(
		mut self,
		cell: impl Into<String>,
		role: CellRole,
		connections: usize,
	) -> Self {
		let cell = cell.into();
		if self.anchor.as_ref().is_some_and(|(held, _)| held == &cell) {
			return self;
		}
		let needed = connections.max(1);
		self.participants
			.entry(cell)
			.and_modify(|(existing_role, count)| {
				if role < *existing_role {
					*existing_role = role;
				}
				*count = count.saturating_add(needed);
			})
			.or_insert((role, needed));
		self
	}

	pub(crate) fn lock_order(&self) -> Vec<(&str, CellRole, usize)> {
		self.participants
			.iter()
			.map(|(cell, (role, count))| (cell.as_str(), *role, *count))
			.collect()
	}

	#[cfg(test)]
	pub(crate) fn total_connections(&self) -> usize {
		self.participants.values().map(|(_, count)| *count).sum()
	}
}

/// Validates combined connection requirements across every distinct
/// participating pool before acquiring the first Cross-Cell lock (ADR 0234).
pub(crate) struct CrossCellBudget;

impl CrossCellBudget {
	pub(crate) fn check(entries: &[(&str, &Pool, usize)]) -> Result<()> {
		let mut grouped: Vec<(&Pool, Vec<&str>, usize)> = Vec::new();
		for &(cell, pool, needed) in entries {
			if let Some((_, cells, total)) = grouped
				.iter_mut()
				.find(|(existing, _, _)| existing.same_backend(pool))
			{
				cells.push(cell);
				*total = total.saturating_add(needed);
			} else {
				grouped.push((pool, vec![cell], needed));
			}
		}
		for (pool, cells, required) in grouped {
			let max = pool.usage().max as usize;
			if required > max {
				return Err(Error::Unavailable(format!(
					"Cross-Cell connection budget exceeded for {} (required {required}, max {max})",
					cells.join(",")
				)));
			}
		}
		Ok(())
	}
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

	pub(crate) fn into_transaction(mut self) -> native::Transaction {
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

/// All acquired transactions of a Cross-Cell operation together with the
/// enclosing [`aidash_application::task_group::DisposalHold`], released in
/// reverse canonical acquisition order on rollback or cancellation.
pub(crate) struct CrossCellPrepared {
	guards: Vec<CellGuard>,
	_disposal_hold: Option<aidash_application::task_group::DisposalHold>,
}

impl CrossCellPrepared {
	pub(crate) fn empty() -> Self {
		Self {
			guards: Vec::new(),
			_disposal_hold: aidash_application::task_group::current_disposal_hold(),
		}
	}

	pub(crate) fn guards_mut(&mut self) -> &mut [CellGuard] {
		&mut self.guards
	}

	fn push(&mut self, cell: impl Into<String>, role: CellRole, tx: native::Transaction) {
		self.guards.push(CellGuard {
			cell: cell.into(),
			role,
			tx: Some(tx),
		});
	}

	fn pop(&mut self) -> Option<CellGuard> {
		self.guards.pop()
	}

	pub(crate) async fn commit_all(
		mut self,
	) -> std::result::Result<Vec<String>, CrossCellCommitFailure> {
		let mut committed = Vec::with_capacity(self.guards.len());
		let guards = std::mem::take(&mut self.guards);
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
}

#[cfg(test)]
impl CrossCellPrepared {
	pub(crate) fn len(&self) -> usize {
		self.guards.len()
	}

	pub(crate) fn guards(&self) -> &[CellGuard] {
		&self.guards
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

impl Drop for CrossCellPrepared {
	fn drop(&mut self) {
		while self.guards.pop().is_some() {}
	}
}

/// Named protocol coordinator for Cross-Cell transactions and isolated
/// Cross-Cell searches (ADR 0234).
pub(crate) struct CrossCellCoordinator;

impl CrossCellCoordinator {
	/// Acquire transactions for every Cell in `plan` in canonical lock order
	/// after validating the combined pool budget including `extra_held`.
	pub(crate) async fn begin_planned(
		plan: &CrossCellPlan,
		pools: &[(&str, &Pool)],
		extra_held: &[(&str, &Pool, usize)],
		scope: &TenancyScope,
	) -> Result<CrossCellPrepared> {
		let mut budget_entries: Vec<(&str, &Pool, usize)> = extra_held.to_vec();
		let mut ordered: Vec<(&str, CellRole, &Pool)> = Vec::new();
		for (cell, role, count) in plan.lock_order() {
			let pool = pools
				.iter()
				.find(|(name, _)| *name == cell)
				.map(|(_, pool)| *pool)
				.ok_or_else(|| Error::Unavailable(format!("missing pool for Cell {cell}")))?;
			budget_entries.push((cell, pool, count));
			ordered.push((cell, role, pool));
		}
		CrossCellBudget::check(&budget_entries)?;
		let mut prepared = CrossCellPrepared::empty();
		for (cell, role, pool) in ordered {
			let tx = pool.begin_in_cell(scope).await?;
			prepared.push(cell, role, tx);
		}
		Ok(prepared)
	}

	/// Acquire the Tenant home anchor transaction and an optional Node-owner
	/// lease transaction in canonical `Home -> NodeOwner` order after checking
	/// the combined connection budget.
	pub(crate) async fn begin_home_and_owner<T>(
		pool: &Pool,
		scope: &TenancyScope,
		resolve_owner: impl AsyncFnOnce(&mut native::Transaction) -> Result<(T, Option<(String, Pool)>)>,
	) -> Result<(native::Transaction, Option<native::Transaction>, T)> {
		CrossCellBudget::check(&[("home", pool, 1)])?;
		let mut prepared = CrossCellPrepared::empty();
		let mut home_tx = pool.begin(scope).await?;
		let (value, owner) = resolve_owner(&mut home_tx).await?;
		prepared.push("home", CellRole::Home, home_tx);
		let owner_tx = if let Some((cell, owner_pool)) = owner {
			CrossCellBudget::check(&[("home", pool, 1), (cell.as_str(), &owner_pool, 1)])?;
			let tx = owner_pool.begin_in_cell(scope).await?;
			prepared.push(cell, CellRole::NodeOwner, tx);
			prepared.pop().map(CellGuard::into_transaction)
		} else {
			None
		};
		let home_tx = prepared
			.pop()
			.expect("home anchor transaction is present")
			.into_transaction();
		Ok((home_tx, owner_tx, value))
	}

	/// Run a scoped transaction on one target Cell pool after checking its
	/// connection budget and retaining the enclosing disposal hold.
	pub(crate) async fn atomic_on_cell<T>(
		cell: &str,
		pool: &Pool,
		scope: &TenancyScope,
		work: impl for<'t> AsyncFnOnce(&'t mut reinhardt::db::orm::AtomicTransaction) -> Result<T>,
	) -> Result<T> {
		CrossCellBudget::check(&[(cell, pool, 1)])?;
		let _hold = aidash_application::task_group::current_disposal_hold();
		pool.atomic_in_cell(scope, work).await
	}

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
		directory: &Pool,
		tenant: &str,
	) -> Result<TenantPlacements> {
		if !self.directory {
			return Ok(TenantPlacements {
				home: "default".into(),
				nodes: BTreeMap::new(),
			});
		}
		TenantPlacements::read(directory, tenant).await
	}
}

impl TenantPlacements {
	pub(crate) async fn read(directory: &Pool, tenant: &str) -> Result<Self> {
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
			.fetch_all(directory.in_scope(&TenancyScope::tenant(tenant)?))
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
				.map(|(name, url)| (name, (url, std::sync::Arc::new(OnceCell::new()))))
				.collect(),
		}
	}

	pub(crate) async fn work(
		&self,
		directory: &Pool,
		tenant: &str,
		data: Data<'_>,
	) -> Result<Pool> {
		Ok(self.work_with_home(directory, tenant, data).await?.0)
	}

	/// Defer connecting to home. A Node-owned bearer can authorize a local
	/// read even while the authority for Tenant-wide sessions is offline.
	pub(crate) async fn work_with_home(
		&self,
		directory: &Pool,
		tenant: &str,
		data: Data<'_>,
	) -> Result<(Pool, Placement)> {
		let placement = resolve(directory, tenant, data).await?;
		let pool = self.pool(directory, &placement.cell).await?;
		if let Data::TenantAndNode(node) = data
			&& (placement.moved || placement.home.is_some())
		{
			verify_active(&pool, tenant, node).await?;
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
			.fetch_all(directory.in_scope(&scope))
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
					let found: Option<String> = native::query_scalar(&sql)
						.scalar_optional(pool.in_scope(&scope))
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
				let placement = resolve(directory, tenant, Data::Node(&node)).await?;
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

	async fn refresh(&self, directory: &Pool) -> Result<()> {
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
			.fetch_all(directory.in_scope(&scope))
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
					crate::apps::identity::services::node_purge::copy::shared::refresh(
						&from, &to, &tenant, &node,
					)
					.await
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
		if let Err(error) = store.cells.refresh(&store.pool).await {
			tracing::warn!(%error,"Cell Directory refresh unavailable");
		}
		tokio::time::sleep(std::time::Duration::from_secs(1)).await;
	}
}

impl Placement {
	/// Serialize admission with retirement, including a return to home. Only
	/// the original home placement can legitimately have no receipt.
	pub(crate) async fn lock_serving(
		&self,
		tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
		tenant: &str,
		node: &str,
	) -> Result<()> {
		let sql = Query::select()
			.columns(["phase", "shared_revision"].map(Alias::new))
			.from(Alias::new("cell_node_copies"))
			.and_where(Expr::col("tenant").eq(tenant))
			.and_where(Expr::col("node").eq(node))
			.lock(reinhardt::query::LockType::Share)
			.to_string(PostgresQueryBuilder);
		let active = match native::query(&sql).fetch_optional(tx).await? {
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

pub(crate) async fn verify_active(pool: &Pool, tenant: &str, node: &str) -> Result<()> {
	let scope = TenancyScope::tenant(tenant)?;
	let sql = Query::select()
		.column(Alias::new("phase"))
		.from(Alias::new("cell_node_copies"))
		.and_where(Expr::col("tenant").eq(tenant))
		.and_where(Expr::col("node").eq(node))
		.and_where(Expr::col("phase").eq("active"))
		.to_string(PostgresQueryBuilder);
	if native::query(&sql)
		.fetch_optional(pool.in_scope(&scope))
		.await?
		.is_none()
	{
		return Err(Error::Conflict(
			"Node has no verified local Tenant copy".into(),
		));
	}
	Ok(())
}

pub(crate) async fn resolve(directory: &Pool, tenant: &str, data: Data<'_>) -> Result<Placement> {
	let scope = TenancyScope::tenant(tenant)?;
	directory
		.atomic(&scope, async |tx| {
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
	Ok(Pool::from(db.into_postgres().ok_or(Error::Forbidden)?))
}

/// One-shot Tenant commands open just the work pool on the authoritative home.
pub(crate) async fn command_home(
	settings: &crate::config::settings::ProjectSettings,
	default_url: &str,
	tenant: &str,
) -> Result<Pool> {
	let directory = command_pool(default_url).await?;
	let home = resolve(&directory, tenant, Data::Tenant).await?.cell;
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

		let refused = cells
			.work(&directory, "placed", Data::TenantAndNode(node.as_str()))
			.await;
		assert!(matches!(refused, Err(Error::Conflict(_))));
		let node_target = Target::Node(node.as_str());
		for (where_to, target, text) in [
			(Data::Tenant, Target::Tenant, "home only"),
			(Data::Node(node.as_str()), node_target, "node only"),
		] {
			let pool = cells.work(&directory, "placed", where_to).await.unwrap();
			pool.atomic(&scope, async |tx| {
				instructions::set(tx, "placed", target, text, 0, "operator").await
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
		tokio::time::timeout(std::time::Duration::from_secs(4), cells.refresh(&directory))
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

	#[test]
	fn cross_cell_plan_deduplicates_and_orders_cells_canonically() {
		let plan = CrossCellPlan::new()
			.with_held_anchor("home", CellRole::Home)
			.require("home", CellRole::NodeOwner, 2)
			.require("cell-c", CellRole::NodeOwner, 1)
			.require("cell-a", CellRole::NodeOwner, 1)
			.require("cell-a", CellRole::Directory, 2);
		assert_eq!(
			plan.lock_order(),
			vec![
				("cell-a", CellRole::Directory, 3),
				("cell-c", CellRole::NodeOwner, 1),
			]
		);
		assert_eq!(plan.total_connections(), 4);
	}

	#[tokio::test]
	async fn cross_cell_prepared_empty_commits_cleanly() {
		let committed = CrossCellPrepared::empty().commit_all().await.unwrap();
		assert!(committed.is_empty());
	}

	#[rstest::rstest]
	#[tokio::test]
	async fn cross_cell_budget_rejects_undersized_pool_before_acquiring_locks(
		#[future] database: DatabaseFixture,
	) {
		let db = database.await;
		let pool = db.pool().await;
		let max = pool.usage().max as usize;
		let plan = CrossCellPlan::new().require("default", CellRole::Home, max + 1);
		let scope = db.tenant("budget-exceeded").await;
		let error = CrossCellCoordinator::begin_planned(&plan, &[("default", &pool)], &[], &scope)
			.await
			.err()
			.expect("oversized Cross-Cell plan must be refused");
		assert!(
			matches!(error, Error::Unavailable(ref message) if message.contains("connection budget")),
			"unexpected error: {error}"
		);
	}

	#[rstest::rstest]
	#[tokio::test]
	async fn cross_cell_prepared_commits_and_rolls_back_in_canonical_order(
		#[future] database: DatabaseFixture,
		#[future]
		#[from(database)]
		second: DatabaseFixture,
	) {
		let home = database.await;
		let other = second.await;
		let scope = home.tenant("cross-cell-order").await;
		other.tenant("cross-cell-order").await;
		let pool_a = home.pool().await;
		let pool_b = other.pool().await;
		let plan = CrossCellPlan::new()
			.require("cell-z", CellRole::NodeOwner, 1)
			.require("cell-a", CellRole::Home, 1);
		let prepared = CrossCellCoordinator::begin_planned(
			&plan,
			&[("cell-z", &pool_b), ("cell-a", &pool_a)],
			&[],
			&scope,
		)
		.await
		.unwrap();
		assert_eq!(prepared.len(), 2);
		assert_eq!(prepared.guards()[0].cell(), "cell-a");
		assert_eq!(prepared.guards()[0].role(), CellRole::Home);
		assert_eq!(prepared.guards()[1].cell(), "cell-z");
		assert_eq!(prepared.guards()[1].role(), CellRole::NodeOwner);
		let committed = prepared.commit_all().await.unwrap();
		assert_eq!(committed, vec!["cell-a".to_owned(), "cell-z".to_owned()]);

		let rollback_set = CrossCellCoordinator::begin_planned(
			&plan,
			&[("cell-z", &pool_b), ("cell-a", &pool_a)],
			&[],
			&scope,
		)
		.await
		.unwrap();
		rollback_set.rollback_all().await.unwrap();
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

		let slow = std::pin::Pin::from(Box::new(async move {
			let _guard = NotifyOnDrop(Some(dropped_tx));
			let _ = started_tx.send(());
			std::future::pending::<Option<&'static str>>().await
		})
			as std::pin::Pin<Box<dyn std::future::Future<Output = Option<&'static str>> + Send>>);
		let fast = std::pin::Pin::from(Box::new(async move {
			let _ = started_rx.await;
			Some("found")
		})
			as std::pin::Pin<Box<dyn std::future::Future<Output = Option<&'static str>> + Send>>);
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
}
