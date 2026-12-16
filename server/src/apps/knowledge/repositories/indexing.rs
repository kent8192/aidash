//! Original skip-locked selections, authority fences, and cleanup transactions.
use crate::apps::knowledge::{
	models::{SemanticCollection, SemanticPoint},
	services::core::{
		EmbeddingConfig, Entry, Source,
		service::{self, Lease},
	},
};
use crate::{Error, database::visibility::VisibilityEpoch, store::Store};
use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
use aidash_application::{Result, ports::semantic::*};
use aidash_domain::semantic::indexing::{IndexingEntry, IndexingPlan, IndexingSpec};
use async_trait::async_trait;
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::query::{
	Alias, ColumnRef, Expr, ExprTrait as _, LockBehavior, LockType, Order, PostgresQueryBuilder,
	Query, QueryStatementBuilder as _, SimpleExpr,
};
use serde_json::Value;
use uuid::Uuid;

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
struct Session {
	replacement: Option<super::paid::Replacement>,
	store: Store,
	lease: Lease<'static>,
	entry: Option<Entry>,
}
struct Cleanup {
	transaction: Box<dyn TransactionExecutor>,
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
	async fn maintenance(&self) -> Result<()> {
		super::receiver_caches::sweep(&self.store).await?;
		if let Some(directory) = std::env::var_os("AIDASH_MEMORY_RECOVERY_DIR")
			&& crate::semantic::services::memory_recovery::prune_expired(
				&self.store,
				std::path::Path::new(&directory),
			)
			.await
			.is_err()
		{
			// Remote body expiry has an independent Job. A missing local disk
			// must not prevent unrelated semantic cleanup in this sweep.
			tracing::warn!("local memory archive pruning unavailable");
		}
		super::retention::sweep(&self.store).await?;
		super::purge::sweep(&self.store).await?;
		super::engine_jobs::sweep(&self.store).await?;
		super::memory_decay::sweep(&self.store).await?;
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
	async fn restore(
		&self,
		thread: Uuid,
		authority: &Value,
	) -> Result<Box<dyn SemanticIndexingSession>> {
		Ok(Box::new(Session {
			replacement: None,
			store: self.store.clone(),
			lease: Lease::restore(&self.store, authority.clone(), thread).await?,
			entry: None,
		}))
	}
	async fn revoke(&self, thread: Uuid, id: Uuid, authority: &Value) -> Result<()> {
		let store = &self.store;
		let result: crate::Result<()> = async {
			let mut tx = store.pool.begin(&MAINTENANCE).await?;
			service::index(&mut tx, thread, false).await?;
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
				.fetch_optional(&mut *tx)
				.await?
			};
			if let Some(entry) = entry {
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
					.execute(&mut *tx)
					.await?
				};
				service::history(
					&mut tx,
					thread,
					Some(id),
					entry.revision,
					"REVOKED",
					"indexing authority unavailable",
				)
				.await?;
			}
			tx.commit().await?;
			Ok(())
		}
		.await;
		result.map_err(Into::into)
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
	async fn begin_cleanup(&self) -> Result<Box<dyn SemanticCleanupSession>> {
		Ok(Box::new(Cleanup {
			transaction: self
				.store
				.pool
				.begin(&MAINTENANCE)
				.await?
				.into_executor()
				.await?,
		}))
	}
}
#[async_trait]
impl SemanticIndexingSession for Session {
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
		super::native_memory::lock_thread(&mut self.lease, thread, false).await?;
		let index = service::index(self.lease.tx(), thread, false).await?;
		Ok(IndexingPlan {
			collection: index.collection,
			tenant: index.tenant,
			revision: index.revision,
			spec: index.spec,
		})
	}
	async fn lock_entry(&mut self, id: Uuid) -> Result<Option<IndexingEntry>> {
		let lease = &mut self.lease;
		let entry: Option<Entry> = {
			let query_bind_1 = id;
			crate::database::native::query_as::<Entry>(
				&Query::select()
					.expr(SimpleExpr::from(Expr::col(ColumnRef::Asterisk)))
					.from(Alias::new("semantic_entries"))
					// Repeat `due`'s eligibility under the row lock: a rebuild
					// may exclude a queued image after it was selected.
					.and_where(SimpleExpr::CustomWithExpr(
						"(id = ? AND NOT deleted AND state <> 'UNSUPPORTED' AND COALESCE(last_error, '') <> 'awaiting_owner_run' AND next_attempt <= CLOCK_TIMESTAMP())".to_owned(),
						vec![Expr::value(query_bind_1.to_owned()).into()],
					))
					.lock(LockType::Update)
					.lock_behavior(LockBehavior::SkipLocked)
					.to_string(PostgresQueryBuilder),
			)
			.fetch_optional(&mut **lease.tx())
			.await?
		};
		let output = entry.as_ref().map(snapshot);
		self.entry = entry;
		Ok(output)
	}
	async fn authority(&mut self, id: Uuid) -> Result<Value> {
		let lease = &mut self.lease;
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
		super::attachment_images::read(&self.store, &mut self.lease, thread, source, max_bytes)
			.await
			.map_err(Into::into)
	}
	async fn embed_image(
		&mut self,
		thread: Uuid,
		config: &EmbeddingConfig,
		image: &IndexImage,
		entry: Uuid,
	) -> Result<Vec<f32>> {
		service::embed_index_input(
			&self.store,
			&mut self.lease,
			thread,
			config,
			image.input(),
			crate::generation::embedding::Origin::Index(entry),
			self.replacement.take(),
		)
		.await
		.map_err(Into::into)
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
		let lease = &mut self.lease;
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
		let lease = &mut self.lease;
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
		let lease = &mut self.lease;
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
		let lease = &mut self.lease;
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
		let lease = &mut self.lease;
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
		let lease = &mut self.lease;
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
		let lease = &mut self.lease;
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
		let lease = &mut self.lease;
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
	async fn embed(
		&mut self,
		thread: Uuid,
		config: &EmbeddingConfig,
		text: &str,
		entry: Uuid,
	) -> Result<Vec<f32>> {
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
				crate::semantic::native_memory::policy(&mut self.lease, &bank.tenant, &provider)
					.await?;
			if policy.thread_index_embedding {
				// Built-in Memory has no embedding role of its own: its Units
				// are embedded like the Thread's other sources, with the
				// index's embedding and ledger, under the projecting subject's
				// saved authority (#1123). Only a Unit still visible at the
				// projected revision is sent; a withdrawn or revoked one was
				// already marked by its projection.
				let origin = super::unit_origins::load(&mut self.lease, entry)
					.await?
					.ok_or(Error::Forbidden)?;
				let current = super::units::load(&mut self.lease, entry, false)
					.await?
					.ok_or(Error::Forbidden)?;
				if Some(origin.revision) != row.metadata["unit_revision"].as_i64()
					|| Some(current.revision) != row.metadata["unit_revision"].as_i64()
					|| current.bank != bank
					|| !current.visible()
				{
					return Err(Error::Forbidden.into());
				}
				use crate::apps::identity::repositories::budgets;
				let scope = TenancyScope::tenant(&bank.tenant)?;
				let charge = self
					.store
					.control_pool
					.atomic(&scope, async |tx| {
						let charge = budgets::thread_charge(tx, &bank.tenant, thread).await?;
						let (gate, _) = budgets::gate_for(tx, &charge, chrono::Utc::now()).await?;
						budgets::admit(gate)?;
						Ok(charge)
					})
					.await?;
				let switching = self.replacement.is_some();
				let vector = service::embed_index_input(
					&self.store,
					&mut self.lease,
					thread,
					config,
					aidash_domain::semantic::EmbeddingInput::Text(text),
					crate::generation::embedding::Origin::Index(entry),
					self.replacement.take(),
				)
				.await?;
				// A switch already filed the unpriced call before dispatch.
				if switching {
					return Ok(vector);
				}
				// Commit the unpriced call independently of vector publication.
				self.store
					.control_pool
					.atomic(&scope, async |tx| {
						budgets::record_charge(tx, &charge, None, chrono::Utc::now()).await
					})
					.await?;
				return Ok(vector);
			}
			let role = policy
				.embedding
				.as_ref()
				.ok_or(Error::SemanticUnavailable)?;
			let pinned: EmbeddingConfig = serde_json::from_value(
				crate::semantic::native_memory::definition(
					&mut self.lease,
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
			let origin = super::unit_origins::load(&mut self.lease, entry)
				.await?
				.ok_or(Error::Forbidden)?;
			if Some(origin.revision) != row.metadata["unit_revision"].as_i64() {
				return Err(Error::Forbidden.into());
			}
			let mut models =
				crate::semantic::services::memory_models::Models::resolve_index_origin(
					&self.store,
					&mut self.lease,
					provider,
					bank,
					policy.clone(),
					crate::semantic::native_memory::request_id(entry, &key)?,
					aidash_domain::semantic::indexing::content_digest(&key),
					&origin.runs,
				)
				.await?;
			models.embedding_origin = Some(crate::generation::embedding::Origin::Index(entry));
			if self.replacement.is_some() {
				models.require_origins(None).await?;
			}
			return super::paid::run_index(
				&self.store,
				self.replacement.take(),
				|dispatch| async move {
					models.embedding_dispatch = dispatch;
					let produced = models
						.embed(
							role,
							text,
							Allowance {
								calls: policy.bounds.max_model_calls,
							},
						)
						.await?;
					Ok(produced.output)
				},
			)
			.await;
		}

		service::embed_index_input(
			&self.store,
			&mut self.lease,
			thread,
			config,
			aidash_domain::semantic::EmbeddingInput::Text(text),
			crate::generation::embedding::Origin::Index(entry),
			self.replacement.take(),
		)
		.await
		.map_err(Into::into)
	}
	async fn finish(self: Box<Self>, result: Result<bool>) -> Result<bool> {
		self.lease
			.finish(result.map_err(Error::from))
			.await
			.map_err(Into::into)
	}
}
#[async_trait]
impl SemanticCleanupSession for Cleanup {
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
	async fn commit(self: Box<Self>) -> Result<()> {
		self.transaction.commit().await.map_err(Error::from)?;
		Ok(())
	}
}

type ReplacementPoint = (Vec<f32>, String);

/// Prepare a replacement for a Ready source without changing its live point.
pub(super) fn reembed<'a>(
	store: &'a Store,
	tenant: &'a str,
	entry: &'a Entry,
	spec: &'a IndexingSpec,
	revision: i64,
	target: &'a str,
) -> futures_util::future::BoxFuture<'a, crate::Result<Option<ReplacementPoint>>> {
	Box::pin(reembed_source(store, tenant, entry, spec, revision, target))
}

async fn reembed_source(
	store: &Store,
	tenant: &str,
	entry: &Entry,
	spec: &IndexingSpec,
	revision: i64,
	target: &str,
) -> crate::Result<Option<ReplacementPoint>> {
	let sql = Query::select()
		.column(Alias::new("authority"))
		.from(Alias::new("semantic_entries"))
		.and_where(Expr::col("id").eq(Expr::value(entry.id)))
		.and_where(Expr::col("revision").eq(entry.revision))
		.and_where(Expr::col("point_id").eq(Expr::value(entry.point_id)))
		.and_where(Expr::col("deleted").eq(false))
		.to_string(PostgresQueryBuilder);
	let tenancy = TenancyScope::tenant(tenant)?;
	let authority: Value = crate::database::native::query_scalar(&sql)
		.scalar_optional(store.pool.in_scope(&tenancy))
		.await?
		.ok_or_else(|| Error::Conflict("embedding source changed".into()))?;
	let lease = match Lease::restore(store, authority, entry.thread_id).await {
		Ok(lease) => lease,
		Err(Error::Forbidden | Error::NotFound(_) | Error::Unauthorized) => return Ok(None),
		Err(error) => return Err(error),
	};
	let mut scope = Session {
		replacement: None,
		store: store.clone(),
		lease,
		entry: Some(entry.clone()),
	};
	scope.durable();
	let result: Result<_> = async {
		scope.thread_write(entry.thread_id).await?;
		scope.plan(entry.thread_id).await?;
		if !scope.permits("semantic.write").await? || !scope.permits("semantic.read").await? {
			return Ok(None);
		}
		let source: Source = serde_json::from_value(entry.source.clone())?;
		if source.is_image() {
			if !spec
				.embedding
				.inputs
				.contains(&aidash_domain::semantic::EmbeddingInputKind::Image)
			{
				return Ok(None);
			}
			let Some(IndexImageRead::Image(image)) = scope
				.image(entry.thread_id, &source, spec.max_image_bytes)
				.await?
			else {
				return Ok(None);
			};
			let digest = image.digest();
			scope.replacement = Some(super::paid::Replacement {
				tenant: tenant.to_owned(),
				revision,
				portion: super::paid::Portion::thread(target, entry, &digest),
			});
			let data = scope
				.embed_image(entry.thread_id, &spec.embedding, &image, entry.id)
				.await?;
			Ok(Some((data, digest)))
		} else {
			let Some(text) = scope.source(entry.thread_id, &source).await? else {
				return Ok(None);
			};
			aidash_domain::semantic::indexing::validate_text(&text, spec.max_input_bytes)?;
			let digest = aidash_domain::semantic::indexing::content_digest(&text);
			scope.replacement = Some(super::paid::Replacement {
				tenant: tenant.to_owned(),
				revision,
				portion: super::paid::Portion::thread(target, entry, &digest),
			});
			let data = scope
				.embed(entry.thread_id, &spec.embedding, &text, entry.id)
				.await?;
			Ok(Some((data, digest)))
		}
	}
	.await;
	let result = match result {
		Err(
			aidash_application::Error::Forbidden
			| aidash_application::Error::Unauthorized
			| aidash_application::Error::NotFound(_),
		) => Ok(None),
		result => result,
	};
	scope.lease.finish(result.map_err(Into::into)).await
}
