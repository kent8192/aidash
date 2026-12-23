//! Live authority and source revisions are held through all four recall arms and delivery.
use super::{access::Lease, candidates, native_memory as repository, units};
use crate::database::lock_order::{self, LockKey, LockMode, LockResource};
use crate::semantic::services::{memory_models::Models, native_memory as service};
use crate::{Error, Result, database::native, store::Store};
use aidash_application::ports::{VectorIndex, memory::*};
use aidash_domain::{
	memory::*,
	registry::EntityRef,
	semantic::{EmbeddingConfig, VectorFilter},
};
use async_trait::async_trait;
use reinhardt::query::{
	Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use serde_json::Value;
use std::collections::HashMap;
use uuid::Uuid;

pub(crate) struct Scope<'a, 'scope> {
	pub store: &'a Store,
	pub lease: &'a mut Lease<'scope>,
	pub models: &'a Models,
	pub delivered: &'a mut Vec<Unit>,
	pub start_keyword_scores: Option<&'a mut HashMap<Uuid, i32>>,
	/// True once an earlier phase already ran in a separate transaction, so
	/// mutating support must recheck the revisions it saw (ADR 0234).
	pub reopened: bool,
}

/// What one phase does under its lease.
pub(crate) type PhaseWork<'o> = Box<
	dyn for<'l, 'a> FnOnce(
			&'l mut Lease<'a>,
			aidash_application::outside_tx::Within<'a, 'o>,
		) -> futures_util::future::BoxFuture<'l, Result<()>>
		+ Send
		+ 'o,
>;

/// Opens a fresh short-lived [`Lease`] for each Memory Read or Write phase so
/// no database transaction spans a provider call (ADR 0234).
pub(crate) trait PhaseLease: Send + Sync {
	fn with_lease<'o>(
		&'o self,
		outside: &'o mut aidash_application::OutsideTx,
		writes: bool,
		work: PhaseWork<'o>,
	) -> futures_util::future::BoxFuture<'o, Result<()>>;
	/// Collect any unconfirmed Peer notices observed before finishing a lease.
	fn drain(&self, _lease: &mut Lease<'_>) {}
}

pub(crate) async fn with_phase<'o, T: Send + 'static>(
	open: &'o dyn PhaseLease,
	outside: &'o mut aidash_application::OutsideTx,
	writes: bool,
	work: impl for<'l, 'a> FnOnce(
		&'l mut Lease<'a>,
		aidash_application::outside_tx::Within<'a, 'o>,
	) -> futures_util::future::BoxFuture<'l, Result<T>>
	+ Send
	+ 'o,
) -> Result<T> {
	let slot = std::sync::Arc::new(std::sync::Mutex::new(None::<T>));
	let slot_for_work = std::sync::Arc::clone(&slot);
	open.with_lease(
		outside,
		writes,
		Box::new(move |lease, within| {
			Box::pin(async move {
				let value = work(lease, within).await?;
				*slot_for_work.lock().expect("phase lease slot") = Some(value);
				Ok(())
			})
		}),
	)
	.await?;
	slot.lock()
		.expect("phase lease slot")
		.take()
		.ok_or_else(|| Error::Internal("phase lease lost its value".into()))
}

/// [`MemoryPhases`] backed by fresh PostgreSQL transactions opened per phase.
pub(crate) struct NativePhases<'a> {
	pub store: &'a Store,
	pub models: &'a Models,
	pub open: &'a dyn PhaseLease,
	pub delivered: &'a mut Vec<Unit>,
	pub start_keyword_scores: Option<&'a mut HashMap<Uuid, i32>>,
	pub reopened: bool,
}

impl NativePhases<'_> {
	async fn run_phase<T: Send>(
		&mut self,
		outside: &mut aidash_application::OutsideTx,
		writes: bool,
		work: impl for<'s> FnOnce(
			&'s mut dyn MemoryScope,
		) -> std::pin::Pin<
			Box<dyn std::future::Future<Output = aidash_application::Result<T>> + Send + 's>,
		> + Send,
	) -> aidash_application::Result<T> {
		outside.assert_current_task("NativePhases::run_phase");
		let slot = std::sync::Arc::new(std::sync::Mutex::new(None::<T>));
		let slot_for_work = std::sync::Arc::clone(&slot);
		let store = self.store;
		let models = self.models;
		let open = self.open;
		let delivered = &mut *self.delivered;
		let start_keyword_scores = self.start_keyword_scores.as_deref_mut();
		let reopened = self.reopened;
		let result = open
			.with_lease(
				outside,
				writes,
				Box::new(move |lease, _within| {
					Box::pin(async move {
						let mut scope = Scope {
							store,
							lease,
							models,
							delivered,
							start_keyword_scores,
							reopened,
						};
						let value = work(&mut scope).await;
						open.drain(lease);
						let value = value.map_err(Error::from)?;
						*slot_for_work.lock().expect("native phase slot") = Some(value);
						Ok(())
					})
				}),
			)
			.await;
		self.reopened = true;
		result.map_err(aidash_application::Error::from)?;
		slot.lock()
			.expect("native phase slot")
			.take()
			.ok_or_else(|| {
				aidash_application::Error::Internal("native phase lost its value".into())
			})
	}
}

impl MemoryPhases for NativePhases<'_> {
	async fn read<T: Send>(
		&mut self,
		outside: &mut aidash_application::OutsideTx,
		work: impl for<'s> FnOnce(
			&'s mut dyn MemoryScope,
		) -> std::pin::Pin<
			Box<dyn std::future::Future<Output = aidash_application::Result<T>> + Send + 's>,
		> + Send,
	) -> aidash_application::Result<T> {
		self.run_phase(outside, false, work).await
	}

	async fn write<T: Send>(
		&mut self,
		outside: &mut aidash_application::OutsideTx,
		work: impl for<'s> FnOnce(
			&'s mut dyn MemoryScope,
		) -> std::pin::Pin<
			Box<dyn std::future::Future<Output = aidash_application::Result<T>> + Send + 's>,
		> + Send,
	) -> aidash_application::Result<T> {
		self.run_phase(outside, true, work).await
	}
}

fn automatic_changes(
	operation: Uuid,
	source: &Evidence,
	content: &[Content],
) -> Result<Vec<Change>> {
	let namespace = if matches!(source, Evidence::JournalRange { .. }) {
		"offload-fact"
	} else if source.is_versioned_learning_source() {
		"source-fact"
	} else {
		return Err(Error::Invalid(
			"automatic memory needs a direct input".into(),
		));
	};
	let mut changes = Vec::with_capacity(content.len());
	for (index, fact) in content.iter().enumerate() {
		if fact.kind.derived() || !fact.evidence.contains(source) {
			return Err(Error::Invalid(
				"automatic memory needs source provenance".into(),
			));
		}
		let mut fact = fact.clone();
		fact.verification = Verification::Recorded;
		changes.push(Change::Add {
			id: crate::semantic::native_memory::request_id(
				operation,
				&format!("{namespace}:{index}"),
			)?,
			content: fact,
		});
	}
	Ok(changes)
}

/// Store the facts of one part of a versioned source as Units, for a Duty that
/// keeps them. The caller has authorized the answers of all parts. Units stored
/// earlier would outlive an answer that is set aside, and a second answer could
/// not use its operation ID again. `lease` is one opened to write.
pub(crate) async fn store_source_facts(
	lease: &mut Lease<'_>,
	models: &Models,
	source: &Evidence,
	part: usize,
	facts: &[Content],
) -> Result<()> {
	if !models.shadow_units() {
		return Ok(());
	}
	let operation_id =
		crate::semantic::native_memory::request_id(models.operation, &format!("part:{part}"))?;
	let changes = automatic_changes(operation_id, source, facts)?;
	if changes.is_empty() {
		return Ok(());
	}
	repository::mutate_versioned(
		lease,
		&Mutation {
			operation_id,
			provider: models.provider.clone(),
			bank: models.bank.clone(),
			changes,
		},
		&models.policy.bounds,
		models
			.managed_pin()
			.ok_or_else(|| Error::Internal("memory scope has no managed Duty pin".into()))?,
	)
	.await?;
	Ok(())
}

impl Scope<'_, '_> {
	async fn stamp(&mut self, bank: &Bank) -> Result<String> {
		let bank_id = repository::require_bank_id(self.lease, bank).await?;
		let authority = self.authority_revision(bank).await?;
		let mut revision_query = Query::select();
		revision_query
			.column(Alias::new("revision"))
			.from(Alias::new("memory_banks"))
			.and_where(Expr::col("id").eq(Expr::value(bank_id)));
		let keys = vec![LockKey::Uuid(bank_id)];
		let behavior = lock_order::late(self.lease.tx(), LockResource::MemoryBanks, &keys);
		let revision: i64 = lock_order::scalar_one(
			self.lease.tx().as_mut(),
			LockResource::MemoryBanks,
			keys,
			LockMode::Share,
			behavior,
			revision_query,
		)
		.await?;
		Ok(serde_json::to_string(&(
			revision,
			authority,
			self.lease.saved()?,
		))?)
	}
	/// Keep the Tenant's policy revision (140) with what is read under it. The
	/// bank is usually held already, so this row is never waited for then.
	async fn authority_revision(&mut self, bank: &Bank) -> Result<Option<i64>> {
		let mut query = Query::select();
		query
			.column(Alias::new("revision"))
			.from(Alias::new("authorization_bundles"))
			.and_where(Expr::col("tenant").eq(bank.tenant.as_str()));
		let keys = vec![LockKey::Text(bank.tenant.clone())];
		let behavior = lock_order::late(self.lease.tx(), LockResource::AuthorizationBundles, &keys);
		lock_order::scalar_optional(
			self.lease.tx().as_mut(),
			LockResource::AuthorizationBundles,
			keys,
			LockMode::Share,
			behavior,
			query,
		)
		.await
	}
	async fn snapshot_mode(
		&mut self,
		bank: &Bank,
		limit: usize,
		mode: repository::ListMode,
	) -> aidash_application::Result<Snapshot> {
		self.authority_revision(bank).await?;
		let units = repository::list_mode(
			self.lease,
			bank,
			limit,
			self.models.policy.bounds.max_graph_visits,
			mode,
		)
		.await?;
		let mut units = self.visible_units(bank, units, false).await?;
		if self.start_keyword_scores.is_some()
			&& let Some(run) = self.models.run
		{
			let requester: Option<String> = native::query_scalar(
				&Query::select()
					.column(Alias::new("root_subject"))
					.from(Alias::new("authorization_execution"))
					.and_where(Expr::col("run_id").eq(Expr::value(run)))
					.to_string(PostgresQueryBuilder),
			)
			.scalar_optional(&mut **self.lease.tx())
			.await?;
			let filter = SourceFilter {
				user: requester.clone(),
				..Default::default()
			};
			let mut applicable = Vec::with_capacity(units.len());
			for unit in units {
				let eligible = unit.content.learning != Learning::Preference
					|| (requester.is_some()
						&& super::memory_reads::matches_filter(
							self.lease,
							&unit,
							&filter,
							self.models.policy.bounds.max_graph_visits,
						)
						.await?);
				if eligible {
					applicable.push(unit);
				}
			}
			units = applicable;
		}
		let graph = if let Some(role) = &self.models.policy.embedding {
			let embedding: EmbeddingConfig =
				serde_json::from_value(self.models.role(role, "embedding")?.config.clone())?;
			super::memory_graph::current(self.lease, &units, &self.models.policy, &embedding)
				.await?
		} else {
			Vec::new()
		};
		Ok(Snapshot {
			units,
			graph,
			authority_revision: self.stamp(bank).await?,
		})
	}
	async fn visible_units(
		&mut self,
		bank: &Bank,
		units: Vec<Unit>,
		delivery: bool,
	) -> aidash_application::Result<Vec<Unit>> {
		if units.is_empty() || (self.models.run.is_none() && !delivery) {
			return Ok(units);
		}
		let builtin = self.models.provider.id
			== aidash_domain::registry::bindings::memory_defaults::MEMORY_ID
			&& self.models.provider.version
				== aidash_domain::registry::bindings::memory_defaults::VERSION;
		let reader;
		let audience =
			if builtin && let Some(id) = self.models.run {
				reader = super::memory_impact::run(self.lease, id).await?.ok_or(
					Error::ForbiddenBecause(aidash_domain::ForbiddenReason::NotVisible),
				)?;
				let audience =
					match super::sharing::Reader::for_bank(self.lease, bank, &reader).await {
						Ok(audience) => audience,
						Err(Error::Forbidden | Error::ForbiddenBecause(_)) => return Ok(Vec::new()),
						Err(error) => return Err(error.into()),
					};
				// A query that selected another Node reads that Node's shared
				// banks (ADR 0196); the requester's Thread read still holds.
				Some(if self.models.node_query {
					audience
						.with_published_node(self.lease, bank, &reader)
						.await?
				} else {
					audience
				})
			} else {
				None
			};
		let bound = self.models.policy.bounds.max_graph_visits;
		let mut visible = Vec::new();
		for unit in units {
			if let Some(audience) = &audience
				&& !audience.permits(self.lease, &unit, bound).await?
			{
				continue;
			}
			match units::current_for_run(
				self.lease,
				bank.thread,
				&unit.content.evidence,
				bound,
				self.models.run,
			)
			.await
			{
				Ok(()) => visible.push(unit),
				Err(Error::Forbidden | Error::ForbiddenBecause(_) | Error::Conflict(_))
					if !delivery => {}
				Err(error) => return Err(error.into()),
			}
		}
		Ok(visible)
	}
	/// Lock the Thread's index again in a fresh read transaction and require
	/// the generation the points were read from.
	async fn same_index(
		&mut self,
		bank: &Bank,
		index_revision: i64,
	) -> Result<crate::apps::knowledge::serializers::contracts::Index> {
		let now = crate::semantic::models::SemanticIndexe::locked_late(
			self.lease.tx(),
			bank.thread,
			false,
		)
		.await?
		.ok_or(Error::SemanticUnavailable)?;
		if now.revision != index_revision {
			return Err(Error::SemanticUnavailable);
		}
		Ok(now)
	}
	async fn lock_entry_rows(
		&mut self,
		ids: &lock_order::SortedIds<Uuid>,
	) -> Result<std::collections::BTreeMap<Uuid, native::Row>> {
		let mut map = std::collections::BTreeMap::new();
		if ids.is_empty() {
			return Ok(map);
		}
		let mut entry_query = Query::select();
		entry_query
			.columns(["id", "point_id", "index_revision", "state", "metadata"].map(Alias::new))
			.from(Alias::new("semantic_entries"))
			.and_where(Expr::col("id").is_in(ids.iter().copied().map(Expr::value)))
			.and_where(Expr::col("deleted").eq(false))
			.order_by(Alias::new("id"), reinhardt::query::Order::Asc);
		let keys: Vec<LockKey> = ids.iter().copied().map(LockKey::Uuid).collect();
		let behavior = lock_order::late(self.lease.tx(), LockResource::SemanticEntries, &keys);
		let rows = lock_order::query_all(
			self.lease.tx().as_mut(),
			LockResource::SemanticEntries,
			keys,
			LockMode::Share,
			behavior,
			entry_query,
			None,
			Some("id"),
		)
		.await?;
		for row in rows {
			map.insert(row.try_get::<Uuid>("id")?, row);
		}
		Ok(map)
	}
	/// The vector point of a Unit embedded at its current revision in this
	/// index generation, or `None` while it is not.
	async fn indexed_point(
		&mut self,
		bank: &Bank,
		id: Uuid,
		index_revision: i64,
		row: Option<&native::Row>,
	) -> Result<Option<Uuid>> {
		let unit = units::load(self.lease, id, false)
			.await?
			.ok_or(Error::SemanticUnavailable)?;
		if unit.bank != *bank || !unit.visible() {
			return Err(Error::Conflict("memory search scope changed".into()));
		}
		let Some(row) = row else {
			return Ok(None);
		};
		let metadata: Value = row.try_get("metadata")?;
		if row.try_get::<String>("state")? != "READY"
			|| row.try_get::<i64>("index_revision")? != index_revision
			|| metadata["unit_revision"].as_i64() != Some(unit.revision)
		{
			return Ok(None);
		}
		let point: Uuid = row.try_get("point_id")?;
		let digest: Option<String> = native::query_scalar(
			&Query::select()
				.column(Alias::new("content_digest"))
				.from(Alias::new("semantic_points"))
				.and_where(Expr::col("id").eq(Expr::value(point)))
				.and_where(Expr::col("retired").eq(false))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(&mut **self.lease.tx())
		.await?
		.flatten();
		Ok((digest.as_deref()
			== Some(&aidash_domain::semantic::indexing::content_digest(
				&unit.content.text,
			)))
		.then_some(point))
	}
	#[allow(clippy::too_many_arguments)]
	async fn query_points(
		&mut self,
		bank: &Bank,
		index: &crate::apps::knowledge::serializers::contracts::Index,
		spec: &crate::apps::knowledge::serializers::contracts::IndexSpec,
		points: &[Uuid],
		point_to_unit: &std::collections::BTreeMap<Uuid, Uuid>,
		embedded: &[f32],
		limit: usize,
	) -> Result<Vec<Uuid>> {
		let transport = crate::bootstrap::semantic_transport(self.store);
		if !transport
			.present(&spec.vector, &index.collection, &index.tenant, points)
			.await?
		{
			// Indexed points are missing from the vector backend: the index needs
			// repair. A Run retries it like a semantic search (#233), then pauses
			// instead of waiting (ADR 0059).
			return Err(Error::RemoteSemantic(
				crate::semantic::remote::Failure::IndexRepair,
			));
		}
		let results = transport
			.query(
				&spec.vector,
				&index.collection,
				embedded,
				VectorFilter {
					thread: bank.thread,
					tenant: &bank.tenant,
					allowed: points,
				},
				limit,
			)
			.await?;
		let mut ids = vec![];
		for point in results {
			let id = point_to_unit
				.get(&point.id)
				.ok_or(Error::SemanticUnavailable)?;
			if point.payload["entry_id"].as_str() != Some(id.to_string().as_str())
				|| point.payload["index_revision"].as_i64() != Some(index.revision)
			{
				return Err(Error::SemanticUnavailable);
			}
			ids.push(*id);
		}
		Ok(ids)
	}
}
#[async_trait]
impl MemoryScope for Scope<'_, '_> {
	async fn corrections(
		&mut self,
		units: &[Unit],
	) -> aidash_application::Result<std::collections::BTreeSet<Uuid>> {
		let mut ids = std::collections::BTreeSet::new();
		for unit in units {
			if super::memory_reads::is_corrected(
				self.lease,
				unit,
				self.models.policy.bounds.max_graph_visits,
			)
			.await?
			{
				ids.insert(unit.id);
			}
		}
		Ok(ids)
	}

	async fn authorize(
		&mut self,
		bank: &Bank,
		provider: &EntityRef,
		action: &str,
	) -> aidash_application::Result<()> {
		if bank != &self.models.bank || provider != &self.models.provider {
			return Err(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
		service::scope(self.store, self.lease, bank, action).await?;
		service::bank_provider(self.lease, bank, provider)
			.await
			.map_err(Into::into)
	}
	async fn snapshot(
		&mut self,
		bank: &Bank,
		limit: usize,
	) -> aidash_application::Result<Snapshot> {
		self.snapshot_mode(bank, limit, repository::ListMode::All)
			.await
	}
	async fn recall_snapshot(
		&mut self,
		bank: &Bank,
		limit: usize,
	) -> aidash_application::Result<Snapshot> {
		self.snapshot_mode(bank, limit, repository::ListMode::Recall)
			.await
	}
	async fn lookup_snapshot(
		&mut self,
		bank: &Bank,
		id: Uuid,
		_limit: usize,
	) -> aidash_application::Result<Snapshot> {
		let selected = async {
			let unit = units::require(self.lease, id, false).await?;
			if &unit.bank != bank || !unit.visible() {
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotVisible,
				));
			}
			units::unexpired(self.lease, &unit).await?;
			super::deletion_marks::require_read(self.lease, &unit).await?;
			units::current_for_run(
				self.lease,
				bank.thread,
				&unit.content.evidence,
				self.models.policy.bounds.max_graph_visits,
				self.models.run,
			)
			.await?;
			Ok(unit)
		}
		.await;
		let units = match selected {
			Ok(unit) => vec![unit],
			Err(Error::Forbidden | Error::ForbiddenBecause(_) | Error::Conflict(_)) => vec![],
			Err(error) => return Err(error.into()),
		};
		// The requester and audience checks of every other snapshot (#1274).
		let units = self.visible_units(bank, units, false).await?;
		Ok(Snapshot {
			units,
			graph: vec![],
			authority_revision: self.stamp(bank).await?,
		})
	}
	async fn filter_sources(
		&mut self,
		units: &[Unit],
		filter: &SourceFilter,
	) -> aidash_application::Result<std::collections::BTreeSet<Uuid>> {
		let mut selected = std::collections::BTreeSet::new();
		for unit in units {
			if super::memory_reads::matches_filter(
				self.lease,
				unit,
				filter,
				self.models.policy.bounds.max_graph_visits,
			)
			.await?
			{
				selected.insert(unit.id);
			}
		}
		Ok(selected)
	}
	async fn dormant_snapshot(
		&mut self,
		bank: &Bank,
		limit: usize,
	) -> aidash_application::Result<Snapshot> {
		self.snapshot_mode(bank, limit, repository::ListMode::Dormant)
			.await
	}
	async fn recall_including_dormant_snapshot(
		&mut self,
		bank: &Bank,
		limit: usize,
	) -> aidash_application::Result<Snapshot> {
		let (mut units, dormant) = repository::recall_including_dormant(
			self.lease,
			bank,
			limit,
			self.models.policy.bounds.max_graph_visits,
		)
		.await?;
		units.extend(dormant);
		let units = self.visible_units(bank, units, false).await?;
		// Each inclusive partition has its own source bound. Validate graph
		// scalar work against the actual combined authorized snapshot.
		let mut graph_policy = self.models.policy.clone();
		graph_policy.bounds.max_units = graph_policy.bounds.max_units.max(units.len());
		let graph = if let Some(role) = &self.models.policy.embedding {
			let embedding: EmbeddingConfig =
				serde_json::from_value(self.models.role(role, "embedding")?.config.clone())?;
			super::memory_graph::current(self.lease, &units, &graph_policy, &embedding).await?
		} else {
			Vec::new()
		};
		Ok(Snapshot {
			units,
			graph,
			authority_revision: self.stamp(bank).await?,
		})
	}
	async fn retention_scores(
		&mut self,
		bank: &Bank,
		units: &[Unit],
	) -> aidash_application::Result<std::collections::BTreeMap<Uuid, f64>> {
		super::memory_decay::scores(
			self.lease,
			bank,
			&self.models.policy,
			units,
			chrono::Utc::now(),
		)
		.await
		.map_err(Into::into)
	}

	async fn vectors(
		&mut self,
		bank: &Bank,
		units: &[Unit],
	) -> aidash_application::Result<std::collections::BTreeMap<Uuid, Vec<f32>>> {
		// Callers pass units from the authorized snapshot; still refuse any unit
		// outside the bank this scope was authorized for.
		if bank != &self.models.bank || units.iter().any(|unit| unit.bank != *bank) {
			return Err(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
		let Some(role) = &self.models.policy.embedding else {
			return Ok(Default::default());
		};
		let embedding: EmbeddingConfig =
			serde_json::from_value(self.models.role(role, "embedding")?.config.clone())?;
		super::memory_graph::current_vectors(self.lease, units, &embedding)
			.await
			.map_err(Into::into)
	}

	async fn reactivate_support(
		&mut self,
		bank: &Bank,
		units: &[Unit],
	) -> aidash_application::Result<()> {
		if units.iter().any(|unit| unit.bank != *bank) {
			return Err(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
		// The caller read these units in an earlier transaction, and a writer
		// may have corrected one since. Reactivate only the revisions it saw;
		// a conflict here sends the job back to read them again (ADR 0234).
		if self.reopened {
			let evidence: Vec<_> = units.iter().map(Unit::evidence).collect();
			units::current_for_run(
				self.lease,
				bank.thread,
				&evidence,
				self.models.policy.bounds.max_graph_visits,
				self.models.run,
			)
			.await?;
		}
		let mut ordered: Vec<_> = units.iter().collect();
		ordered.sort_by_key(|unit| unit.id);
		for unit in ordered {
			super::memory_decay::reactivate(self.lease, unit.id).await?;
		}
		Ok(())
	}
	async fn current(
		&mut self,
		bank: &Bank,
		evidence: &[Evidence],
	) -> aidash_application::Result<()> {
		units::current_for_run(
			self.lease,
			bank.thread,
			evidence,
			self.models.policy.bounds.max_graph_visits,
			self.models.run,
		)
		.await
		.map_err(Into::into)
	}
	async fn mutate(
		&mut self,
		mutation: &Mutation,
		bounds: &Bounds,
	) -> aidash_application::Result<Vec<Unit>> {
		if let Some(pin) = self.models.managed_pin() {
			repository::mutate_versioned(self.lease, mutation, bounds, pin).await
		} else {
			repository::mutate_origin(self.lease, mutation, bounds, self.models.run).await
		}
		.map_err(Into::into)
	}
	async fn propose(
		&mut self,
		bank: &Bank,
		run: &Evidence,
		content: &[Content],
		bounds: &Bounds,
	) -> aidash_application::Result<Vec<Candidate>> {
		use aidash_domain::registry::bindings::memory_defaults;
		if self.models.provider.id == memory_defaults::MEMORY_ID
			&& self.models.provider.version == memory_defaults::VERSION
		{
			// The answers of every part of a versioned source have to be authorized
			// first. See `store_source_facts`.
			if run.is_versioned_learning_source() {
				return Ok(Vec::new());
			}
			let changes = automatic_changes(self.models.operation, run, content)?;
			if !changes.is_empty() {
				let mutation = Mutation {
					operation_id: self.models.operation,
					provider: self.models.provider.clone(),
					bank: bank.clone(),
					changes,
				};
				repository::mutate_origin(self.lease, &mutation, bounds, self.models.run).await?;
			}
			return Ok(Vec::new());
		}
		candidates::propose(self.lease, bank, run, content, bounds)
			.await
			.map_err(Into::into)
	}
	async fn review(
		&mut self,
		id: Uuid,
		expected: i64,
		mutation: Option<&Mutation>,
		bounds: &Bounds,
	) -> aidash_application::Result<Option<Unit>> {
		candidates::review(
			self.lease,
			&self.models.bank,
			self.models.operation,
			id,
			expected,
			mutation,
			bounds,
		)
		.await
		.map_err(Into::into)
	}
	async fn publish(
		&mut self,
		source: &Evidence,
		mutation: &Mutation,
		bounds: &Bounds,
	) -> aidash_application::Result<Vec<Unit>> {
		super::publications::publish(self.lease, source, mutation, bounds)
			.await
			.map_err(Into::into)
	}
	async fn prepare_semantic(
		&mut self,
		bank: &Bank,
		model: &EntityRef,
		allowed: &[Uuid],
	) -> aidash_application::Result<PreparedSemantic> {
		if Some(model) != self.models.policy.embedding.as_ref() {
			return Err(Error::Conflict("memory embedding role changed".into()).into());
		}
		let index = crate::semantic::models::SemanticIndexe::locked_late(
			self.lease.tx(),
			bank.thread,
			false,
		)
		.await?
		.ok_or(Error::SemanticUnavailable)?;
		let spec = index.configuration()?;
		let config: EmbeddingConfig =
			serde_json::from_value(self.models.role(model, "embedding")?.config.clone())?;
		if !spec.enabled || serde_json::to_value(&spec.embedding)? != serde_json::to_value(&config)?
		{
			return Err(Error::SemanticUnavailable.into());
		}
		let mut points = Vec::with_capacity(allowed.len());
		let mut point_to_unit = std::collections::BTreeMap::new();
		let sorted_allowed: lock_order::SortedIds<Uuid> = allowed.iter().copied().collect();
		let entry_rows = self.lock_entry_rows(&sorted_allowed).await?;
		for id in sorted_allowed.iter().copied() {
			let point = self
				.indexed_point(bank, id, index.revision, entry_rows.get(&id))
				.await?
				.ok_or(Error::SemanticUnavailable)?;
			points.push(point);
			point_to_unit.insert(point, id);
		}
		Ok(PreparedSemantic {
			index_revision: index.revision,
			points,
			point_to_unit,
			thread_index_embedding: None,
		})
	}
	async fn prepare_thread_semantic(
		&mut self,
		bank: &Bank,
		allowed: &[Uuid],
	) -> aidash_application::Result<Option<PreparedSemantic>> {
		if !self.models.policy.thread_index_embedding {
			return Ok(None);
		}
		let Some(index) = crate::semantic::models::SemanticIndexe::locked_late(
			self.lease.tx(),
			bank.thread,
			false,
		)
		.await?
		else {
			return Ok(None);
		};
		let spec = index.configuration()?;
		if !spec.enabled {
			return Ok(None);
		}
		let mut points = Vec::with_capacity(allowed.len());
		let mut point_to_unit = std::collections::BTreeMap::new();
		let sorted_allowed: lock_order::SortedIds<Uuid> = allowed.iter().copied().collect();
		let entry_rows = self.lock_entry_rows(&sorted_allowed).await?;
		for id in sorted_allowed.iter().copied() {
			if let Some(point) = self
				.indexed_point(bank, id, index.revision, entry_rows.get(&id))
				.await?
			{
				points.push(point);
				point_to_unit.insert(point, id);
			}
		}
		if points.is_empty() {
			return Ok(None);
		}
		Ok(Some(PreparedSemantic {
			index_revision: index.revision,
			points,
			point_to_unit,
			thread_index_embedding: Some(spec.embedding),
		}))
	}
	async fn query_semantic(
		&mut self,
		bank: &Bank,
		prepared: &PreparedSemantic,
		embedding: &[f32],
		limit: usize,
	) -> aidash_application::Result<Vec<Uuid>> {
		let index = self.same_index(bank, prepared.index_revision).await?;
		let spec = index.configuration()?;
		if !spec.enabled {
			return Err(Error::SemanticUnavailable.into());
		}
		Box::pin(self.query_points(
			bank,
			&index,
			&spec,
			&prepared.points,
			&prepared.point_to_unit,
			embedding,
			limit,
		))
		.await
		.map_err(Into::into)
	}
	async fn keyword(
		&mut self,
		bank: &Bank,
		query: KeywordQuery<'_>,
		allowed: &[Uuid],
		limit: usize,
	) -> aidash_application::Result<Vec<Uuid>> {
		let hits = repository::keyword(self.lease, bank, query, allowed, limit).await?;
		if let Some(scores) = self.start_keyword_scores.as_deref_mut() {
			scores.extend(hits.iter().copied());
		}
		Ok(hits.into_iter().map(|(id, _)| id).collect())
	}
	async fn deliver(
		&mut self,
		bank: &Bank,
		authority_revision: &str,
		evidence: &[Evidence],
	) -> aidash_application::Result<()> {
		service::scope(self.store, self.lease, bank, "memory.read").await?;
		if self.stamp(bank).await? != authority_revision {
			return Err(aidash_application::Error::Conflict(
				"memory authority snapshot changed".into(),
			));
		}
		let mut selected = Vec::with_capacity(evidence.len());
		for source in evidence {
			let Evidence::Unit {
				bank: origin,
				id,
				revision,
			} = source
			else {
				return Err(aidash_application::Error::Invalid(
					"memory delivery requires selected Unit roots".into(),
				));
			};
			let unit = units::require(self.lease, *id, false).await?;
			if origin != bank || unit.bank != *bank || unit.revision != *revision || !unit.visible()
			{
				return Err(aidash_application::Error::Conflict(
					"memory source changed before delivery".into(),
				));
			}
			units::unexpired(self.lease, &unit).await?;
			super::deletion_marks::require_read(self.lease, &unit).await?;
			selected.push(unit);
		}
		let count = selected.len();
		let selected = self.visible_units(bank, selected, true).await?;
		if selected.len() != count {
			return Err(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotVisible,
			));
		}
		self.delivered.extend(selected);
		Ok(())
	}
}

#[cfg(test)]
mod automatic_tests {
	use super::*;
	#[rstest::rstest]
	#[case::journal(Evidence::JournalRange {
		run_id: Uuid::from_u128(1),
		from_seq: 2,
		through_seq: 4,
	})]
	#[case::file(Evidence::DriveFile {
		file: aidash_domain::drive::FileEvidence {
			drive_id: Uuid::from_u128(1),
			version: 2,
			entry_id: Uuid::from_u128(3),
			digest: "ab".repeat(32),
		},
	})]
	fn extracted_facts_are_recorded_directly_with_stable_provenance(#[case] source: Evidence) {
		let fact = Content {
			mental_model: None,
			text: "A fact".into(),
			kind: Kind::World,
			learning: Learning::Fact,
			verification: Verification::Unverified,
			occurred: None,
			entities: vec![],
			evidence: vec![source.clone()],
			links: vec![],
		};
		let operation = Uuid::now_v7();
		let first = automatic_changes(operation, &source, std::slice::from_ref(&fact)).unwrap();
		assert_eq!(
			first,
			automatic_changes(operation, &source, std::slice::from_ref(&fact)).unwrap()
		);
		let Change::Add { content, .. } = &first[0] else {
			panic!("expected direct admission")
		};
		assert_eq!(content.verification, Verification::Recorded);
		assert_eq!(content.evidence, vec![source.clone()]);
		let mut unsupported = fact;
		unsupported.evidence.clear();
		assert!(automatic_changes(operation, &source, &[unsupported]).is_err());
	}
}
