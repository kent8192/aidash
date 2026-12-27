//! pgvector executes inside the application's existing PostgreSQL pool.
//! Physical candidates remain subordinate to the portable source/authority checks.
use crate::database::lock_order::{self, LockKey, LockMode, LockResource};
use crate::{
	Error, Result,
	database::native::{self, Pool},
};
use aidash_application::ports::{EmbeddingProvider, VectorIndex};
use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
use aidash_domain::semantic::{Embedding, EmbeddingConfig, Point, VectorConfig, VectorFilter};
use async_trait::async_trait;
use reinhardt::query::{
	Alias, Expr, ExprTrait, OnConflict, Order, PostgresQueryBuilder, Query,
	QueryStatementBuilder as _, SimpleExpr,
};
use serde_json::Value;
use uuid::Uuid;

/// Deleting retired points and collections is semantic cleanup.
const CLEANUP: TenancyScope = TenancyScope::Deployment(DeploymentScopeReason::SemanticMaintenance);

#[derive(Clone)]
pub struct Transport {
	pub(crate) pool: Pool,
	pub(crate) embedding: aidash_integrations::semantic::SemanticClient,
}
fn provider(config: &VectorConfig) -> Result<()> {
	if config.provider != "postgres"
		|| config.endpoint != "local"
		|| config.credential_env.is_some()
	{
		return Err(Error::Invalid(
			"vector search requires the local PostgreSQL provider".into(),
		));
	}
	Ok(())
}
pub(super) fn vector(values: &[f32]) -> Result<SimpleExpr> {
	if values.is_empty()
		|| values.len() > 8192
		|| values.iter().any(|value| !value.is_finite())
		|| values.iter().all(|value| *value == 0.0)
	{
		return Err(Error::Invalid("invalid cosine embedding".into()));
	}
	let value = format!(
		"[{}]",
		values
			.iter()
			.map(ToString::to_string)
			.collect::<Vec<_>>()
			.join(",")
	);
	Ok(SimpleExpr::CustomWithExpr(
		"CAST(? AS vector)".into(),
		vec![Expr::value(value).into()],
	))
}
/// Preserve temporary database failures so Runs wait without consuming attempts.
/// Permanent failures remain non-retried failures.
fn lookup_failure(error: Error) -> aidash_application::Error {
	error.into()
}

#[async_trait]
impl EmbeddingProvider for Transport {
	async fn embed(
		&self,
		outside: &mut aidash_application::OutsideTx,
		config: &EmbeddingConfig,
		input: aidash_domain::semantic::EmbeddingInput<'_>,
	) -> aidash_application::Result<Embedding> {
		if self.embedding.context.tenant.is_empty() {
			return Err(aidash_application::Error::Invalid(
				"embedding requires current Tenant policy context".into(),
			));
		}
		self.embedding.embed(outside, config, input).await
	}
}
#[async_trait]
impl VectorIndex for Transport {
	async fn ensure_collection(
		&self,
		config: &VectorConfig,
		collection: &str,
		dimensions: usize,
	) -> aidash_application::Result<()> {
		let result: Result<()> = async {
			provider(config)?;
			if collection.is_empty() || collection.len() > 256 || !(1..=8192).contains(&dimensions)
			{
				return Err(Error::Invalid(
					"invalid PostgreSQL vector collection".into(),
				));
			}
			// Collections are Deployment-wide; no Tenant's vectors are touched.
			let pool = self.pool.clone();
			let collection = collection.to_owned();
			let output = crate::database::provider_io::try_isolated_root_scoped(move |outside| {
				Box::pin(async move {
					pool.scoped_with(outside, &TenancyScope::NoTenant, async |tx| {
						native::query(
							&Query::insert()
								.into_table(Alias::new("semantic_vector_collections"))
								.columns([Alias::new("collection"), Alias::new("dimensions")])
								.from_subquery(
									Query::select()
										.expr(Expr::value(collection.as_str()))
										.expr(Expr::value(dimensions as i32))
										.to_owned(),
								)
								.on_conflict(
									OnConflict::column(Alias::new("collection"))
										.do_nothing()
										.to_owned(),
								)
								.to_string(PostgresQueryBuilder),
						)
						.execute(&mut **tx)
						.await?;
						let mut query = Query::select();
						query
							.column(Alias::new("dimensions"))
							.from(Alias::new("semantic_vector_collections"))
							.and_where(Expr::col(Alias::new("collection")).eq(collection.as_str()));
						let width: i32 = lock_order::scalar_one(
							tx.as_mut(),
							LockResource::SemanticVectorCollections,
							vec![LockKey::Text(collection.to_owned())],
							LockMode::Share,
							None,
							query,
						)
						.await?;
						if width != dimensions as i32 {
							return Err(Error::Conflict(
								"embedding dimensions changed without a new index generation"
									.into(),
							));
						}
						Ok(())
					})
					.await
				})
			})
			.await
			.map_err(|error| Error::Conflict(error.to_string()))?;
			output.apply_refusal_note();
			output.value
		}
		.await;
		result.map_err(Into::into)
	}
	async fn upsert(
		&self,
		config: &VectorConfig,
		collection: &str,
		point: Uuid,
		values: &[f32],
		payload: Value,
	) -> aidash_application::Result<()> {
		let result: Result<()> = async {
			provider(config)?;
			let embedding = vector(values)?;
			let thread: Uuid = serde_json::from_value(payload["thread_id"].clone())?;
			let tenant = payload["tenant"]
				.as_str()
				.ok_or_else(|| Error::Invalid("missing vector tenant".into()))?
				.to_owned();
			let scope = aidash_application::tenancy::TenancyScope::tenant(&tenant)?;
			let pool = self.pool.clone();
			let collection = collection.to_owned();
			let value_len = values.len() as i32;
			let output = crate::database::provider_io::try_isolated_root_scoped(move |outside| {
				Box::pin(async move {
					pool.scoped_with(outside, &scope, async |tx| {
						let mut col_query = Query::select();
						col_query
							.column(Alias::new("dimensions"))
							.from(Alias::new("semantic_vector_collections"))
							.and_where(Expr::col(Alias::new("collection")).eq(collection.as_str()));
						let width: i32 = lock_order::scalar_one(
							tx.as_mut(),
							LockResource::SemanticVectorCollections,
							vec![LockKey::Text(collection.to_owned())],
							LockMode::Share,
							None,
							col_query,
						)
						.await?;
						if width != value_len {
							return Err(Error::Invalid("embedding dimension mismatch".into()));
						}
						// Point IDs are immutable source/index generations. A retry cannot move an ID to another scope.
						let mut vec_query = Query::select();
						vec_query
							.columns(["collection", "payload"].map(Alias::new))
							.from(Alias::new("semantic_vectors"))
							.and_where(Expr::col(Alias::new("id")).eq(Expr::value(point)));
						let existing: Option<(String, Value)> =
							lock_order::queries::query_optional_columns(
								tx.as_mut(),
								LockResource::SemanticVectors,
								vec![LockKey::Uuid(point)],
								LockMode::Update,
								None,
								vec_query,
								&["collection", "payload"],
							)
							.await?;
						if existing
							.as_ref()
							.is_some_and(|(c, p)| c != &collection || p != &payload)
						{
							return Err(Error::Conflict(
								"vector point identity already belongs to another source revision"
									.into(),
							));
						}
						native::query(
							&Query::insert()
								.into_table(Alias::new("semantic_vectors"))
								.columns([
									Alias::new("id"),
									Alias::new("collection"),
									Alias::new("thread_id"),
									Alias::new("tenant"),
									Alias::new("embedding"),
									Alias::new("payload"),
								])
								.from_subquery(
									Query::select()
										.expr(Expr::value(point))
										.expr(Expr::value(collection.as_str()))
										.expr(Expr::value(thread))
										.expr(Expr::value(tenant.as_str()))
										.expr(embedding)
										.expr(Expr::value(payload.clone()))
										.to_owned(),
								)
								.on_conflict(
									OnConflict::column(Alias::new("id")).do_nothing().to_owned(),
								)
								.to_string(PostgresQueryBuilder),
						)
						.execute(&mut **tx)
						.await?;
						// Also check the winner after a concurrent insert; an existing ID must never silently succeed.
						let actual: (String, Value) = native::query_as(
							&Query::select()
								.columns(["collection", "payload"].map(Alias::new))
								.from(Alias::new("semantic_vectors"))
								.and_where(Expr::col(Alias::new("id")).eq(Expr::value(point)))
								.to_string(PostgresQueryBuilder),
						)
						.columns(&["collection", "payload"])
						.fetch_one(&mut **tx)
						.await?;
						if actual.0 != collection || actual.1 != payload {
							return Err(Error::Conflict(
								"concurrent vector identity conflict".into(),
							));
						}
						Ok(())
					})
					.await
				})
			})
			.await
			.map_err(|error| Error::Conflict(error.to_string()))?;
			output.apply_refusal_note();
			output.value
		}
		.await;
		result.map_err(Into::into)
	}
	async fn delete_point(
		&self,
		config: &VectorConfig,
		collection: &str,
		point: Uuid,
	) -> aidash_application::Result<()> {
		provider(config)?;
		let pool = self.pool.clone();
		let collection = collection.to_owned();
		let output = crate::database::provider_io::try_isolated_root_scoped(move |outside| {
			Box::pin(async move {
				pool.scoped_with(outside, &CLEANUP, async |tx| {
					native::query(
						&Query::delete()
							.from_table(Alias::new("semantic_vectors"))
							.and_where(Expr::col(Alias::new("collection")).eq(collection.as_str()))
							.and_where(Expr::col(Alias::new("id")).eq(Expr::value(point)))
							.to_string(PostgresQueryBuilder),
					)
					.execute(&mut **tx)
					.await?;
					Ok(())
				})
				.await
			})
		})
		.await
		.map_err(|error| Error::Conflict(error.to_string()))?;
		output.apply_refusal_note();
		output.value.map_err(Into::into)
	}
	async fn delete_collection(
		&self,
		config: &VectorConfig,
		collection: &str,
	) -> aidash_application::Result<()> {
		provider(config)?;
		let pool = self.pool.clone();
		let collection = collection.to_owned();
		let output = crate::database::provider_io::try_isolated_root_scoped(move |outside| {
			Box::pin(async move {
				pool.scoped_with(outside, &CLEANUP, async |tx| {
					native::query(
						&Query::delete()
							.from_table(Alias::new("semantic_vectors"))
							.and_where(Expr::col(Alias::new("collection")).eq(collection.as_str()))
							.to_string(PostgresQueryBuilder),
					)
					.execute(&mut **tx)
					.await?;
					native::query(
						&Query::delete()
							.from_table(Alias::new("semantic_vector_collections"))
							.and_where(Expr::col(Alias::new("collection")).eq(collection.as_str()))
							.to_string(PostgresQueryBuilder),
					)
					.execute(&mut **tx)
					.await?;
					Ok(())
				})
				.await
			})
		})
		.await
		.map_err(|error| Error::Conflict(error.to_string()))?;
		output.apply_refusal_note();
		output.value.map_err(Into::into)
	}
	async fn query(
		&self,
		outside: &mut aidash_application::OutsideTx,
		config: &VectorConfig,
		collection: &str,
		values: &[f32],
		filter: VectorFilter<'_>,
		limit: usize,
	) -> aidash_application::Result<Vec<Point>> {
		provider(config)?;
		if filter.allowed.is_empty() || limit == 0 {
			return Ok(vec![]);
		}
		// The caller supplies the policy-bounded authorized set. A larger result
		// allowance cannot produce more rows than that set contains.
		let limit = limit.min(filter.allowed.len());
		let distance = SimpleExpr::CustomWithExpr(
			"(? <=> ?)".into(),
			vec![Expr::col(Alias::new("embedding")).into(), vector(values)?],
		);
		// Exact search over the bounded authorized set avoids filtered ANN recall loss.
		let sql = Query::select()
			.column(Alias::new("id"))
			.column(Alias::new("payload"))
			.expr_as(
				SimpleExpr::CustomWithExpr("CAST(1 - ? AS real)".into(), vec![distance.clone()]),
				Alias::new("score"),
			)
			.from(Alias::new("semantic_vectors"))
			.and_where(Expr::col(Alias::new("collection")).eq(collection))
			.and_where(Expr::col(Alias::new("thread_id")).eq(Expr::value(filter.thread)))
			.and_where(Expr::col(Alias::new("tenant")).eq(filter.tenant))
			.and_where(
				Expr::col(Alias::new("id")).is_in(filter.allowed.iter().copied().map(Expr::value)),
			)
			.order_by_expr(distance, Order::Asc)
			.order_by(Alias::new("id"), Order::Asc)
			.limit(limit as u64)
			.to_string(PostgresQueryBuilder);
		let rows = native::query(&sql)
			.fetch_all(self.pool.in_scope_with(
				outside,
				&aidash_application::tenancy::TenancyScope::tenant(filter.tenant)?,
			))
			.await
			.map_err(lookup_failure)?;
		rows.iter()
			.map(|row| {
				Ok(Point {
					id: row.try_get("id")?,
					score: row.try_get("score")?,
					payload: row.try_get("payload")?,
				})
			})
			.collect::<Result<Vec<_>>>()
			.map_err(Into::into)
	}
	async fn present(
		&self,
		outside: &mut aidash_application::OutsideTx,
		config: &VectorConfig,
		collection: &str,
		tenant: &str,
		ids: &[Uuid],
	) -> aidash_application::Result<bool> {
		provider(config)?;
		if ids.is_empty() {
			return Ok(true);
		}
		let count: i64 = native::query_scalar(
			&Query::select()
				.expr(Expr::cust("COUNT(DISTINCT id)"))
				.from(Alias::new("semantic_vectors"))
				.and_where(Expr::col(Alias::new("collection")).eq(collection))
				.and_where(Expr::col(Alias::new("tenant")).eq(tenant))
				.and_where(Expr::col(Alias::new("id")).is_in(ids.iter().copied().map(Expr::value)))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_one(self.pool.in_scope_with(
			outside,
			&aidash_application::tenancy::TenancyScope::tenant(tenant)?,
		))
		.await
		.map_err(lookup_failure)?;
		Ok(count as usize == ids.iter().collect::<std::collections::BTreeSet<_>>().len())
	}
}

#[cfg(test)]
mod database_failure_tests {
	use super::*;
	use crate::database::fixture::PoolFixture as _;

	#[tokio::test]
	async fn pool_timeout_reaches_database_unavailable_recovery() {
		let driver = sqlx::postgres::PgPoolOptions::new()
			.acquire_timeout(std::time::Duration::from_millis(100))
			.connect_lazy("postgres://nobody@127.0.0.1:1/nothing")
			.unwrap();
		let pool = crate::database::native::Pool::from(driver);
		let scope = aidash_application::tenancy::TenancyScope::Deployment(
			aidash_application::tenancy::DeploymentScopeReason::SemanticMaintenance,
		);
		let failure = lookup_failure(pool.begin(&scope).await.err().unwrap());
		assert!(matches!(
			failure,
			aidash_application::Error::TemporaryDatabase(_)
		));
		let native = Error::from(failure);
		assert!(matches!(
			crate::apps::execution::repositories::worker::classify_failure(&native),
			aidash_application::recovery::ExecutionFailure::DatabaseUnavailable
		));
	}
}
