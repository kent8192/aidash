//! Build replacement vectors under each source's saved authority. Publish a
//! Tenant's new Thread generations and active model in one transaction.
use super::{
	indexing::{SwitchSource, reembed},
	mutations, paid,
	postgres_vector::vector,
};
use crate::{
	Error, Result,
	apps::{
		identity::repositories::embedding_settings::{self, SwitchClaim},
		knowledge::{
			models::{SemanticCollection, SemanticHistory, SemanticIndexe, SemanticPoint},
			serializers::contracts::Index,
		},
		workspaces::models::Thread,
	},
	database::native::{self, Transaction},
	store::Store,
};
use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
use aidash_domain::semantic::indexing::{EntryState, IndexingSpec, SwitchReadiness};
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::query::{
	Alias, ColumnRef, Expr, ExprTrait, Order, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use serde_json::json;
use std::time::{Duration, Instant};
use uuid::Uuid;

pub(crate) async fn sweep(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
) -> Result<()> {
	let scope = TenancyScope::Deployment(DeploymentScopeReason::SemanticMaintenance);
	let sql = Query::select()
		.columns(["tenant", "revision"].map(Alias::new))
		.from(Alias::new("tenant_embedding_settings"))
		.and_where(Expr::col("pending").is_not_null())
		.and_where(Expr::col("next_attempt").lte(Expr::cust("clock_timestamp()")))
		.order_by(Alias::new("next_attempt"), Order::Asc)
		.order_by(Alias::new("tenant"), Order::Asc)
		.limit(8)
		.to_string(PostgresQueryBuilder);
	let tenants: Vec<(String, i64)> = native::query_as(&sql)
		.columns(&["tenant", "revision"])
		.fetch_all(store.pool.in_scope_with(outside, &scope))
		.await?;
	// Claim inside each slot on its own isolated task so concurrent Tenants
	// never share an OutsideTx root or hold up local activations behind a slow reply.
	let _ = crate::database::provider_io::map_isolated_roots(tenants, 2, |(tenant, revision)| {
		let store = store.clone();
		move |outside| {
			Box::pin(async move {
				if let Err(error) = rebuild_with_outside(&store, outside, &tenant, revision).await {
					tracing::warn!(%tenant, revision, %error, "tenant re-embedding is pending");
				}
			})
		}
	})
	.await;
	Ok(())
}

#[cfg(test)]
fn rebuild<'a>(
	store: &'a Store,
	tenant: &'a str,
	revision: i64,
) -> futures_util::future::BoxFuture<'a, Result<()>> {
	Box::pin(async move {
		if let Some(build) = prepare(store, tenant, revision).await? {
			crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
				async move |outside| build.activate(outside, store).await,
			))
			.await?;
		}
		Ok(())
	})
}

async fn rebuild_with_outside(
	store: &Store,
	outside: &mut aidash_application::OutsideTx,
	tenant: &str,
	revision: i64,
) -> Result<()> {
	if let Some(build) = prepare_with_outside(store, outside, tenant, revision).await? {
		build.activate(outside, store).await?;
	}
	Ok(())
}

struct PreparedSwitch {
	claim: SwitchClaim,
	generations: Vec<Generation>,
}

impl PreparedSwitch {
	async fn activate(
		self,
		outside: &mut aidash_application::OutsideTx,
		store: &Store,
	) -> Result<()> {
		let scope = TenancyScope::tenant(&self.claim.tenant)?;
		let checks =
			crate::authorization::identity::OriginChecks::credentials(outside, &store.pool, &scope)
				.await?;
		store
			.pool
			.scoped_with(outside, &scope, async |tx| {
				tx.origins = checks;
				Box::pin(activate(store, tx, &self.claim, self.generations)).await
			})
			.await
	}
}

#[cfg(test)]
async fn prepare(store: &Store, tenant: &str, revision: i64) -> Result<Option<PreparedSwitch>> {
	crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async |outside| prepare_with_outside(store, outside, tenant, revision).await,
	))
	.await
}

async fn prepare_with_outside(
	store: &Store,
	outside: &mut aidash_application::OutsideTx,
	tenant: &str,
	revision: i64,
) -> Result<Option<PreparedSwitch>> {
	let scope = TenancyScope::tenant(tenant)?;
	// This commit must survive every later error, including an unavailable
	// registry, a blocked build and cancellation while awaiting a provider.
	let Some(mut claim) = store
		.pool
		.atomic_with(outside, &scope, async |tx| {
			embedding_settings::claim(tx, tenant, revision).await
		})
		.await?
	else {
		return Ok(None);
	};
	let mut renewed = Instant::now();
	let Some((embedding, indexes)) = store
		.pool
		.atomic_with(outside, &scope, async |tx| {
			claim.require(tx, false).await?;
			if !ready(tx, &claim).await? {
				return Ok(None);
			}
			let embedding = embedding_settings::embedding_config(tx, tenant, &claim.target).await?;
			Ok(Some((embedding, tenant_indexes(tx, tenant).await?)))
		})
		.await?
	else {
		return Ok(None);
	};

	let mut prepared = Vec::with_capacity(indexes.len());
	for index in indexes {
		let mut spec: IndexingSpec = serde_json::from_value(index.spec.clone())?;
		spec.embedding = embedding.clone();
		mutations::validate_index(store, &spec)?;
		let entries = store
			.pool
			.atomic_with(outside, &scope, async |tx| sources(tx, &index, false).await)
			.await?;
		let mut points = Vec::with_capacity(entries.len());
		for source in entries {
			// Local time decides only when to ask. The database decides
			// whether this worker can still extend its five-minute lease.
			if renewed.elapsed() >= Duration::from_secs(60) {
				claim = store
					.pool
					.atomic_with(outside, &scope, async |tx| claim.renew(tx).await)
					.await?;
				renewed = Instant::now();
			}
			let digest = if needs_vector(&spec, &source)? {
				Some(Box::pin(reembed(store, outside, &claim, &source, &spec)).await?)
			} else {
				None
			};
			points.push(Point {
				source,
				id: Uuid::new_v4(),
				digest,
			});
		}
		let revision = index
			.revision
			.checked_add(1)
			.ok_or_else(|| Error::Conflict("Thread index revision exhausted".into()))?;
		prepared.push(Generation {
			index,
			spec,
			collection: format!("aidash_{}", Uuid::new_v4().simple()),
			revision,
			points,
		});
	}
	Ok(Some(PreparedSwitch {
		claim,
		generations: prepared,
	}))
}

async fn ready(tx: &mut dyn TransactionExecutor, claim: &SwitchClaim) -> Result<bool> {
	let blocked = paid::blocked(tx, &claim.tenant, paid::Build::Switch(claim.revision)).await?;
	let drives_ready = !blocked
		&& embedding_settings::drive_reembedding_ready(tx, &claim.tenant, &claim.target).await?;
	Ok(SwitchReadiness::observe(blocked, drives_ready) == SwitchReadiness::Ready)
}

fn needs_vector(spec: &IndexingSpec, source: &SwitchSource) -> Result<bool> {
	if !spec.enabled || EntryState::parse(&source.entry.state)? != EntryState::Ready {
		return Ok(false);
	}
	let input: aidash_domain::semantic::Source =
		serde_json::from_value(source.entry.source.clone())?;
	Ok(!input.is_image()
		|| spec
			.embedding
			.inputs
			.contains(&aidash_domain::semantic::EmbeddingInputKind::Image))
}

async fn tenant_indexes(tx: &mut dyn TransactionExecutor, tenant: &str) -> Result<Vec<Index>> {
	let sql = Query::select()
		.column(ColumnRef::Asterisk)
		.from(Alias::new("semantic_indexes"))
		.and_where(Expr::col("tenant").eq(tenant))
		.and_where(embedding_settings::live_thread("semantic_indexes"))
		.order_by(Alias::new("thread_id"), Order::Asc)
		.to_string(PostgresQueryBuilder);
	native::query_as(&sql).fetch_all(tx).await
}

struct Point {
	source: SwitchSource,
	id: Uuid,
	digest: Option<String>,
}

struct Generation {
	index: Index,
	spec: IndexingSpec,
	collection: String,
	revision: i64,
	points: Vec<Point>,
}

async fn sources(
	tx: &mut dyn TransactionExecutor,
	index: &Index,
	lock: bool,
) -> Result<Vec<SwitchSource>> {
	let mut query = Query::select();
	query
		.column(ColumnRef::Asterisk)
		.from(Alias::new("semantic_entries"))
		.and_where(Expr::col("tenant").eq(index.tenant.as_str()))
		.and_where(Expr::col("thread_id").eq(Expr::value(index.thread_id)))
		.and_where(Expr::col("deleted").eq(false))
		.order_by(Alias::new("id"), Order::Asc);
	if lock {
		crate::database::lock_order::queries::query_all_as(
			tx,
			crate::database::lock_order::LockResource::SemanticEntries,
			vec![crate::database::lock_order::LockKey::All],
			crate::database::lock_order::LockMode::Update,
			Some(crate::database::lock_order::NonBlocking::Nowait),
			query,
			Some("id"),
		)
		.await
	} else {
		native::query_as(&query.to_string(PostgresQueryBuilder))
			.fetch_all(tx)
			.await
	}
}

/// Use the authority transaction itself for publication. Never keep a second
/// connection per source, and never invoke a provider in this transaction.
async fn activate(
	store: &Store,
	tx: &mut Transaction,
	claim: &SwitchClaim,
	prepared: Vec<Generation>,
) -> Result<()> {
	let tenant = claim.tenant.as_str();
	crate::database::authority_change::limit_locks(&mut **tx, Duration::from_secs(1)).await?;
	claim.require(&mut **tx, false).await?;
	// Retain current policy, credential and content locks before acquiring
	// business locks. A denial or an unconfirmed source aborts the switch.
	for plan in &prepared {
		for point in &plan.points {
			if let Some(digest) = &point.digest {
				Box::pin(point.source.recheck(store, tx, tenant, digest)).await?;
			}
		}
	}
	// Populate private collections from exact receipts before serializing
	// publication with other Tenant work. Rollback removes them on any race.
	for plan in &prepared {
		write_vectors(&mut **tx, claim, plan).await?;
	}
	// Tenant-based configuration can hold a Tenant key share before
	// locking a Thread. Take Threads in order, then try the Tenant upgrade
	// without waiting. Readers of the index can also need Tenant FK locks.
	for plan in &prepared {
		Thread::lock_existing(&mut **tx, plan.index.thread_id).await?;
	}
	embedding_settings::try_lock_switch(&mut **tx, tenant).await?;
	claim.require(&mut **tx, true).await?;
	let embedding = embedding_settings::embedding_config(&mut **tx, tenant, &claim.target).await?;
	let indexes = tenant_indexes(&mut **tx, tenant).await?;
	if indexes.len() != prepared.len() {
		return Err(Error::Conflict(
			"Tenant indexes changed during re-embedding".into(),
		));
	}
	for (current, plan) in indexes.iter().zip(&prepared) {
		if current.thread_id != plan.index.thread_id
			|| current.revision != plan.index.revision
			|| current.collection != plan.index.collection
			|| current.spec != plan.index.spec
			|| plan.spec.embedding != embedding
		{
			return Err(Error::Conflict(
				"Thread index changed during re-embedding".into(),
			));
		}
	}

	// Both personal Drive publication and switch staging must be fenced
	// before this last readiness check. Acquire DriveIndexBuilds before
	// locking SemanticIndexes and SemanticEntries to preserve lock order.
	if paid::blocked(&mut **tx, tenant, paid::Build::Switch(claim.revision)).await?
		|| !crate::apps::drives::index::publish_reembedding(
			&mut **tx,
			tenant,
			&claim.target,
			claim.revision,
		)
		.await?
	{
		return Err(Error::Conflict("Tenant replacement is incomplete".into()));
	}
	for plan in &prepared {
		lock_generation(&mut **tx, plan).await?;
	}
	for plan in prepared {
		publish(&mut **tx, plan).await?;
	}
	claim.activate(&mut **tx).await
}

async fn lock_generation(tx: &mut dyn TransactionExecutor, plan: &Generation) -> Result<()> {
	let thread = plan.index.thread_id;
	let mut query = Query::select();
	query
		.column(Alias::new("thread_id"))
		.from(Alias::new("semantic_indexes"))
		.and_where(Expr::col("tenant").eq(plan.index.tenant.as_str()))
		.and_where(Expr::col("thread_id").eq(Expr::value(thread)))
		.and_where(Expr::col("revision").eq(plan.index.revision))
		.and_where(Expr::col("collection").eq(plan.index.collection.as_str()));
	crate::database::lock_order::query_one(
		tx,
		crate::database::lock_order::LockResource::SemanticIndexes,
		vec![crate::database::lock_order::LockKey::Uuid(thread)],
		crate::database::lock_order::LockMode::Update,
		Some(crate::database::lock_order::NonBlocking::Nowait),
		query,
	)
	.await?;
	let entries = sources(tx, &plan.index, true).await?;
	if entries.len() != plan.points.len() {
		return Err(Error::Conflict("Thread source set changed".into()));
	}
	for (current, point) in entries.iter().zip(&plan.points) {
		if !current.matches(&point.source)
			|| current.entry.index_revision != plan.index.revision
			|| needs_vector(&plan.spec, current)? != point.digest.is_some()
		{
			return Err(Error::Conflict(
				"Thread sources changed during re-embedding".into(),
			));
		}
	}
	Ok(())
}

async fn write_vectors(
	tx: &mut dyn TransactionExecutor,
	claim: &SwitchClaim,
	plan: &Generation,
) -> Result<()> {
	let thread = plan.index.thread_id;
	let sql = Query::insert()
		.into_table(Alias::new("semantic_vector_collections"))
		.columns(["collection", "dimensions"].map(Alias::new))
		.values_panic([
			Expr::value(&plan.collection),
			Expr::value(plan.spec.embedding.dimensions as i32),
		])
		.to_string(PostgresQueryBuilder);
	native::query(&sql).execute(&mut *tx).await?;
	for point in &plan.points {
		let Some(digest) = &point.digest else {
			continue;
		};
		let entry = &point.source.entry;
		let portion = paid::Portion::thread(&claim.key(), entry, digest);
		let data = paid::receipt(tx, &claim.tenant, &portion).await?;
		if data.len() != plan.spec.embedding.dimensions {
			return Err(Error::Invalid(
				"replacement embedding dimension mismatch".into(),
			));
		}
		let payload = json!({
			"entry_id": entry.id, "revision": entry.revision,
			"index_revision": plan.revision, "thread_id": thread, "tenant": claim.tenant,
		});
		let sql = Query::insert()
			.into_table(Alias::new("semantic_vectors"))
			.columns(
				[
					"id",
					"collection",
					"thread_id",
					"tenant",
					"embedding",
					"payload",
				]
				.map(Alias::new),
			)
			.from_subquery(
				Query::select()
					.expr(Expr::value(point.id))
					.expr(Expr::value(&plan.collection))
					.expr(Expr::value(thread))
					.expr(Expr::value(&claim.tenant))
					.expr(vector(&data)?)
					.expr(Expr::value(payload))
					.to_owned(),
			)
			.to_string(PostgresQueryBuilder);
		native::query(&sql).execute(&mut *tx).await?;
	}
	Ok(())
}

async fn publish(tx: &mut dyn TransactionExecutor, plan: Generation) -> Result<()> {
	let thread = plan.index.thread_id;
	SemanticCollection::retire_thread(tx, thread).await?;
	SemanticIndexe::replace_generation(
		tx,
		thread,
		&plan.index.tenant,
		plan.revision,
		serde_json::to_value(&plan.spec)?,
		&plan.collection,
	)
	.await?;
	SemanticCollection::record_generation(
		tx,
		&plan.collection,
		thread,
		serde_json::to_value(&plan.spec.vector)?,
	)
	.await?;
	for Point { source, id, digest } in plan.points {
		let mut entry = source.entry;
		entry.point_id = id;
		let state = EntryState::reembedded(digest.is_some());
		let sql = Query::update()
			.table(Alias::new("semantic_entries"))
			.value_expr(Alias::new("point_id"), Expr::value(id))
			.value_expr(Alias::new("index_revision"), Expr::value(plan.revision))
			.value_expr(Alias::new("state"), Expr::value(state.as_str()))
			.value_expr(Alias::new("attempts"), Expr::value(0))
			.value_expr(Alias::new("next_attempt"), Expr::cust("clock_timestamp()"))
			.value_expr(Alias::new("updated_at"), Expr::cust("clock_timestamp()"))
			.value_expr(Alias::new("last_error"), Expr::null())
			.and_where(Expr::col("id").eq(Expr::value(entry.id)))
			.to_string(PostgresQueryBuilder);
		native::query(&sql).execute(&mut *tx).await?;
		SemanticPoint::schedule(tx, &entry, &plan.collection).await?;
		if let Some(digest) = digest {
			let sql = Query::update()
				.table(Alias::new("semantic_points"))
				.value_expr(Alias::new("content_digest"), Expr::value(digest))
				.and_where(Expr::col("id").eq(Expr::value(id)))
				.to_string(PostgresQueryBuilder);
			native::query(&sql).execute(&mut *tx).await?;
		}
	}
	SemanticHistory::append(
		tx,
		thread,
		None,
		plan.revision,
		"CONFIGURED",
		"Tenant embedding switched",
	)
	.await
}

#[cfg(test)]
mod tests;
