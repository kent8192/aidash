//! Original skip-locked selections, authority fences, and cleanup transactions.
use crate::apps::knowledge::{
	models::{SemanticCollection, SemanticPoint},
	services::core::{
		EmbeddingConfig, Entry, Source,
		service::{self, Lease},
	},
};
use crate::{
	Error, apps::workspaces::repositories::attachment_bytes, database::visibility::VisibilityEpoch,
	store::Store,
};
use crate::{
	apps::identity::repositories::embedding_settings::SwitchClaim,
	authorization::{access::Access, identity::SubjectIdentity},
	database::native::{self, Transaction},
};
use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
use aidash_application::{Result, ports::semantic::*};
use aidash_domain::semantic::indexing::{IndexingEntry, IndexingPlan, IndexingSpec};
use async_trait::async_trait;
use reinhardt::query::{
	Alias, ColumnRef, Expr, ExprTrait as _, Order, PostgresQueryBuilder, Query,
	QueryStatementBuilder as _, SimpleExpr,
};
use serde_json::Value;
use uuid::Uuid;

#[cfg(test)]
mod origin_tests;

/// Finding the entries that are due for indexing reads every Tenant's entries.
const INDEXING: TenancyScope = TenancyScope::Deployment(DeploymentScopeReason::SemanticIndexing);
/// Revoking entries and cleaning up retired points writes every Tenant's rows.
const MAINTENANCE: TenancyScope =
	TenancyScope::Deployment(DeploymentScopeReason::SemanticMaintenance);

pub(crate) struct NativeIndexing {
	pub store: Store,
}
struct Visibility {
	_visibility: VisibilityEpoch,
}
#[async_trait]
impl SemanticVisibility for Visibility {}
struct Session<'a, 'scope> {
	replacement: Option<super::paid::Replacement>,
	store: Store,
	lease: &'a mut Lease<'scope>,
	entry: Option<Entry>,
}
struct Cleanup<'a> {
	transaction: &'a mut Transaction,
}

/// A Built-in Memory Unit's embedding with its memory role. The memory
/// model operation reserves and settles itself; the call holds no lease
/// (ADR 0224).
struct UnitEmbedding {
	store: Store,
	replacement: Option<super::paid::Replacement>,
	entry: Uuid,
	models: crate::semantic::services::memory_models::PreparedModels,
	role: aidash_domain::registry::EntityRef,
	text: String,
	allowance: aidash_application::ports::memory::Allowance,
}
#[async_trait]
impl embedding::PendingEmbedding for UnitEmbedding {
	async fn embed(
		self: Box<Self>,
		outside: &mut aidash_application::OutsideTx,
	) -> Result<Vec<f32>> {
		crate::database::held::check_released("embedding");
		let Self {
			store,
			replacement,
			entry,
			models,
			role,
			text,
			allowance,
		} = *self;
		let mut models = models.resolve_origins(outside).await?;
		models.embedding_origin = Some(crate::generation::embedding::Origin::Index(entry));
		// A switch replays a saved vector without asking the models, so refuse
		// a revoked origin before it can replay one or record an attempt.
		if replacement.is_some() {
			models.require_origins(outside, None).await?;
		}
		super::paid::run_index(&store, replacement, |dispatch| async move {
			models.embedding_dispatch = dispatch;
			let produced = models.embed(outside, &role, &text, allowance).await?;
			Ok(produced.output)
		})
		.await
	}
}

/// A Unit embedded with its Thread's index embedding. The Tenant's budget
/// admits it before the call reserves anything; the unpriced call is recorded
/// after it, independently of vector publication.
struct ChargedEmbedding {
	store: Store,
	tenant: String,
	thread: Uuid,
	call: service::EmbeddingCall,
	/// A switch files the unpriced call itself before dispatch.
	switching: bool,
}
#[async_trait]
impl embedding::PendingEmbedding for ChargedEmbedding {
	async fn embed(
		self: Box<Self>,
		outside: &mut aidash_application::OutsideTx,
	) -> Result<Vec<f32>> {
		use crate::apps::identity::repositories::budgets;
		let Self {
			store,
			tenant,
			thread,
			call,
			switching,
		} = *self;
		let scope = TenancyScope::tenant(&tenant)?;
		let charge = store
			.control_pool
			.atomic_with(outside, &scope, async |tx| {
				let charge = budgets::thread_charge(tx, &tenant, thread).await?;
				let (gate, _) = budgets::gate_for(tx, &charge, chrono::Utc::now()).await?;
				budgets::admit(gate)?;
				Ok(charge)
			})
			.await?;
		let vector = embedding::PendingEmbedding::embed(Box::new(call), outside).await?;
		if !switching {
			store
				.control_pool
				.atomic_with(outside, &scope, async |tx| {
					budgets::record_charge(tx, &charge, None, chrono::Utc::now()).await
				})
				.await?;
		}
		Ok(vector)
	}
}

fn snapshot(entry: &Entry) -> IndexingEntry {
	IndexingEntry {
		id: entry.id,
		thread_id: entry.thread_id,
		source: entry.source.clone(),
		revision: entry.revision,
		point_id: entry.point_id,
		state: entry.state.clone(),
		attempts: entry.attempts,
	}
}
#[async_trait]
impl SemanticIndexingRepository for NativeIndexing {
	async fn maintenance(&self, outside: &mut aidash_application::OutsideTx) -> Result<()> {
		super::receiver_caches::sweep(&self.store).await?;
		if let Some(directory) = std::env::var_os("AIDASH_MEMORY_RECOVERY_DIR")
			&& let Err(error) = crate::semantic::services::memory_recovery::prune_expired(
				outside,
				&self.store,
				std::path::Path::new(&directory),
			)
			.await
		{
			outside.continue_after(error)?;
			// Remote body expiry has an independent Job. A missing local disk
			// must not prevent unrelated semantic cleanup in this sweep.
			tracing::warn!("local memory archive pruning unavailable");
		}
		super::retention::sweep(outside, &self.store).await?;
		super::purge::sweep(outside, &self.store).await?;
		super::engine_jobs::sweep(outside, &self.store).await?;
		super::memory_decay::sweep(outside, &self.store).await?;
		Ok(())
	}
	async fn begin_visibility(&self) -> Result<Box<dyn SemanticVisibility>> {
		Ok(Box::new(Visibility {
			_visibility: VisibilityEpoch::begin_for(&self.store, "indexing").await?,
		}))
	}
	async fn due(&self) -> Result<Vec<Uuid>> {
		let store = &self.store;
		let ids: Vec<Uuid> = crate::database::native::query_scalar(
			&Query::select()
				.expr(SimpleExpr::from(Expr::col(Alias::new("id"))))
				.from(Alias::new("semantic_entries"))
				.and_where(Expr::cust(
					"NOT deleted AND state <> 'UNSUPPORTED' AND COALESCE(last_error, '') <> 'awaiting_owner_run' AND next_attempt <= CLOCK_TIMESTAMP()",
				))
				.order_by_expr(
					SimpleExpr::from(Expr::col(Alias::new("next_attempt"))),
					Order::Asc,
				)
				.order_by_expr(SimpleExpr::from(Expr::col(Alias::new("id"))), Order::Asc)
				.limit(32)
				.to_string(PostgresQueryBuilder),
		)
		.scalar_all(store.pool.in_scope(&INDEXING))
		.await?;
		Ok(ids)
	}
	async fn initial(&self, id: Uuid) -> Result<Option<(Uuid, Value)>> {
		let store = &self.store;
		Ok(crate::database::native::query_as::<(Uuid, Value)>(
			&Query::select()
				.expr(SimpleExpr::from(Expr::col(Alias::new("thread_id"))))
				.expr(SimpleExpr::from(Expr::col(Alias::new("authority"))))
				.from(Alias::new("semantic_entries"))
				.and_where(Expr::cust("id = $1 AND NOT deleted"))
				.to_string(PostgresQueryBuilder),
		)
		.columns(&["thread_id", "authority"])
		.bind(id)
		.fetch_optional(store.pool.in_scope(&INDEXING))
		.await?)
	}
	fn with_restore<'o>(
		&'o self,
		outside: &'o mut aidash_application::OutsideTx,
		thread: Uuid,
		authority: &'o Value,
		work: Box<
			dyn for<'s> FnOnce(
					&'s mut dyn SemanticIndexingSession,
					aidash_application::outside_tx::Within<'s, 'o>,
				) -> futures_util::future::BoxFuture<'s, Result<()>>
				+ Send
				+ 'o,
		>,
	) -> futures_util::future::BoxFuture<'o, Result<()>> {
		let store = self.store.clone();
		Box::pin(async move {
			Lease::scoped_restore_boxed(
				outside,
				&self.store,
				authority.clone(),
				thread,
				false,
				move |lease, _within| {
					Box::pin(async move {
						let mut session = Session {
							replacement: None,
							store,
							lease,
							entry: None,
						};
						work(&mut session, std::marker::PhantomData)
							.await
							.map_err(crate::Error::from)
					})
				},
			)
			.await
			.map_err(Into::into)
		})
	}
	async fn revoke(
		&self,
		outside: &mut aidash_application::OutsideTx,
		thread: Uuid,
		id: Uuid,
		authority: &Value,
	) -> Result<()> {
		let store = &self.store;
		store
			.pool
			.scoped_with(outside, &MAINTENANCE, async |tx| {
				service::index(tx, thread, false).await?;
				let entry: Option<Entry> = {
					let query_bind_1 = id;
					let query_bind_2 = authority;
					crate::database::native::query_as(
						&Query::update()
							.table(Alias::new("semantic_entries"))
							.value_expr(Alias::new("state"), Expr::cust("'REVOKED'"))
							.value_expr(
								Alias::new("last_error"),
								Expr::cust("'indexing credential or policy revoked'"),
							)
							.value_expr(
								Alias::new("next_attempt"),
								Expr::cust("CLOCK_TIMESTAMP() + INTERVAL '30 SECONDS'"),
							)
							.and_where(SimpleExpr::CustomWithExpr(
								"(id = ? AND authority = ? AND NOT deleted)".to_owned(),
								vec![
									Expr::value(query_bind_1.to_owned()).into(),
									Expr::value(query_bind_2.to_owned()).into(),
								],
							))
							.returning_all()
							.to_string(PostgresQueryBuilder),
					)
					.fetch_optional(&mut **tx)
					.await?
				};
				if let Some(entry) = entry {
					{
						let query_bind_1 = id;
						crate::database::native::query(
							&Query::update()
								.table(Alias::new("semantic_points"))
								.value_expr(Alias::new("retired"), Expr::cust("TRUE"))
								.value_expr(
									Alias::new("next_attempt"),
									Expr::cust("CLOCK_TIMESTAMP()"),
								)
								.and_where(SimpleExpr::CustomWithExpr(
									"(entry_id = ? AND NOT retired)".to_owned(),
									vec![Expr::value(query_bind_1.to_owned()).into()],
								))
								.to_string(PostgresQueryBuilder),
						)
						.execute(&mut **tx)
						.await?
					};
					service::history(
						tx,
						thread,
						Some(id),
						entry.revision,
						"REVOKED",
						"indexing authority unavailable",
					)
					.await?;
				}
				Ok(())
			})
			.await
			.map_err(Into::into)
	}
	async fn read_image(
		&self,
		outside: &mut aidash_application::OutsideTx,
		image: &PlannedImage,
	) -> Result<Vec<u8>> {
		attachment_bytes::read_image(&self.store, outside, image).await
	}
	async fn cleanup_due(&self) -> Result<CleanupBatch> {
		self.store
			.pool
			.scoped(&MAINTENANCE, async |tx| {
				Ok(CleanupBatch {
					points: SemanticPoint::cleanup_due(&mut **tx).await?,
					collections: SemanticCollection::cleanup_due(&mut **tx).await?,
				})
			})
			.await
			.map_err(Into::into)
	}
	fn with_cleanup<'o>(
		&'o self,
		outside: &'o mut aidash_application::OutsideTx,
		work: Box<
			dyn for<'s> FnOnce(
					&'s mut dyn SemanticCleanupSession,
					aidash_application::outside_tx::Within<'s, 'o>,
				) -> futures_util::future::BoxFuture<'s, Result<()>>
				+ Send
				+ 'o,
		>,
	) -> futures_util::future::BoxFuture<'o, Result<()>> {
		Box::pin(async move {
			self.store
				.pool
				.scoped_boxed(outside, &MAINTENANCE, move |transaction, _within| {
					Box::pin(async move {
						let mut session = Cleanup { transaction };
						work(&mut session, std::marker::PhantomData)
							.await
							.map_err(crate::Error::from)
					})
				})
				.await
				.map_err(Into::into)
		})
	}
}
#[async_trait]
impl SemanticIndexingSession for Session<'_, '_> {
	fn durable(&mut self) {
		self.lease.durable();
	}
	async fn thread_write(&mut self, thread: Uuid) -> Result<()> {
		self.lease
			.thread(thread, "semantic.write")
			.await
			.map_err(Into::into)
	}
	async fn plan(&mut self, thread: Uuid) -> Result<IndexingPlan> {
		// Fence maintenance before source/settings reads: its thread writer
		// would otherwise block the independent reservation's foreign-key lock
		// while waiting for those reads to finish.
		super::native_memory::lock_thread(&mut *self.lease, thread, false).await?;
		let index = service::index(self.lease.tx(), thread, false).await?;
		Ok(IndexingPlan {
			collection: index.collection,
			tenant: index.tenant,
			revision: index.revision,
			spec: index.spec,
		})
	}
	async fn lock_entry(&mut self, id: Uuid) -> Result<Option<IndexingEntry>> {
		let lease = &mut *self.lease;
		let mut query = Query::select();
		query
			.expr(SimpleExpr::from(Expr::col(ColumnRef::Asterisk)))
					.from(Alias::new("semantic_entries"))
					// Repeat `due`'s eligibility under the row lock: a rebuild
					// may exclude a queued image after it was selected.
					.and_where(SimpleExpr::CustomWithExpr(
						"(id = ? AND NOT deleted AND state <> 'UNSUPPORTED' AND COALESCE(last_error, '') <> 'awaiting_owner_run' AND next_attempt <= CLOCK_TIMESTAMP())".to_owned(),
						vec![Expr::value(id).into()],
					))
					;
		let entry: Option<Entry> = crate::database::lock_order::queries::query_optional_as(
			lease.tx().as_mut(),
			crate::database::lock_order::LockResource::SemanticEntries,
			vec![crate::database::lock_order::LockKey::Uuid(id)],
			crate::database::lock_order::LockMode::Update,
			Some(crate::database::lock_order::NonBlocking::SkipLocked),
			query,
		)
		.await?;
		let output = entry.as_ref().map(snapshot);
		self.entry = entry;
		Ok(output)
	}
	async fn authority(&mut self, id: Uuid) -> Result<Value> {
		let lease = &mut *self.lease;
		Ok({
			let query_bind_1 = id;
			crate::database::native::query_scalar(
				&Query::select()
					.expr(SimpleExpr::from(Expr::col(Alias::new("authority"))))
					.from(Alias::new("semantic_entries"))
					.and_where(SimpleExpr::CustomWithExpr(
						"(id = ?)".to_owned(),
						vec![Expr::value(query_bind_1.to_owned()).into()],
					))
					.to_string(PostgresQueryBuilder),
			)
			.scalar_one(&mut **lease.tx())
			.await?
		})
	}
	async fn permits(&mut self, action: &str) -> Result<bool> {
		let entry = self
			.entry
			.as_ref()
			.ok_or_else(|| Error::Conflict("indexing entry was not locked".into()))?;
		self.lease.permits(entry, action).await.map_err(Into::into)
	}
	async fn source(&mut self, thread: Uuid, source: &Source) -> Result<Option<String>> {
		self.lease.source(thread, source).await.map_err(Into::into)
	}
	async fn image(
		&mut self,
		thread: Uuid,
		source: &Source,
		max_bytes: usize,
	) -> Result<Option<IndexImageRead>> {
		if !matches!(source, Source::AttachmentImage { .. }) {
			return Ok(None);
		}
		super::attachment_images::plan(&mut *self.lease, thread, source, max_bytes)
			.await
			.map_err(Into::into)
	}
	async fn prepare_embed_image(
		&mut self,
		thread: Uuid,
		config: &EmbeddingConfig,
		image: &IndexImage,
		entry: Uuid,
	) -> Result<Box<dyn embedding::PendingEmbedding>> {
		let call = service::prepare_embedding_input(
			&self.store,
			&mut *self.lease,
			thread,
			config,
			image.input(),
			crate::generation::embedding::Origin::Index(entry),
			self.replacement.take(),
		)
		.await?;
		Ok(Box::new(call))
	}
	async fn unsupported(
		&mut self,
		id: Uuid,
		reason: aidash_domain::semantic::indexing::UnsupportedReason,
	) -> Result<()> {
		let statement = Query::update()
			.table(Alias::new("semantic_entries"))
			.value(Alias::new("state"), "UNSUPPORTED")
			.value(Alias::new("last_error"), reason.as_str())
			.value_expr(Alias::new("updated_at"), Expr::cust("CLOCK_TIMESTAMP()"))
			.and_where(Expr::col(Alias::new("id")).eq(Expr::value(id)))
			.to_string(PostgresQueryBuilder);
		crate::database::native::query(&statement)
			.execute(&mut **self.lease.tx())
			.await?;
		Ok(())
	}
	async fn set_revoked(&mut self, id: Uuid, reason: &str) -> Result<()> {
		let lease = &mut *self.lease;
		{
			let query_bind_1 = id;
			let query_bind_2 = reason;
			crate::database::native::query(
				&Query::update()
					.table(Alias::new("semantic_entries"))
					.value_expr(Alias::new("state"), Expr::cust("'REVOKED'"))
					.value_expr(
						Alias::new("last_error"),
						SimpleExpr::CustomWithExpr(
							"(?)".to_owned(),
							vec![Expr::value(query_bind_2.to_owned()).into()],
						),
					)
					.value_expr(
						Alias::new("next_attempt"),
						Expr::cust("CLOCK_TIMESTAMP() + INTERVAL '30 SECONDS'"),
					)
					.and_where(SimpleExpr::CustomWithExpr(
						"(id = ?)".to_owned(),
						vec![Expr::value(query_bind_1.to_owned()).into()],
					))
					.to_string(PostgresQueryBuilder),
			)
			.execute(&mut **lease.tx())
			.await?
		};
		Ok(())
	}
	async fn retire_points(&mut self, id: Uuid) -> Result<()> {
		let lease = &mut *self.lease;
		{
			let query_bind_1 = id;
			crate::database::native::query(
				&Query::update()
					.table(Alias::new("semantic_points"))
					.value_expr(Alias::new("retired"), Expr::cust("TRUE"))
					.value_expr(Alias::new("next_attempt"), Expr::cust("CLOCK_TIMESTAMP()"))
					.and_where(SimpleExpr::CustomWithExpr(
						"(entry_id = ? AND NOT retired)".to_owned(),
						vec![Expr::value(query_bind_1.to_owned()).into()],
					))
					.to_string(PostgresQueryBuilder),
			)
			.execute(&mut **lease.tx())
			.await?
		};
		Ok(())
	}
	async fn defer(&mut self, id: Uuid) -> Result<()> {
		let lease = &mut *self.lease;
		{
			let query_bind_1 = id;
			crate::database::native::query(
				&Query::update()
					.table(Alias::new("semantic_entries"))
					.value_expr(
						Alias::new("next_attempt"),
						Expr::cust("CLOCK_TIMESTAMP() + INTERVAL '30 SECONDS'"),
					)
					.and_where(SimpleExpr::CustomWithExpr(
						"(id = ?)".to_owned(),
						vec![Expr::value(query_bind_1.to_owned()).into()],
					))
					.to_string(PostgresQueryBuilder),
			)
			.execute(&mut **lease.tx())
			.await?
		};
		Ok(())
	}
	async fn record_digest(&mut self, point: Uuid, digest: &str) -> Result<()> {
		let lease = &mut *self.lease;
		let digest = digest.to_owned();
		{
			let query_bind_1 = point;
			let query_bind_2 = digest;
			crate::database::native::query(
				&Query::update()
					.table(Alias::new("semantic_points"))
					.value_expr(
						Alias::new("content_digest"),
						SimpleExpr::CustomWithExpr(
							"(?)".to_owned(),
							vec![Expr::value(query_bind_2.to_owned()).into()],
						),
					)
					.and_where(SimpleExpr::CustomWithExpr(
						"(id = ? AND NOT retired)".to_owned(),
						vec![Expr::value(query_bind_1.to_owned()).into()],
					))
					.to_string(PostgresQueryBuilder),
			)
			.execute(&mut **lease.tx())
			.await?
		};
		Ok(())
	}
	async fn ready(&mut self, id: Uuid) -> Result<()> {
		let lease = &mut *self.lease;
		{
			let query_bind_1 = id;
			crate::database::native::query(
				&Query::update()
					.table(Alias::new("semantic_entries"))
					.value_expr(Alias::new("state"), Expr::cust("'READY'"))
					.value_expr(Alias::new("attempts"), Expr::cust("0"))
					.value_expr(Alias::new("last_error"), Expr::cust("NULL"))
					.value_expr(Alias::new("updated_at"), Expr::cust("CLOCK_TIMESTAMP()"))
					.value_expr(
						Alias::new("next_attempt"),
						Expr::cust("CLOCK_TIMESTAMP() + INTERVAL '30 SECONDS'"),
					)
					.and_where(SimpleExpr::CustomWithExpr(
						"(id = ?)".to_owned(),
						vec![Expr::value(query_bind_1.to_owned()).into()],
					))
					.to_string(PostgresQueryBuilder),
			)
			.execute(&mut **lease.tx())
			.await?
		};
		Ok(())
	}
	async fn failed(&mut self, id: Uuid, attempts: i32, delay: f64) -> Result<()> {
		let lease = &mut *self.lease;
		{
			let query_bind_1 = id;
			let query_bind_2 = attempts;
			let query_bind_3 = delay;
			crate::database::native::query(
				&Query::update()
					.table(Alias::new("semantic_entries"))
					.value_expr(Alias::new("state"), Expr::cust("'ERROR'"))
					.value_expr(
						Alias::new("attempts"),
						SimpleExpr::CustomWithExpr(
							"(?)".to_owned(),
							vec![Expr::value(query_bind_2.to_owned()).into()],
						),
					)
					.value_expr(
						Alias::new("last_error"),
						Expr::cust(
							"'embedding or vector backend unavailable, invalid, or source too large'",
						),
					)
					.value_expr(Alias::new("updated_at"), Expr::cust("CLOCK_TIMESTAMP()"))
					.value_expr(
						Alias::new("next_attempt"),
						SimpleExpr::CustomWithExpr(
							"(CLOCK_TIMESTAMP() + MAKE_INTERVAL(secs => ?))".to_owned(),
							vec![Expr::value(query_bind_3.to_owned()).into()],
						),
					)
					.and_where(SimpleExpr::CustomWithExpr(
						"(id = ?)".to_owned(),
						vec![Expr::value(query_bind_1.to_owned()).into()],
					))
					.to_string(PostgresQueryBuilder),
			)
			.execute(&mut **lease.tx())
			.await?
		};
		Ok(())
	}
	async fn point(&mut self, id: Uuid) -> Result<Option<(Option<String>, bool)>> {
		let lease = &mut *self.lease;
		let entry_point = id;
		Ok({
			let query_bind_1 = entry_point;
			crate::database::native::query_as(
				&Query::select()
					.expr(SimpleExpr::from(Expr::col(Alias::new("content_digest"))))
					.expr(SimpleExpr::from(Expr::col(Alias::new("retired"))))
					.from(Alias::new("semantic_points"))
					.and_where(SimpleExpr::CustomWithExpr(
						"(id = ?)".to_owned(),
						vec![Expr::value(query_bind_1.to_owned()).into()],
					))
					.to_string(PostgresQueryBuilder),
			)
			.columns(&["content_digest", "retired"])
			.fetch_optional(&mut **lease.tx())
			.await?
		})
	}
	async fn rotate(&mut self, id: Uuid, point: Uuid) -> Result<IndexingEntry> {
		let lease = &mut *self.lease;
		let entry: Entry = {
			let query_bind_1 = id;
			let query_bind_2 = point;
			crate::database::native::query_as(
				&Query::update()
					.table(Alias::new("semantic_entries"))
					.value_expr(Alias::new("revision"), Expr::cust("revision + 1"))
					.value_expr(
						Alias::new("point_id"),
						SimpleExpr::CustomWithExpr(
							"(?)".to_owned(),
							vec![Expr::value(query_bind_2.to_owned()).into()],
						),
					)
					.value_expr(Alias::new("state"), Expr::cust("'PENDING'"))
					.value_expr(Alias::new("attempts"), Expr::cust("0"))
					.value_expr(Alias::new("last_error"), Expr::cust("NULL"))
					.and_where(SimpleExpr::CustomWithExpr(
						"(id = ?)".to_owned(),
						vec![Expr::value(query_bind_1.to_owned()).into()],
					))
					.returning_all()
					.to_string(PostgresQueryBuilder),
			)
			.fetch_one(&mut **lease.tx())
			.await?
		};
		let output = snapshot(&entry);
		self.entry = Some(entry);
		Ok(output)
	}
	async fn schedule_point(&mut self, collection: &str) -> Result<()> {
		let entry = self
			.entry
			.as_ref()
			.ok_or_else(|| Error::Conflict("indexing entry was not locked".into()))?;
		service::schedule_point(self.lease.tx(), entry, collection)
			.await
			.map_err(Into::into)
	}
	async fn history(
		&mut self,
		thread: Uuid,
		id: Uuid,
		revision: i64,
		state: &str,
		detail: &str,
	) -> Result<()> {
		service::history(self.lease.tx(), thread, Some(id), revision, state, detail)
			.await
			.map_err(Into::into)
	}
	async fn prepare_embed(
		&mut self,
		thread: Uuid,
		config: &EmbeddingConfig,
		text: &str,
		entry: Uuid,
	) -> Result<Box<dyn embedding::PendingEmbedding>> {
		if let Some(row) = &self.entry
			&& matches!(
				serde_json::from_value::<Source>(row.source.clone())?,
				Source::Unit { .. }
			) {
			use aidash_application::ports::memory::Allowance;
			let provider = serde_json::from_value(row.metadata["provider"].clone())?;
			let bank: aidash_domain::memory::Bank =
				serde_json::from_value(row.metadata["bank"].clone())?;
			let policy =
				crate::semantic::native_memory::policy(&mut *self.lease, &bank.tenant, &provider)
					.await?;
			if policy.thread_index_embedding {
				// Built-in Memory has no embedding role of its own: its Units
				// are embedded like the Thread's other sources, with the
				// index's embedding and ledger, under the projecting subject's
				// saved authority (#1123). Only a Unit still visible at the
				// projected revision is sent; a withdrawn or revoked one was
				// already marked by its projection.
				let origin = super::unit_origins::load(&mut *self.lease, entry)
					.await?
					.ok_or(Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::NotVisible,
					))?;
				let current = super::units::require(&mut *self.lease, entry, false).await?;
				if Some(origin.revision) != row.metadata["unit_revision"].as_i64()
					|| Some(current.revision) != row.metadata["unit_revision"].as_i64()
					|| current.bank != bank
					|| !current.visible()
				{
					return Err(Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::NotVisible,
					)
					.into());
				}
				let switching = self.replacement.is_some();
				let call = service::prepare_embedding_input(
					&self.store,
					&mut *self.lease,
					thread,
					config,
					aidash_domain::semantic::EmbeddingInput::Text(text),
					crate::generation::embedding::Origin::Index(entry),
					self.replacement.take(),
				)
				.await?;
				return Ok(Box::new(ChargedEmbedding {
					store: self.store.clone(),
					tenant: bank.tenant,
					thread,
					call,
					switching,
				}));
			}
			let role = policy
				.embedding
				.as_ref()
				.ok_or(Error::SemanticUnavailable)?;
			let pinned: EmbeddingConfig = serde_json::from_value(
				crate::semantic::native_memory::definition(
					&mut *self.lease,
					&bank.tenant,
					role,
					"embedding",
				)
				.await?
				.config,
			)?;
			if serde_json::to_value(config)? != serde_json::to_value(&pinned)? {
				return Err(Error::Conflict(
					"memory embedding generation requires explicit reindexing".into(),
				)
				.into());
			}
			let key = serde_json::to_string(
				&serde_json::json!({"kind":"memory-index","unit":entry,"unit_revision":row.metadata["unit_revision"],"point":row.point_id,"index_revision":row.index_revision,"provider":provider,"text_digest":aidash_domain::semantic::indexing::content_digest(text)}),
			)?;
			let origin = super::unit_origins::load(&mut *self.lease, entry)
				.await?
				.ok_or(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotVisible,
				))?;
			if Some(origin.revision) != row.metadata["unit_revision"].as_i64() {
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::AuthorityChanged,
				)
				.into());
			}
			let models = crate::semantic::services::memory_models::Models::resolve_index_origin(
				&self.store,
				&mut *self.lease,
				provider,
				bank,
				policy.clone(),
				crate::semantic::native_memory::request_id(entry, &key)?,
				aidash_domain::semantic::indexing::content_digest(&key),
				&origin.runs,
			)
			.await?;
			return Ok(Box::new(UnitEmbedding {
				store: self.store.clone(),
				replacement: self.replacement.take(),
				entry,
				models,
				role: role.clone(),
				text: text.to_owned(),
				allowance: Allowance {
					calls: policy.bounds.max_model_calls,
				},
			}));
		}

		let call = service::prepare_embedding_input(
			&self.store,
			&mut *self.lease,
			thread,
			config,
			aidash_domain::semantic::EmbeddingInput::Text(text),
			crate::generation::embedding::Origin::Index(entry),
			self.replacement.take(),
		)
		.await?;
		Ok(Box::new(call))
	}
	async fn claim(&mut self, id: Uuid, seconds: i64) -> Result<String> {
		let claimed: chrono::DateTime<chrono::Utc> = crate::database::native::query_scalar(
			&Query::update()
				.table(Alias::new("semantic_entries"))
				.value_expr(
					Alias::new("next_attempt"),
					SimpleExpr::CustomWithExpr(
						"CLOCK_TIMESTAMP() + MAKE_INTERVAL(secs => ?)".to_owned(),
						vec![Expr::value(seconds as f64).into()],
					),
				)
				.and_where(Expr::col(Alias::new("id")).eq(Expr::value(id)))
				.returning(["next_attempt"])
				.to_string(PostgresQueryBuilder),
		)
		.scalar_one(&mut **self.lease.tx())
		.await?;
		// The claim is the claimed time in whole microseconds, PostgreSQL's
		// precision, so the comparison below is exact.
		Ok(claimed.timestamp_micros().to_string())
	}
	async fn reclaim(&mut self, id: Uuid, claim: &str) -> Result<Option<IndexingEntry>> {
		let claimed: i64 = claim
			.parse()
			.map_err(|_| Error::Conflict("indexing claim is malformed".into()))?;
		let mut query = Query::select();
		query
			.expr(SimpleExpr::from(Expr::col(ColumnRef::Asterisk)))
				.from(Alias::new("semantic_entries"))
				// `lock_entry`'s eligibility, except that the claim, not the
				// clock, says the entry is still this indexer's.
				.and_where(SimpleExpr::CustomWithExpr(
					"(id = ? AND NOT deleted AND state <> 'UNSUPPORTED' AND COALESCE(last_error, '') <> 'awaiting_owner_run' AND (EXTRACT(EPOCH FROM next_attempt) * 1000000)::bigint = ?)".to_owned(),
					vec![Expr::value(id).into(), Expr::value(claimed).into()],
				))
				;
		let entry: Option<Entry> = crate::database::lock_order::queries::query_optional_as(
			self.lease.tx().as_mut(),
			crate::database::lock_order::LockResource::SemanticEntries,
			vec![crate::database::lock_order::LockKey::Uuid(id)],
			crate::database::lock_order::LockMode::Update,
			None,
			query,
		)
		.await?;
		let output = entry.as_ref().map(snapshot);
		self.entry = entry;
		Ok(output)
	}
}
#[async_trait]
impl SemanticCleanupSession for Cleanup<'_> {
	async fn lock_point(
		&mut self,
		id: Uuid,
	) -> Result<Option<(String, aidash_domain::semantic::VectorConfig)>> {
		SemanticPoint::lock_cleanup(self.transaction.as_mut(), id)
			.await
			.map_err(Into::into)
	}
	async fn lock_collection(
		&mut self,
		collection: &str,
	) -> Result<Option<aidash_domain::semantic::VectorConfig>> {
		SemanticCollection::lock_cleanup(self.transaction.as_mut(), collection)
			.await
			.map_err(Into::into)
	}
	async fn record_point(&mut self, id: Uuid, failure: Option<&str>) -> Result<()> {
		SemanticPoint::record_cleanup(self.transaction.as_mut(), id, failure)
			.await
			.map_err(Into::into)
	}
	async fn record_collection(&mut self, collection: &str, failure: Option<&str>) -> Result<()> {
		SemanticCollection::record_cleanup(self.transaction.as_mut(), collection, failure)
			.await
			.map_err(Into::into)
	}
}

/// The public entry intentionally omits authority. Keep the exact saved
/// identity alongside it across dispatch and the locked publication check.
pub(super) struct SwitchSource {
	pub entry: Entry,
	pub authority: Value,
}

impl native::Decode for SwitchSource {
	fn decode(row: &native::Row, columns: &[&str]) -> crate::Result<Self> {
		Ok(Self {
			entry: <Entry as native::Decode>::decode(row, columns)?,
			authority: row.try_get("authority")?,
		})
	}
}

impl SwitchSource {
	pub(super) fn matches(&self, other: &Self) -> bool {
		let a = &self.entry;
		let b = &other.entry;
		self.authority == other.authority
			&& a.id == b.id
			&& a.thread_id == b.thread_id
			&& a.revision == b.revision
			&& a.index_revision == b.index_revision
			&& a.point_id == b.point_id
			&& a.state == b.state
			&& a.source == b.source
			&& a.metadata == b.metadata
			&& a.agent == b.agent
			&& a.created_by == b.created_by
	}

	/// The ordinary indexer's plan and entry locks protect its own updates.
	/// Here only the source authority spans the provider call. Admission
	/// rechecks this generation under short, independent row locks.
	async fn require_current(
		&self,
		tx: &mut Transaction,
		claim: &SwitchClaim,
	) -> crate::Result<()> {
		claim.require(&mut **tx, false).await?;
		let sql = Query::select()
			.column(ColumnRef::Asterisk)
			.from(Alias::new("semantic_entries"))
			.and_where(Expr::col("tenant").eq(claim.tenant.as_str()))
			.and_where(Expr::col("id").eq(Expr::value(self.entry.id)))
			.and_where(Expr::col("deleted").eq(false))
			.and_where(
				crate::apps::identity::repositories::embedding_settings::live_thread(
					"semantic_entries",
				),
			)
			.to_string(PostgresQueryBuilder);
		let current = native::query_as::<Self>(&sql)
			.fetch_optional(&mut **tx)
			.await?;
		if current.is_none_or(|row| !row.matches(self)) {
			return Err(Error::Conflict("embedding source changed".into()));
		}
		Ok(())
	}

	async fn authorize(&self, lease: &mut Lease<'_>) -> crate::Result<()> {
		if let Some(access) = lease.access() {
			// The credential covers its holder. Each additional principal
			// also needs a live delegation chain and owning Node.
			for subject in &access.subjects {
				if subject != &access.identity.subject {
					crate::authorization::identity::require_live_subject(
						&mut **access.tx,
						&access.snapshot,
						subject,
					)
					.await?;
				}
			}
		}
		lease.thread(self.entry.thread_id, "semantic.write").await?;
		if !lease.permits(&self.entry, "semantic.write").await?
			|| !lease.permits(&self.entry, "semantic.read").await?
		{
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::PolicyDenied,
			));
		}
		Ok(())
	}

	/// Reconstruct the publisher on the activation transaction. Its policy,
	/// credential and source locks survive returning the executor to the owner.
	pub(super) async fn recheck(
		&self,
		store: &Store,
		tx: &mut Transaction,
		tenant: &str,
		digest: &str,
	) -> crate::Result<()> {
		use crate::apps::knowledge::serializers::service::SavedAuthority;
		let saved: SavedAuthority = serde_json::from_value(self.authority.clone())?;
		let Some(credential_id) = saved.credential else {
			if saved.subject != super::access::WITHOUT_SUBJECT
				|| !saved.tenant.is_empty()
				|| !saved.subjects.is_empty()
			{
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::WrongScope,
				));
			}
			return self
				.verify_input(&mut Lease::BorrowedWithoutSubject(tx), digest)
				.await;
		};
		if saved.tenant != tenant || !saved.subjects.contains(&saved.subject) {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
		let identity = SubjectIdentity {
			http_session: None,
			credential_id,
			tenant: saved.tenant,
			subject: saved.subject,
		};
		let snapshot = identity.lock_with_mode(tx, false).await?;
		let mut access = Access::borrow(
			tx,
			store.deployment.as_str(),
			Some(crate::apps::federation::remote::services::wire::Wire::of_store(store)),
			&identity,
			snapshot,
		);
		access.subjects = saved.subjects;
		access.worker();
		// A denial must survive rejection of the generation. As in the
		// preparation pass, this named audit finishes before publication.
		access.durable_audit = true;
		let result = self
			.verify_input(&mut Lease::Inherited(&mut access), digest)
			.await;
		access.finish_borrow().await?;
		result
	}

	async fn verify_input(&self, lease: &mut Lease<'_>, expected: &str) -> crate::Result<()> {
		use aidash_domain::semantic::indexing::{content_digest, image_digest};
		self.authorize(lease).await?;
		let thread = self.entry.thread_id;
		let source: Source = serde_json::from_value(self.entry.source.clone())?;
		let digest = match source {
			Source::AttachmentImage {
				message_id,
				attachment_id,
			} => {
				// The original bytes were integrity checked at preparation. Lock
				// their digest and description here without reopening blob storage.
				lease
					.source(thread, &Source::Message { id: message_id })
					.await?
					.ok_or(Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::NotVisible,
					))?;
				let mut query = Query::select();
				query
					.columns(["sha256", "description"].map(Alias::new))
					.from(Alias::new("channel_attachments"))
					.and_where(Expr::col("thread_id").eq(Expr::value(thread)))
					.and_where(Expr::col("message_id").eq(Expr::value(message_id)))
					.and_where(Expr::col("id").eq(Expr::value(attachment_id)))
					.and_where(Expr::col("media_type").like("image/%"));
				let (sha, description): (String, Option<String>) =
					crate::database::lock_order::queries::query_one_columns(
						lease.tx().as_mut(),
						crate::database::lock_order::LockResource::ChannelAttachments,
						vec![crate::database::lock_order::LockKey::Uuid(attachment_id)],
						crate::database::lock_order::LockMode::Share,
						Some(crate::database::lock_order::NonBlocking::Nowait),
						query,
						&["sha256", "description"],
					)
					.await?;
				image_digest(&sha, description.as_deref())
			}
			_ => {
				if let Source::Unit { id } = &source {
					let revision = self.entry.metadata["unit_revision"].as_i64();
					let origin = super::unit_origins::load(lease, *id).await?.ok_or(
						Error::ForbiddenBecause(aidash_domain::ForbiddenReason::NotVisible),
					)?;
					let unit = super::units::require(lease, *id, false).await?;
					let bank: aidash_domain::memory::Bank =
						serde_json::from_value(self.entry.metadata["bank"].clone())?;
					if *id != self.entry.id
						|| Some(origin.revision) != revision
						|| Some(unit.revision) != revision
						|| !unit.visible() || unit.bank != bank
					{
						return Err(Error::ForbiddenBecause(
							aidash_domain::ForbiddenReason::NotVisible,
						));
					}
				}
				content_digest(&lease.source(thread, &source).await?.ok_or(
					Error::ForbiddenBecause(aidash_domain::ForbiddenReason::NotVisible),
				)?)
			}
		};
		if digest != expected {
			return Err(Error::Conflict(
				"embedding input changed before activation".into(),
			));
		}
		Ok(())
	}
}

/// How often one entry's image is read again because its description changed.
const IMAGE_READS: usize = 3;

/// A successful call has a durable private receipt. A missing, revoked or
/// uncheckable Ready input cannot silently become a pending replacement.
pub(super) async fn reembed(
	store: &Store,
	outside: &mut aidash_application::OutsideTx,
	claim: &SwitchClaim,
	source: &SwitchSource,
	spec: &IndexingSpec,
) -> crate::Result<String> {
	let entry = &source.entry;
	let thread = entry.thread_id;
	let mut read = None;
	let mut image_reads = 0;
	let (call, digest) = loop {
		let held = read.take();
		let prepared = Lease::scoped_restore_boxed(
			outside,
			store,
			source.authority.clone(),
			thread,
			false,
			move |lease, _within| {
				Box::pin(async move {
					let mut session = Session {
						replacement: None,
						store: store.clone(),
						lease,
						entry: Some(entry.clone()),
					};
					session.durable();
					source.require_current(session.lease.tx(), claim).await?;
					source.authorize(session.lease).await?;
					let input: Source = serde_json::from_value(entry.source.clone())?;
					let (call, digest) = if input.is_image() {
						let Some(IndexImageRead::Planned(planned)) =
							session.image(thread, &input, spec.max_image_bytes).await?
						else {
							return Err(Error::ForbiddenBecause(
								aidash_domain::ForbiddenReason::NotVisible,
							));
						};
						let image: IndexImage = match held {
							Some((read, bytes)) if read == planned => planned.with_bytes(bytes),
							_ => return Ok(Err(planned)),
						};
						let digest = image.digest();
						session.replacement = Some(super::paid::Replacement::claimed(
							claim,
							entry,
							&source.authority,
							&digest,
						));
						let call = session
							.prepare_embed_image(thread, &spec.embedding, &image, entry.id)
							.await?;
						(call, digest)
					} else {
						let text = session
							.source(thread, &input)
							.await?
							.ok_or(Error::ForbiddenBecause(
								aidash_domain::ForbiddenReason::NotVisible,
							))?;
						aidash_domain::semantic::indexing::validate_text(
							&text,
							spec.max_input_bytes,
						)?;
						let digest = aidash_domain::semantic::indexing::content_digest(&text);
						session.replacement = Some(super::paid::Replacement::claimed(
							claim,
							entry,
							&source.authority,
							&digest,
						));
						let call = session
							.prepare_embed(thread, &spec.embedding, &text, entry.id)
							.await?;
						(call, digest)
					};
					Ok(Ok((call, digest)))
				})
			},
		)
		.await?;
		match prepared {
			Ok(prepared) => break prepared,
			// Its description was edited every time its bytes were read.
			Err(_) if image_reads == IMAGE_READS => {
				return Err(Error::Conflict("image changed during re-embedding".into()));
			}
			Err(planned) => {
				image_reads += 1;
				let bytes = attachment_bytes::read_image(store, outside, &planned).await?;
				read = Some((planned, bytes));
			}
		}
	};
	// The call runs after the source lease committed (ADR 0234). Its receipt
	// is private until activation checks the source again under its own locks.
	let data = embedding::PendingEmbedding::embed(call, outside).await?;
	if data.len() != spec.embedding.dimensions {
		return Err(Error::Invalid(
			"replacement embedding dimension mismatch".into(),
		));
	}
	Ok(digest)
}
