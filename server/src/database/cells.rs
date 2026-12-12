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
	groups: BTreeMap<String, (String, OnceCell<ProcessPools>)>,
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

	/// Return the separate authority pool only to callers that need to lock
	/// a credential. Sessions and bearer credentials stay at home.
	pub(crate) async fn work_with_home(
		&self,
		directory: &Pool,
		tenant: &str,
		data: Data<'_>,
	) -> Result<(Pool, Option<Pool>)> {
		let (cell, home) = resolve(directory, tenant, data).await?;
		let pool = self.pool(directory, &cell).await?;
		if let (Some(home), Data::TenantAndNode(node)) = (home, data) {
			verify_active(&pool, tenant, node).await?;
			return Ok((pool, Some(self.pool(directory, &home).await?)));
		}
		Ok((pool, None))
	}

	async fn pool(&self, directory: &Pool, cell: &str) -> Result<Pool> {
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
		for row in rows {
			let tenant: String = row.try_get("tenant")?;
			let node: String = row.try_get("name")?;
			let home: String = row.try_get("home_cell")?;
			let cell: String = row.try_get("cell")?;
			renewals.push(async move {
				let update = async {
					let from = self.pool(directory, &home).await?;
					let to = self.pool(directory, &cell).await?;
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

pub(crate) async fn follow(store: crate::store::Store) -> Result<()> {
	loop {
		if let Err(error) = store.cells.refresh(&store.pool).await {
			tracing::warn!(%error,"Cell Directory refresh unavailable");
		}
		tokio::time::sleep(std::time::Duration::from_secs(1)).await;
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

pub(crate) async fn resolve(
	directory: &Pool,
	tenant: &str,
	data: Data<'_>,
) -> Result<(String, Option<String>)> {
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
					Ok((cell, separate))
				}
				Data::Tenant => Ok((home, None)),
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

/// One-shot Tenant commands open just the work pool on the authoritative home.
pub(crate) async fn command_home(
	settings: &crate::config::settings::ProjectSettings,
	default_url: &str,
	tenant: &str,
) -> Result<Pool> {
	async fn open(url: &str) -> Result<Pool> {
		let db = super::runtime::connect_command(url, 4).await?;
		Ok(Pool::from(db.into_postgres().ok_or(Error::Forbidden)?))
	}
	let directory = open(default_url).await?;
	let (home, _) = resolve(&directory, tenant, Data::Tenant).await?;
	if home == "default" {
		return Ok(directory);
	}
	directory.close().await;
	open(&endpoint(settings, default_url, &home)?).await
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
}
