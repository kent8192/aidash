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
		let scope = TenancyScope::tenant(tenant)?;
		let cell = directory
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
					Data::Node(_) => row.try_get("cell"),
					Data::TenantAndNode(_) if row.try_get::<String>("cell")? != home => {
						Err(Error::Conflict(
							"operation needs Tenant and Node locks in the same Cell".into(),
						))
					}
					_ => Ok(home),
				}
			})
			.await?;
		if cell == "default" {
			return Ok(directory.clone());
		}
		let (url, pools) = self.groups.get(&cell).ok_or_else(|| {
			Error::Unavailable("Cell has no configured PostgreSQL endpoint".into())
		})?;
		let pool = pools.get_or_try_init(|| ProcessPools::connect(url)).await?;
		Ok(pool
			.work
			.clone()
			.with_dashboard_policy(directory.dashboard_policy().cloned()))
	}
}
