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

#[derive(Default)]
pub(crate) struct Cells {
	// Only the server constructs a Directory. Workers use Cells::default().
	directory: bool,
	groups: BTreeMap<String, (String, OnceCell<ProcessPools>)>,
}

pub(crate) struct Placement {
	pub cell: String,
	pub home: Option<String>,
	pub moved: bool,
}

/// Credentials carry a Tenant but no Node. Take a single Directory snapshot
/// for the search, then verify the owner's receipt in the selected Cell.
pub(crate) struct TenantPlacements {
	pub home: String,
	/// Only exceptions to the original home placement. A Node that returned
	/// home still has a move receipt and must prove it is active.
	pub nodes: BTreeMap<String, Placement>,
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
				.map(|(name, url)| (name, (url, OnceCell::new())))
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
		use futures_util::StreamExt;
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
		let mut searches = futures_util::stream::FuturesUnordered::new();
		for (cell, nodes) in candidates {
			let scope = &scope;
			searches.push(async move {
				let pool = self.pool(directory, &cell).await?;
				let sql = Query::select()
					.column(Alias::new("node"))
					.from(Alias::new("threads"))
					.and_where(Expr::col("tenant").eq(tenant))
					.and_where(Expr::col("id").eq(Expr::value(thread)))
					.and_where(Expr::col("node").is_in(nodes))
					.to_string(PostgresQueryBuilder);
				let found: Option<String> = native::query_scalar(&sql)
					.scalar_optional(pool.in_scope(scope))
					.await?;
				Ok::<_, Error>((cell, found))
			});
		}
		let mut unavailable = false;
		while let Some(result) = searches.next().await {
			match result {
				Ok((cell, Some(node))) => {
					let placement = resolve(directory, tenant, Data::Node(&node)).await?;
					if placement.cell != cell {
						return Err(Error::Unavailable("Thread placement changed".into()));
					}
					return Ok(ThreadLocation { node, placement });
				}
				Ok((_, None)) => {}
				Err(_) => unavailable = true,
			}
		}
		if unavailable {
			return Err(Error::Unavailable(
				"Thread placement could not be confirmed".into(),
			));
		}
		Err(Error::NotFound("channel unavailable".into()))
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
		// lease. Poll the independent renewals together and bound each attempt.
		let mut renewals = futures_util::stream::FuturesUnordered::new();
		let mut sync_targets = std::collections::BTreeSet::<(String, String, String)>::new();
		for row in rows {
			let tenant: String = row.try_get("tenant")?;
			let node: String = row.try_get("name")?;
			let home: String = row.try_get("home_cell")?;
			let cell: String = row.try_get("cell")?;
			let sync_memory = sync_targets.insert((tenant.clone(), home.clone(), cell.clone()));
			renewals.push(async move {
				let update = async {
					// Named sources use recovery capacity. Opposite moves
					// must never hold both sides' last work connections
					// while waiting for each other.
					let from = if home == "default" {
						directory.clone()
					} else {
						self.named(&home).await?.recovery.clone()
					};
					let to = self.pool(directory, &cell).await?;
					crate::apps::identity::services::node_purge::copy::shared::refresh(
						&from, &to, &tenant, &node,
					)
					.await?;
					if sync_memory {
						let sources =
							crate::apps::knowledge::repositories::memory_replication::source_cells(
								&from, &tenant,
							)
							.await
							.unwrap_or_else(|error| {
								tracing::warn!(%error, %tenant, "memory source cell discovery failed");
								Vec::new()
							});
						for source_cell in sources {
							let source_pool = if source_cell == home {
								Ok(from.clone())
							} else if source_cell == "default" {
								Ok(directory.clone())
							} else {
								self.named(&source_cell)
									.await
									.map(|pools| pools.recovery.clone())
							};
							match source_pool {
								Ok(src) => {
									let attempt = tokio::time::timeout(
										std::time::Duration::from_millis(500),
										crate::apps::knowledge::repositories::memory_replication::refresh_sources(
											&from, &home, &tenant, &source_cell, &src,
										),
									)
									.await;
									match attempt {
										Ok(Ok(())) => {}
										Ok(Err(error)) => {
											tracing::warn!(%error, %tenant, %source_cell, "memory source watermark refresh failed")
										}
										Err(_) => {
											tracing::warn!(%tenant, %source_cell, "memory source watermark refresh timed out")
										}
									}
								}
								Err(error) => {
									tracing::warn!(%error, %tenant, %source_cell, "memory source cell unavailable");
								}
							}
						}
						if let Err(error) =
							crate::apps::knowledge::repositories::memory_replication::pull(
								&from, &home, &to, &cell, &tenant,
							)
							.await
						{
							tracing::warn!(%error, %tenant, %cell, "memory replica pull failed");
						}
					}
					Ok::<_, Error>(())
				};
				match tokio::time::timeout(std::time::Duration::from_secs(2), update).await {
					Ok(Ok(())) => {}
					Ok(Err(error)) => tracing::warn!(%error, %node, "Tenant copy waiting for home"),
					Err(_) => tracing::warn!(%node, "Tenant copy refresh timed out"),
				}
			});
		}
		use futures_util::StreamExt;
		while renewals.next().await.is_some() {}
		Ok(())
	}
	pub(crate) async fn named(&self, cell: &str) -> Result<&ProcessPools> {
		let (url, pools) = self.groups.get(cell).ok_or_else(|| {
			Error::Unavailable("Cell has no configured PostgreSQL endpoint".into())
		})?;
		pools.get_or_try_init(|| ProcessPools::connect(url)).await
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
}
