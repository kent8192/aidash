//! Unit changes, exact-request receipts and dependent fences share one authority transaction.
use super::{access::Lease, units};
use crate::database::lock_order::{self, GatewayLock, HeldProof, LockKey, LockMode, LockResource};
use crate::{Error, Result, database::native};
use aidash_application::ports::memory::KeywordQuery;
use aidash_domain::memory::*;
use chrono::{SubsecRound, Utc};
use reinhardt::query::{
	Alias, ArrayType, ColumnRef, Expr, ExprTrait, Func, OnConflict, Order, PostgresQueryBuilder,
	Query, QueryStatementBuilder, SimpleExpr, Value,
};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

mod dependencies;
#[cfg(test)]
mod tests;
pub(crate) use dependencies::validate_impact;
use uuid::Uuid;

pub(crate) async fn lock_thread(
	lease: &mut Lease<'_>,
	thread: Uuid,
	exclusive: bool,
) -> Result<()> {
	let mut query = Query::select();
	query
		.column(Alias::new("id"))
		.from(Alias::new("threads"))
		.and_where(Expr::col("id").eq(Expr::value(thread)));
	// Memory locks the Thread before reading Runs; a Run step may
	// lock its Run before inserting an event referencing the Thread.
	// NO KEY UPDATE still serializes memory writers but permits the
	// foreign key's KEY SHARE, avoiding the inverse-order deadlock.
	let mode = if exclusive {
		LockMode::NoKeyUpdate
	} else {
		LockMode::Share
	};
	let key = LockKey::Uuid(thread);
	let behavior = lock_order::late(
		lease.tx(),
		LockResource::Threads,
		std::slice::from_ref(&key),
	);
	let found = lock_order::query_optional(
		lease.tx().as_mut(),
		LockResource::Threads,
		vec![key],
		mode,
		behavior,
		query,
		None,
	)
	.await?;
	if found.is_none() {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotVisible,
		));
	}
	Ok(())
}

/// [`bank_id`] for a bank the caller names: an absent one reads like a hidden one.
pub(crate) async fn require_bank_id(lease: &mut Lease<'_>, bank: &Bank) -> Result<Uuid> {
	bank_id(lease, bank, false)
		.await?
		.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotVisible,
		))
}

pub(crate) async fn bank_id(
	lease: &mut Lease<'_>,
	bank: &Bank,
	create: bool,
) -> Result<Option<Uuid>> {
	bank.validate()?;
	let mut select = Query::select();
	select
		.column(Alias::new("id"))
		.from(Alias::new("memory_banks"))
		.and_where(Expr::col("home").eq(bank.home.as_str()))
		.and_where(Expr::col("tenant").eq(bank.tenant.as_str()))
		.and_where(Expr::col("thread_id").eq(Expr::value(bank.thread)));
	match bank.participant {
		Some(id) => {
			select.and_where(Expr::col("participant_id").eq(Expr::value(id)));
		}
		None => {
			select.and_where(Expr::col("participant_id").is_null());
		}
	}
	let found: Option<Uuid> = native::query_scalar(&select.to_string(PostgresQueryBuilder))
		.scalar_optional(&mut **lease.tx())
		.await?;
	if found.is_some() || !create {
		return Ok(found);
	}
	let id = Uuid::now_v7();
	let parent = bank
		.participant
		.map(|participant| (LockResource::MemoryParticipants, LockKey::Uuid(participant)));
	lock_order::execute_fresh_row(
		lease.tx().as_mut(),
		LockResource::MemoryBanks,
		LockKey::Uuid(id),
		parent,
		|insert| {
			insert
				.columns(
					[
						"id",
						"home",
						"tenant",
						"thread_id",
						"participant_id",
						"revision",
					]
					.map(Alias::new),
				)
				.from_subquery(
					Query::select()
						.expr(Expr::value(id))
						.expr(Expr::value(&bank.home))
						.expr(Expr::value(&bank.tenant))
						.expr(Expr::value(bank.thread))
						.expr(Expr::value(bank.participant))
						.expr(Expr::value(1_i64))
						.to_owned(),
				);
		},
	)
	.await?;
	Ok(Some(id))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MutationSource {
	Person,
	Agent,
	Automatic,
	VersionedSource,
}

/// Exact receipts contain identities/revisions, not a second copy of memory bodies.
pub(crate) async fn lock_receipt(
	lease: &mut Lease<'_>,
	operation_id: Uuid,
) -> Result<Option<native::Row>> {
	let mut receipt_query = Query::select();
	receipt_query
		.column(ColumnRef::Asterisk)
		.from(Alias::new("memory_receipts"))
		.and_where(Expr::col("operation_id").eq(Expr::value(operation_id)));
	let key = LockKey::Uuid(operation_id);
	let behavior = lock_order::late(
		lease.tx(),
		LockResource::MemoryReceipts,
		std::slice::from_ref(&key),
	);
	lock_order::query_optional(
		lease.tx().as_mut(),
		LockResource::MemoryReceipts,
		vec![key],
		LockMode::Share,
		behavior,
		receipt_query,
		None,
	)
	.await
}

pub(crate) async fn mutate(
	lease: &mut Lease<'_>,
	mutation: &Mutation,
	bounds: &Bounds,
) -> Result<Vec<Unit>> {
	let origin = lease.access().and_then(|access| access.read_run);
	mutate_origin(lease, mutation, bounds, origin).await
}

pub(crate) async fn mutate_with_receipt(
	lease: &mut Lease<'_>,
	mutation: &Mutation,
	bounds: &Bounds,
	receipt: Option<native::Row>,
	eviction_receipt: Option<native::Row>,
	inherited_projection: Option<PreloadedProjection>,
) -> Result<Vec<Unit>> {
	let origin = lease.access().and_then(|access| access.read_run);
	mutate_from(
		lease,
		mutation,
		bounds,
		origin,
		MutationSource::Automatic,
		None,
		Some(receipt),
		Some(eviction_receipt),
		inherited_projection,
	)
	.await
}

pub(crate) async fn mutate_by_person_with_receipt(
	lease: &mut Lease<'_>,
	mutation: &Mutation,
	bounds: &Bounds,
	receipt: Option<native::Row>,
	eviction_receipt: Option<native::Row>,
	inherited_projection: Option<PreloadedProjection>,
) -> Result<Vec<Unit>> {
	mutate_from(
		lease,
		mutation,
		bounds,
		None,
		MutationSource::Person,
		None,
		Some(receipt),
		Some(eviction_receipt),
		inherited_projection,
	)
	.await
}
pub(crate) async fn mutate_by_agent(
	lease: &mut Lease<'_>,
	mutation: &Mutation,
	bounds: &Bounds,
	inherited_projection: Option<PreloadedProjection>,
) -> Result<Vec<Unit>> {
	let origin = lease.access().and_then(|access| access.read_run);
	mutate_from(
		lease,
		mutation,
		bounds,
		origin,
		MutationSource::Agent,
		None,
		None,
		None,
		inherited_projection,
	)
	.await
}

pub(crate) async fn mutate_origin(
	lease: &mut Lease<'_>,
	mutation: &Mutation,
	bounds: &Bounds,
	origin: Option<Uuid>,
) -> Result<Vec<Unit>> {
	mutate_from(
		lease,
		mutation,
		bounds,
		origin,
		MutationSource::Automatic,
		None,
		None,
		None,
		None,
	)
	.await
}

pub(super) async fn mutate_versioned(
	lease: &mut Lease<'_>,
	mutation: &Mutation,
	bounds: &Bounds,
	duty: &crate::apps::knowledge::services::memory_learning::DutyPin,
) -> Result<Vec<Unit>> {
	mutate_from(
		lease,
		mutation,
		bounds,
		None,
		MutationSource::VersionedSource,
		Some(duty),
		None,
		None,
		None,
	)
	.await
}

fn deleted_text_digest(text: &str) -> String {
	aidash_domain::semantic::indexing::content_digest(
		&text.split_whitespace().collect::<Vec<_>>().join(" "),
	)
}

fn same_source(left: &Evidence, right: &Evidence) -> bool {
	match (left, right) {
		(
			Evidence::JournalRange {
				run_id: run,
				from_seq: first,
				through_seq: last,
			},
			Evidence::JournalRange {
				run_id: other,
				from_seq: start,
				through_seq: end,
			},
		) => run == other && first <= end && start <= last,
		_ => left == right,
	}
}

async fn without_deleted_facts(
	lease: &mut Lease<'_>,
	mutation: &Mutation,
	bank_id: Uuid,
) -> Result<Mutation> {
	if mutation.provider.id != aidash_domain::registry::bindings::memory_defaults::MEMORY_ID
		|| !mutation
			.changes
			.iter()
			.any(|change| matches!(change, Change::Add { .. } | Change::Correct { .. }))
	{
		return Ok(mutation.clone());
	}
	let digests: BTreeSet<String> = mutation
		.changes
		.iter()
		.filter_map(|change| match change {
			Change::Add { content, .. } | Change::Correct { content, .. } => {
				Some(deleted_text_digest(&content.text))
			}
			Change::Delete { .. } => None,
		})
		.collect();
	let mut fences = BTreeMap::<String, Vec<Evidence>>::new();
	for row in native::query(
		&Query::select()
			.columns(["deleted_text_digest", "evidence"].map(Alias::new))
			.from(Alias::new("memory_units"))
			.and_where(Expr::col("bank_id").eq(Expr::value(bank_id)))
			.and_where(Expr::col("deleted").eq(true))
			.and_where(Expr::col("deleted_text_digest").is_in(digests))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(&mut **lease.tx())
	.await?
	{
		fences
			.entry(row.try_get("deleted_text_digest")?)
			.or_default()
			.extend(row.try_get::<Vec<Evidence>>("evidence")?);
	}
	if fences.is_empty() {
		return Ok(mutation.clone());
	}
	let fenced = |content: &Content| {
		fences
			.get(&deleted_text_digest(&content.text))
			.is_some_and(|sources| {
				content
					.evidence
					.iter()
					.any(|current| sources.iter().any(|old| same_source(current, old)))
			})
	};
	// A later part of the same result adds evidence to a fact with `Correct`.
	// Its unit is missing, deleted or at an earlier revision when a person
	// deleted that fact and an earlier change was left out here.
	let suspects: BTreeMap<Uuid, i64> = mutation
		.changes
		.iter()
		.rev()
		.filter_map(|change| match change {
			Change::Correct {
				id,
				expected_revision,
				content,
			} if fenced(content) => Some((*id, *expected_revision)),
			_ => None,
		})
		.collect();
	let mut masked: BTreeSet<Uuid> = suspects.keys().copied().collect();
	if !masked.is_empty() {
		use crate::apps::knowledge::models::memory_units::MemoryUnit;
		use reinhardt::{core::exception::Error as FrameworkError, db::orm::Model};
		let current = MemoryUnit::objects()
			.filter(MemoryUnit::field_id().is_in(masked.iter().copied().collect::<Vec<_>>()))
			.all_with_executor(&mut **lease.tx())
			.await
			.map_err(FrameworkError::from)?;
		for unit in current {
			if !unit.deleted && suspects.get(&unit.id) == Some(&unit.revision) {
				masked.remove(&unit.id);
			}
		}
	}
	let mut filtered = mutation.clone();
	filtered.changes.retain(|change| match change {
		Change::Add { content, .. } => !fenced(content),
		Change::Correct { id, .. } => !masked.contains(id),
		Change::Delete { .. } => true,
	});
	Ok(filtered)
}

pub(crate) type PreloadedProjection = (
	Option<crate::apps::knowledge::serializers::contracts::Index>,
	BTreeMap<Uuid, Option<crate::apps::knowledge::services::core::Entry>>,
);

/// Pre-lock `semantic_indexes` (2740, Update) and `semantic_entries` (2760,
/// Update) in ascending UUID order before any caller locks `memory_units`
/// (2800), avoiding 2800 -> 2740 / 2760 inversions.
pub(crate) async fn preload_projection(
	lease: &mut Lease<'_>,
	bank_id: Option<Uuid>,
	mutation: &Mutation,
	policy: &Policy,
	builtin: bool,
) -> Result<Option<PreloadedProjection>> {
	if policy.embedding.is_none() && !policy.thread_index_embedding {
		return Ok(None);
	}
	let index = crate::apps::knowledge::models::SemanticIndexe::locked_late(
		lease.tx(),
		mutation.bank.thread,
		true,
	)
	.await?;
	let mut entries = BTreeMap::new();
	if index.is_some() {
		let mut entry_ids: BTreeSet<Uuid> = mutation.changes.iter().map(Change::id).collect();
		if builtin && let Some(bank_id) = bank_id {
			let count: i64 = native::query_scalar(
				&Query::select()
					.expr(Func::count(Expr::col(ColumnRef::Asterisk).into()))
					.from(Alias::new("memory_units"))
					.and_where(Expr::col("bank_id").eq(Expr::value(bank_id)))
					.and_where(Expr::col("deleted").eq(false))
					.to_string(PostgresQueryBuilder),
			)
			.scalar_one(&mut **lease.tx())
			.await?;
			let retained = usize::try_from(count)
				.map_err(|_| Error::Invalid("corrupt memory count".into()))?;
			let additions = mutation
				.changes
				.iter()
				.filter(|change| matches!(change, Change::Add { .. }))
				.count();
			if retained.saturating_add(additions) > policy.bounds.max_units {
				let live_rows = native::query(
					&Query::select()
						.column(Alias::new("id"))
						.from(Alias::new("memory_units"))
						.and_where(Expr::col("bank_id").eq(Expr::value(bank_id)))
						.and_where(Expr::col("deleted").eq(false))
						.to_string(PostgresQueryBuilder),
				)
				.fetch_all(&mut **lease.tx())
				.await?;
				for row in live_rows {
					entry_ids.insert(row.try_get("id")?);
				}
			}
		}
		for entry_id in entry_ids {
			let mut entry_query = Query::select();
			entry_query
				.column(ColumnRef::Asterisk)
				.from(Alias::new("semantic_entries"))
				.and_where(Expr::col("id").eq(Expr::value(entry_id)));
			let key = LockKey::Uuid(entry_id);
			let behavior = lock_order::late(
				lease.tx(),
				LockResource::SemanticEntries,
				std::slice::from_ref(&key),
			);
			let prior: Option<crate::apps::knowledge::services::core::Entry> =
				lock_order::queries::query_optional_as(
					lease.tx().as_mut(),
					LockResource::SemanticEntries,
					vec![key],
					LockMode::Update,
					behavior,
					entry_query,
				)
				.await?;
			entries.insert(entry_id, prior);
		}
	}
	Ok(Some((index, entries)))
}

#[allow(clippy::too_many_arguments)]
async fn mutate_from(
	lease: &mut Lease<'_>,
	mutation: &Mutation,
	bounds: &Bounds,
	origin: Option<Uuid>,
	source: MutationSource,
	duty: Option<&crate::apps::knowledge::services::memory_learning::DutyPin>,
	checked_receipt: Option<Option<native::Row>>,
	checked_eviction_receipt: Option<Option<native::Row>>,
	inherited_projection: Option<PreloadedProjection>,
) -> Result<Vec<Unit>> {
	mutation.validate_bounds(bounds)?;
	lock_thread(lease, mutation.bank.thread, true).await?;
	let existing_bank = bank_id(lease, &mutation.bank, false).await?;
	if let Some(id) = existing_bank
		&& !lock_order::is_held(
			lease.tx(),
			LockResource::MemoryBankSettings,
			&LockKey::Uuid(id),
			LockMode::KeyShare,
		) {
		// Opportunistically hold settings for Update (SKIP LOCKED) before
		// ensure/authorize take Share, avoiding Share -> Update if fencing
		// later schedules maintenance.
		let _ = super::bank_settings::try_lock_for_update_skip_locked(lease, id).await?;
	}
	if let Some(id) = existing_bank {
		claim_affected_banks(lease, id, mutation, bounds).await?;
	}
	// Resolve settings (2650), lock `memory_banks` (2660, Update), and lock
	// `memory_receipts` (2670, Share) BEFORE `units::authorize` locks
	// `memory_participants` (2730), avoiding 2730 -> 2660, 2730 -> 2670, and
	// Share -> Update upgrades.
	let digest =
		aidash_domain::semantic::indexing::content_digest(&serde_json::to_string(mutation)?);
	let (bank_id, bank_proof, receipt, prepared_settings) = match existing_bank {
		Some(id) => {
			if let Some(settings) = super::bank_settings::get_by_id(lease, id).await? {
				if settings.provider != mutation.provider {
					return Err(Error::Conflict(
						"memory bank policy changed; select its exact Registry version".into(),
					));
				}
				let proof =
					lock_order::lock_one_held::<lock_order::MemoryBanks, lock_order::Update>(
						lease.tx(),
						id,
					)
					.await?
					.ok_or(Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::NotVisible,
					))?;
				let receipt = match checked_receipt {
					Some(receipt) => receipt,
					None => lock_receipt(lease, mutation.operation_id).await?,
				};
				units::authorize(lease, &mutation.bank, "memory.write").await?;
				(id, proof, receipt, None)
			} else {
				if checked_receipt.as_ref().is_some_and(Option::is_some) {
					return Err(Error::Conflict(
						"memory operation ID was reused with a different request".into(),
					));
				}
				// Existing bank without settings: prepare_set claims 2650, locks
				// memory_banks 2660 (Update), and locks memory_bank_decay 2690
				// in canonical order before authorization touches 2730+.
				let prepared =
					super::bank_settings::prepare_set(lease, &mutation.bank, &mutation.provider, 0)
						.await?;
				let proof =
					lock_order::lock_one_held::<lock_order::MemoryBanks, lock_order::Update>(
						lease.tx(),
						id,
					)
					.await?
					.ok_or(Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::NotVisible,
					))?;
				if mutation.bank.participant.is_none() {
					use aidash_domain::registry::bindings::memory_defaults;
					if mutation.provider.id == memory_defaults::MEMORY_ID
						&& mutation.provider.version == memory_defaults::VERSION
					{
						units::authorize_initial_builtin(lease, &mutation.bank, "memory.configure")
							.await?;
					} else {
						units::authorize(lease, &mutation.bank, "memory.configure").await?;
					}
				}
				units::authorize(lease, &mutation.bank, "memory.write").await?;
				(id, proof, None, Some(prepared))
			}
		}
		None => {
			if checked_receipt.as_ref().is_some_and(Option::is_some) {
				return Err(Error::Conflict(
					"memory operation ID was reused with a different request".into(),
				));
			}
			super::bank_settings::ensure(lease, &mutation.bank, &mutation.provider).await?;
			let id = require_bank_id(lease, &mutation.bank).await?;
			let proof = lock_order::lock_one_held::<lock_order::MemoryBanks, lock_order::Update>(
				lease.tx(),
				id,
			)
			.await?
			.ok_or(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotVisible,
			))?;
			let receipt = match checked_receipt {
				Some(receipt) => receipt,
				None => lock_receipt(lease, mutation.operation_id).await?,
			};
			units::authorize(lease, &mutation.bank, "memory.write").await?;
			(id, proof, receipt, None)
		}
	};
	if let Some(prepared) = prepared_settings {
		super::bank_settings::apply_set(lease, prepared).await?;
	}
	if let Some(receipt) = receipt {
		if receipt.try_get::<Uuid>("bank_id")? != bank_id
			|| receipt.try_get::<String>("digest")? != digest
		{
			return Err(Error::Conflict(
				"memory operation ID was reused with a different request".into(),
			));
		}
		let outcome: Vec<Evidence> = receipt.try_get("outcome")?;
		let mut load_ids = BTreeSet::new();
		for evidence in &outcome {
			let Evidence::Unit { id, .. } = evidence else {
				return Err(Error::Invalid("corrupt memory receipt".into()));
			};
			load_ids.insert(*id);
		}
		let mut loaded = BTreeMap::new();
		for unit_id in load_ids {
			let unit = units::require(lease, unit_id, false).await?;
			loaded.insert(unit_id, unit);
		}
		let mut result = Vec::new();
		for evidence in outcome {
			let Evidence::Unit { bank, id, revision } = evidence else {
				return Err(Error::Invalid("corrupt memory receipt".into()));
			};
			let unit = loaded
				.remove(&id)
				.ok_or_else(|| Error::Internal("memory receipt names a unit twice".into()))?;
			// A receipt proves the operation; it cannot authorize delivery of an obsolete body.
			if unit.bank != bank || unit.revision != revision || unit.stale {
				return Err(Error::Conflict(
					"memory operation completed; its result has since changed".into(),
				));
			}
			if !unit.deleted {
				units::unexpired(lease, &unit).await?;
				units::current_for_run(
					lease,
					bank.thread,
					&unit.content.evidence,
					bounds.max_graph_visits,
					origin,
				)
				.await?;
			}
			result.push(unit);
		}
		return Ok(result);
	}
	// Keep the original request digest and receipt identity even if a
	// manual deletion masks part of the automatic result.
	let filtered;
	let mutation = if matches!(
		source,
		MutationSource::Automatic | MutationSource::VersionedSource
	) {
		filtered = without_deleted_facts(lease, mutation, bank_id).await?;
		&filtered
	} else {
		mutation
	};
	let policy =
		crate::semantic::native_memory::policy(lease, &mutation.bank.tenant, &mutation.provider)
			.await?;
	let builtin = super::bank_settings::is_builtin(lease, &mutation.bank).await?;
	let mut person_deletions = Vec::new();
	let record_count: i64 = native::query_scalar(
		&Query::select()
			.expr(Func::count(Expr::col(ColumnRef::Asterisk).into()))
			.from(Alias::new("memory_units"))
			.and_where(Expr::col("bank_id").eq(Expr::value(bank_id)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut **lease.tx())
	.await?;
	let additions = mutation
		.changes
		.iter()
		.filter(|change| matches!(change, Change::Add { .. }))
		.count();
	if usize::try_from(record_count)
		.ok()
		.and_then(|n| n.checked_add(additions))
		.is_none_or(|n| n > policy.retention.max_unit_records)
	{
		return Err(Error::Conflict(
			"memory unit and deletion identity capacity reached".into(),
		));
	}
	let operations: i64 = native::query_scalar(
		&Query::select()
			.expr(Func::count(Expr::col(ColumnRef::Asterisk).into()))
			.from(Alias::new("memory_receipts"))
			.and_where(Expr::col("bank_id").eq(Expr::value(bank_id)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut **lease.tx())
	.await?;
	if operations >= policy.retention.max_model_operations as i64 {
		return Err(Error::Conflict(
			"memory mutation record capacity reached".into(),
		));
	}
	let actor = lease.principal();
	let count: i64 = native::query_scalar(
		&Query::select()
			.expr(Func::count(Expr::col(ColumnRef::Asterisk).into()))
			.from(Alias::new("memory_units"))
			.and_where(Expr::col("bank_id").eq(Expr::value(bank_id)))
			.and_where(Expr::col("deleted").eq(false))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut **lease.tx())
	.await?;
	let mut retained =
		usize::try_from(count).map_err(|_| Error::Invalid("corrupt memory count".into()))?;
	let mut result = Vec::new();
	// Units a write left exactly as they were (#127): returned and receipted,
	// but never saved, fenced or reindexed.
	let mut unchanged = Vec::new();
	// Pre-lock SemanticIndexes (2740, Update) and SemanticEntries (2760,
	// Update) in ascending UUID order BEFORE `units::load(id, true)` locks
	// MemoryUnits (2800), avoiding 2800 -> 2740 and 2800 -> 2760 in `project`.
	let preloaded_projection = match inherited_projection {
		Some(projection) => Some(projection),
		None => preload_projection(lease, Some(bank_id), mutation, &policy, builtin).await?,
	};
	// The changes keep their order; their rows are taken once, by ID. An added
	// ID has no row to take: `save` claims it when it writes the row, and is
	// refused rather than made to wait when the ID comes out of order.
	let changed_ids: lock_order::SortedIds<Uuid> =
		mutation.changes.iter().map(Change::id).collect();
	if !changed_ids.is_empty() {
		let keys: Vec<LockKey> = changed_ids.iter().copied().map(LockKey::Uuid).collect();
		let mut changed_query = Query::select();
		changed_query
			.column(Alias::new("id"))
			.from(Alias::new("memory_units"))
			.and_where(Expr::col("id").is_in(changed_ids.iter().copied().map(Expr::value)))
			.order_by(Alias::new("id"), Order::Asc);
		let behavior = lock_order::late(lease.tx(), LockResource::MemoryUnits, &keys);
		lock_order::query_all(
			lease.tx().as_mut(),
			LockResource::MemoryUnits,
			keys,
			LockMode::Update,
			behavior,
			changed_query,
			None,
			Some("id"),
		)
		.await?;
	}
	// PostgreSQL's timestamp input rounds nanoseconds. Canonicalize before
	// admission so the pending fence, returned unit and persisted row agree.
	let now = Utc::now().trunc_subsecs(6);
	for change in &mutation.changes {
		let id = change.id();
		let existing = units::load(lease, id, true).await?;
		if let Change::Correct {
			expected_revision,
			content,
			..
		} = change && let Some(current) = existing.as_ref()
			&& current.bank == mutation.bank
			&& current.revision == *expected_revision
			&& !current.deleted
			&& !current.stale
			&& canonical(content, &mutation.provider) == current.content
		{
			// A write identical to the current revision is not a change: the
			// revision stays, so no Run that read it stops. A stale Unit is
			// refreshed by any correction, so it never takes this path. The
			// body is returned only after the expiry and evidence checks a
			// changed one meets, read as the same originating Run.
			units::unexpired(lease, current).await?;
			units::current_for_run(
				lease,
				current.bank.thread,
				&current.content.evidence,
				bounds.max_graph_visits,
				origin,
			)
			.await?;
			unchanged.push(current.id);
			result.push(current.clone());
			continue;
		}
		let mut unit = match change {
			Change::Add { content, .. } => {
				if existing.is_some() {
					return Err(Error::Conflict("memory unit ID already exists".into()));
				}
				retained = retained
					.checked_add(1)
					.ok_or_else(|| Error::Invalid("memory storage count overflow".into()))?;
				Unit {
					id,
					bank: mutation.bank.clone(),
					revision: 1,
					content: content.clone(),
					learned_at: now,
					updated_at: now,
					deleted: false,
					stale: false,
					deletion_marks: vec![],
				}
			}
			Change::Correct {
				expected_revision, ..
			}
			| Change::Delete {
				expected_revision, ..
			} => {
				let mut unit =
					existing.ok_or_else(|| Error::Conflict("memory unit does not exist".into()))?;
				if unit.bank != mutation.bank || unit.revision != *expected_revision || unit.deleted
				{
					return Err(Error::Conflict(
						"memory unit revision changed or was deleted".into(),
					));
				}
				unit.revision = unit
					.revision
					.checked_add(1)
					.filter(|v| *v < i64::MAX)
					.ok_or_else(|| Error::Invalid("memory unit revision exhausted".into()))?;
				unit.updated_at = now;
				unit.stale = false;
				match change {
					Change::Correct { content, .. } => {
						if matches!(source, MutationSource::Person | MutationSource::Agent)
							&& content
								.evidence
								.iter()
								.any(|evidence| !unit.content.evidence.contains(evidence))
						{
							unit.deletion_marks.clear();
						}
						unit.content = content.clone();
					}
					Change::Delete { .. } => {
						if source == MutationSource::Person && builtin {
							person_deletions.push(unit.clone());
						}
						unit.deleted = true;
						unit.deletion_marks.clear();
						unit.content.text.clear();
						unit.content.mental_model = None;
						unit.content.entities.clear();
						unit.content.links.clear();
						retained = retained
							.checked_sub(1)
							.ok_or_else(|| Error::Invalid("corrupt memory count".into()))?;
					}
					_ => unreachable!(),
				}
				unit
			}
		};
		unit.content = canonical(&unit.content, &mutation.provider);
		if mutation.provider.id == aidash_domain::registry::bindings::memory_defaults::MEMORY_ID
			&& mutation.provider.version
				== aidash_domain::registry::bindings::memory_defaults::VERSION
			&& !unit.deleted
			&& !unit.content.kind.derived()
			&& !unit.content.evidence.iter().any(|evidence| {
				matches!(evidence, Evidence::JournalRange { .. })
					|| (source == MutationSource::VersionedSource
						&& evidence.is_versioned_learning_source())
			}) {
			return Err(Error::Invalid(
				if source == MutationSource::VersionedSource {
					"versioned memory facts require admissible source provenance"
				} else {
					"built-in memory facts require Journal provenance"
				}
				.into(),
			));
		}
		if !unit.deleted {
			units::unexpired(lease, &unit).await?;
			units::current_for_run(
				lease,
				unit.bank.thread,
				&unit.content.evidence,
				bounds.max_graph_visits,
				origin,
			)
			.await?;
			for link in &unit.content.links {
				if mutation.changes.iter().any(|change| {
					matches!(change,
					Change::Add { id, content } if *id == link.target && *id != unit.id
						&& link.revision == 1 && content.verification != Verification::Contradicted)
				}) {
					// Batch-local causal targets are admitted by this same atomic
					// request. A failed target CAS rolls back every source and edge.
					units::authorize(lease, &unit.bank, "memory.read").await?;
					continue;
				}
				let target = units::load(lease, link.target, false)
					.await?
					.ok_or_else(|| Error::Conflict("memory graph target removed".into()))?;
				if target.bank != unit.bank
					|| target.id == unit.id
					|| target.revision != link.revision
					|| !target.visible()
				{
					return Err(Error::Conflict(
						"memory graph target changed or is outside this bank".into(),
					));
				}
				units::authorize(lease, &target.bank, "memory.read").await?;
				units::unexpired(lease, &target).await?;
			}
			for evidence in &unit.content.evidence {
				if matches!(evidence, Evidence::Unit { id: source, .. } if *source == id) {
					return Err(Error::Invalid("a memory unit cannot support itself".into()));
				}
				if let Evidence::Unit { bank: source, .. } = evidence
					&& source != &unit.bank
				{
					return Err(Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::WrongScope,
					));
				}
			}
		}
		if builtin
			&& !unit.deleted
			&& (matches!(change, Change::Add { .. }) || unit.content.kind == Kind::Observation)
		{
			let inherited =
				super::deletion_marks::inherited(lease, &unit, bounds.max_graph_visits).await?;
			for mark in inherited {
				if !unit
					.deletion_marks
					.iter()
					.any(|existing| existing.deleted_unit() == mark.deleted_unit())
				{
					unit.deletion_marks.push(mark);
				}
			}
			if unit.deletion_marks.len() > bounds.max_graph_visits {
				return Err(Error::Conflict(
					"memory deletion impact exceeds its declared bound".into(),
				));
			}
		}
		save_origin(
			lease,
			bank_id,
			&unit,
			mutation.operation_id,
			&actor,
			Some(&mutation.provider),
			origin,
			preloaded_projection.as_ref(),
		)
		.await?;
		if matches!(change, Change::Correct { .. }) {
			super::memory_decay::reactivate(lease, unit.id).await?;
		}
		if unit.content.kind.derived() && !unit.deleted {
			for source in &unit.content.evidence {
				if let Evidence::Unit { id, .. } = source {
					super::memory_decay::reactivate(lease, *id).await?;
				}
			}
		}
		if unit.deleted {
			let removed_by = if source == MutationSource::Person {
				"person"
			} else {
				"automatic"
			};
			let deleted_quote = person_deletions
				.last()
				.filter(|root| root.id == id)
				.map(|root| root.content.text.clone());
			lock_order::execute_update_for(
				lease.tx().as_mut(),
				LockResource::MemoryUnits,
				vec![LockKey::Uuid(id)],
				false,
				|update| {
					update
						.value(Alias::new("removed_by"), removed_by)
						.value(Alias::new("deleted_quote"), deleted_quote)
						.and_where(Expr::col("id").eq(Expr::value(id)));
				},
			)
			.await?;
			super::purge::schedule(lease, bank_id, &unit, &policy.retention).await?;
		}
		super::purge::history(lease, &unit, &policy.retention).await?;
		result.push(unit);
	}
	// The built-in bank evicts least recently updated units atomically. Explicit
	// providers retain their configured rejection behavior.
	if retained > bounds.max_units {
		use aidash_domain::registry::bindings::memory_defaults;
		if mutation.provider.id != memory_defaults::MEMORY_ID
			|| mutation.provider.version != memory_defaults::VERSION
		{
			return Err(Error::Conflict("memory bank storage limit reached".into()));
		}
		// Evicting a Unit that supports an added or corrected Unit would stale
		// the very Unit this request admits, so its support is never a candidate.
		let mut protected: BTreeSet<_> = mutation.changes.iter().map(Change::id).collect();
		for unit in result.iter().filter(|unit| !unit.deleted) {
			protected.extend(supporting_units(lease, unit, bounds.max_graph_visits).await?);
		}
		let needed = retained - bounds.max_units;
		// Every writer of this bank's Units holds the bank for update, as this one
		// does, so the least recently updated ones are chosen without their rows.
		// `units::load` then takes each examined row for update.
		let mut evict_query = Query::select();
		evict_query
			.columns(["id", "revision"].map(Alias::new))
			.from(Alias::new("memory_units"))
			.and_where(Expr::col("bank_id").eq(Expr::value(bank_id)))
			.and_where(Expr::col("deleted").eq(false))
			.order_by(Alias::new("updated_at"), Order::Asc)
			.order_by(Alias::new("id"), Order::Asc)
			.limit(retained as u64);
		let rows = native::query(&evict_query.to_string(PostgresQueryBuilder))
			.fetch_all(&mut **lease.tx())
			.await?;
		let mut changes = Vec::with_capacity(needed);
		for row in rows {
			let id: Uuid = row.try_get("id")?;
			if !protected.contains(&id) {
				let unit = units::require(lease, id, false).await?;
				match units::current_for_run(
					lease,
					mutation.bank.thread,
					&unit.content.evidence,
					bounds.max_graph_visits,
					origin,
				)
				.await
				{
					Ok(()) | Err(Error::Conflict(_)) => {}
					Err(Error::ForbiddenBecause(_)) => continue,
					Err(error) => return Err(error),
				}
				changes.push(Change::Delete {
					id,
					expected_revision: row.try_get("revision")?,
				});
				if changes.len() == needed {
					break;
				}
			}
		}
		if changes.len() != needed {
			return Err(Error::Conflict(
				"memory bank cannot evict protected units".into(),
			));
		}
		let eviction = Mutation {
			operation_id: crate::semantic::native_memory::request_id(
				mutation.operation_id,
				"builtin-eviction",
			)?,
			provider: mutation.provider.clone(),
			bank: mutation.bank.clone(),
			changes,
		};
		Box::pin(mutate_from(
			lease,
			&eviction,
			bounds,
			origin,
			MutationSource::Automatic,
			None,
			checked_eviction_receipt,
			None,
			preloaded_projection,
		))
		.await?;
	}
	for deleted in &person_deletions {
		let digest = deleted_text_digest(&deleted.content.text);
		lock_order::execute_update_for(
			lease.tx().as_mut(),
			LockResource::MemoryUnits,
			vec![LockKey::Uuid(deleted.id)],
			false,
			|update| {
				update
					.value(Alias::new("deleted_text_digest"), digest)
					.and_where(Expr::col("id").eq(Expr::value(deleted.id)))
					.and_where(Expr::col("deleted").eq(true));
			},
		)
		.await?;
		super::deletion_marks::apply(lease, deleted, bounds.max_graph_visits).await?;
	}
	let changed: Vec<Unit> = result
		.iter()
		.filter(|unit| !unchanged.contains(&unit.id))
		.cloned()
		.collect();
	// Admission must leave every source correctable within its pinned impact cap.
	for unit in changed.iter().filter(|unit| !unit.deleted) {
		dependencies::validate_admission(lease, unit, bounds).await?;
	}
	// Impact discovery is bounded and complete before any result may leave the transaction.
	fence_dependents(
		lease,
		mutation.bank.thread,
		&changed,
		mutation.operation_id,
		&actor,
		bounds,
	)
	.await?;
	// A repeated Unit that cites one this batch changed was just fenced: its
	// returned body is no longer current, so the batch fails as a changed
	// write citing the old revision would.
	for id in &unchanged {
		let now = units::require(lease, *id, false).await?;
		let returned = result.iter().find(|unit| unit.id == *id);
		if returned.is_none_or(|unit| unit.revision != now.revision) || now.stale {
			return Err(Error::Conflict(
				"memory unit changed by another change in this batch".into(),
			));
		}
	}
	for unit in &changed {
		if !unit.deleted {
			units::current_for_run(
				lease,
				unit.bank.thread,
				&unit.content.evidence,
				bounds.max_graph_visits,
				origin,
			)
			.await?;
		}
	}
	if !changed.is_empty() {
		bump_bank_locked(lease, &bank_proof).await?;
		super::engine_jobs::changed(
			lease,
			&mutation.bank,
			&mutation.provider,
			&policy,
			&changed,
			origin,
			duty,
		)
		.await?;
	}
	if !person_deletions.is_empty() {
		for unit in result.iter_mut().filter(|unit| !unit.deleted) {
			*unit = units::require(lease, unit.id, false).await?;
		}
	}
	let outcome: Vec<_> = result.iter().map(Unit::evidence).collect();
	super::memory_receipts::reserve(
		lease,
		mutation.operation_id,
		bank_id,
		&digest,
		&outcome,
		now,
	)
	.await?;
	Ok(result)
}

/// `content` as it would be stored: the built-in provider records an
/// unverified fact as `recorded`, and PostgreSQL keeps microseconds, so an
/// incoming time with nanoseconds equals the stored one only once truncated.
/// A changed write stores exactly this, and an identical write compares it.
fn canonical(
	content: &aidash_domain::memory::Content,
	provider: &aidash_domain::registry::EntityRef,
) -> aidash_domain::memory::Content {
	use aidash_domain::registry::bindings::memory_defaults;
	let mut content = content.clone();
	if provider.id == memory_defaults::MEMORY_ID
		&& provider.version == memory_defaults::VERSION
		&& content.verification == Verification::Unverified
	{
		content.verification = Verification::Recorded;
	}
	if let Some(range) = content.occurred.as_mut() {
		range.start = range.start.trunc_subsecs(6);
		range.end = range.end.trunc_subsecs(6);
	}
	content
}

pub(crate) fn content_columns() -> Vec<Alias> {
	[
		"mental_model",
		"text",
		"kind",
		"learning",
		"verification",
		"occurred_start",
		"occurred_end",
		"entities",
		"evidence",
		"links",
	]
	.map(Alias::new)
	.to_vec()
}
fn label<T: serde::Serialize>(value: T) -> Result<String> {
	serde_json::to_value(value)?
		.as_str()
		.map(str::to_owned)
		.ok_or_else(|| Error::Invalid("invalid memory state".into()))
}
pub(crate) fn content_values(content: &Content) -> Result<Vec<SimpleExpr>> {
	Ok(vec![
		Expr::value(
			content
				.mental_model
				.as_ref()
				.map(serde_json::to_value)
				.transpose()?,
		)
		.into(),
		Expr::value(&content.text).into(),
		Expr::value(label(content.kind)?).into(),
		Expr::value(label(content.learning)?).into(),
		Expr::value(label(content.verification)?).into(),
		Expr::value(content.occurred.as_ref().map(|v| v.start.trunc_subsecs(6))).into(),
		Expr::value(content.occurred.as_ref().map(|v| v.end.trunc_subsecs(6))).into(),
		Expr::value(serde_json::to_value(&content.entities)?).into(),
		Expr::value(serde_json::to_value(&content.evidence)?).into(),
		Expr::value(serde_json::to_value(&content.links)?).into(),
	])
}
pub(crate) async fn restore_body(lease: &mut Lease<'_>, bank_id: Uuid, unit: &Unit) -> Result<()> {
	let mut columns = ["id", "bank_id", "revision"].map(Alias::new).to_vec();
	columns.extend(content_columns());
	columns.extend(["learned_at", "updated_at", "deleted", "stale", "tenant"].map(Alias::new));
	let mut select = Query::select();
	select
		.expr(Expr::value(unit.id))
		.expr(Expr::value(bank_id))
		.expr(Expr::value(unit.revision));
	for value in content_values(&unit.content)? {
		select.expr(value);
	}
	select
		.expr(Expr::value(unit.learned_at.trunc_subsecs(6)))
		.expr(Expr::value(unit.updated_at.trunc_subsecs(6)))
		.expr(Expr::value(unit.deleted))
		.expr(Expr::value(unit.stale))
		.expr(Expr::value(unit.bank.tenant.clone()));
	// A restored body keeps no admission record. Treat it as request-scoped so
	// recovery can never widen a fact to a requester who cannot read its source.
	let mut admission = select.clone();
	admission.expr(Expr::value(true));
	let mut admission_columns = columns.clone();
	admission_columns.push(Alias::new("request_scoped"));
	lock_order::queries::execute_insert_late(
		lease.tx().as_mut(),
		LockResource::MemoryUnits,
		LockKey::Uuid(unit.id),
		LockMode::Update,
		|insert| {
			insert
				.columns(admission_columns)
				.from_subquery(admission)
				.on_conflict(
					OnConflict::column(Alias::new("id"))
						.update_columns(columns.iter().skip(2).cloned())
						.to_owned(),
				);
		},
	)
	.await?;
	Ok(())
}
pub(crate) async fn save(
	lease: &mut Lease<'_>,
	bank_id: Uuid,
	unit: &Unit,
	operation: Uuid,
	actor: &str,
	provider: Option<&aidash_domain::registry::EntityRef>,
) -> Result<()> {
	let origin = lease.access().and_then(|access| access.read_run);
	save_origin(
		lease, bank_id, unit, operation, actor, provider, origin, None,
	)
	.await
}
#[allow(clippy::too_many_arguments)]
async fn save_origin(
	lease: &mut Lease<'_>,
	bank_id: Uuid,
	unit: &Unit,
	operation: Uuid,
	actor: &str,
	provider: Option<&aidash_domain::registry::EntityRef>,
	origin: Option<Uuid>,
	preloaded_projection: Option<&PreloadedProjection>,
) -> Result<()> {
	let builtin = super::bank_settings::is_builtin(lease, &unit.bank).await?;
	if !builtin {
		lease.tx().observe_memory(unit)?;
	}
	let mut columns = ["id", "bank_id", "revision"].map(Alias::new).to_vec();
	columns.extend(content_columns());
	columns.extend(["learned_at", "updated_at", "deleted", "stale", "tenant"].map(Alias::new));
	let mut values: Vec<SimpleExpr> = vec![
		Expr::value(unit.id).into(),
		Expr::value(bank_id).into(),
		Expr::value(unit.revision).into(),
	];
	values.extend(content_values(&unit.content)?);
	values.extend([
		Expr::value(unit.learned_at.trunc_subsecs(6)).into(),
		Expr::value(unit.updated_at.trunc_subsecs(6)).into(),
		Expr::value(unit.deleted).into(),
		Expr::value(unit.stale).into(),
		Expr::value(unit.bank.tenant.clone()).into(),
	]);
	let mut select = Query::select();
	for value in &values {
		select.expr(value.clone());
	}
	let mut admission = select.clone();
	admission.expr(Expr::value(builtin));
	let mut admission_columns = columns.clone();
	admission_columns.push(Alias::new("request_scoped"));
	lock_order::queries::execute_insert_late(
		lease.tx().as_mut(),
		LockResource::MemoryUnits,
		LockKey::Uuid(unit.id),
		LockMode::Update,
		|insert| {
			insert
				.columns(admission_columns)
				.from_subquery(admission)
				.on_conflict(
					OnConflict::column(Alias::new("id"))
						.update_columns(columns.iter().skip(2).cloned())
						.to_owned(),
				);
		},
	)
	.await?;
	let encoded_marks = (!unit.deletion_marks.is_empty())
		.then(|| serde_json::to_value(&unit.deletion_marks))
		.transpose()?;
	lock_order::execute_update_for(
		lease.tx().as_mut(),
		LockResource::MemoryUnits,
		vec![LockKey::Uuid(unit.id)],
		false,
		|update| {
			update
				.value(Alias::new("deletion_marks"), encoded_marks)
				.and_where(Expr::col("id").eq(Expr::value(unit.id)));
		},
	)
	.await?;
	columns[0] = Alias::new("unit_id");
	columns.extend(["operation_id", "actor"].map(Alias::new));
	select.expr(Expr::value(operation)).expr(Expr::value(actor));
	native::query(
		&Query::insert()
			.into_table(Alias::new("memory_history"))
			.columns(columns)
			.from_subquery(select)
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut **lease.tx())
	.await?;
	refresh_dependencies(lease, bank_id, unit).await?;
	let max_origins = if !unit.stale && !unit.deleted {
		Some(
			crate::semantic::native_memory::policy(
				lease,
				&unit.bank.tenant,
				provider.ok_or_else(|| {
					Error::Internal("memory unit projection has no provider".into())
				})?,
			)
			.await?
			.bounds
			.max_graph_visits,
		)
	} else {
		None
	};
	super::unit_origins::record(lease, unit, origin, max_origins).await?;
	project_with_preloaded(lease, unit, actor, provider, preloaded_projection).await?;
	Ok(())
}
pub(crate) async fn refresh_dependencies(
	lease: &mut Lease<'_>,
	bank_id: Uuid,
	unit: &Unit,
) -> Result<()> {
	native::query(
		&Query::delete()
			.from_table(Alias::new("memory_dependencies"))
			.and_where(Expr::col("unit_id").eq(Expr::value(unit.id)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut **lease.tx())
	.await?;
	if !unit.deleted {
		let mut dependencies = BTreeSet::new();
		for evidence in unit.content.evidence.iter().collect::<BTreeSet<_>>() {
			let (kind, id, revision) = match evidence {
				// The Run is the revocation root; the range itself is immutable,
				// so its dependency uses a stable sentinel rather than Run CAS.
				Evidence::JournalRange {
					run_id,
					from_seq,
					through_seq,
				} => {
					super::journal_proofs::record(
						lease,
						&unit.bank.tenant,
						*run_id,
						*from_seq,
						*through_seq,
					)
					.await?;
					("run", *run_id, 1)
				}
				Evidence::Publication { id, revision } => {
					let (source, revision) = if unit.stale {
						super::publications::retained_source(lease, *id).await?
					} else {
						super::publications::source(lease, *id, *revision).await?
					};
					("unit", source, revision)
				}
				Evidence::Unit { id, revision, .. } => ("unit", *id, *revision),
				Evidence::Message { id, revision, .. }
				| Evidence::Deliverable { id, revision, .. } => ("message", *id, *revision),
				Evidence::HumanResponse { run_id, .. } | Evidence::ExternalCall { run_id, .. } => {
					("run", *run_id, 1)
				}
				Evidence::DriveFile { file } => ("artifact", file.entry_id, file.version),
				Evidence::Run { id, revision, .. } => ("run", *id, *revision),
			};
			if !dependencies.insert((kind, id, revision)) {
				continue;
			}
			native::query(
				&Query::insert()
					.into_table(Alias::new("memory_dependencies"))
					.columns(
						[
							"unit_id",
							"bank_id",
							"source_kind",
							"source_id",
							"source_revision",
							"tenant",
						]
						.map(Alias::new),
					)
					.from_subquery(
						Query::select()
							.expr(Expr::value(unit.id))
							.expr(Expr::value(bank_id))
							.expr(Expr::value(kind))
							.expr(Expr::value(id))
							.expr(Expr::value(revision))
							.expr(crate::database::scope::tenant_of(
								"memory_banks",
								"id",
								bank_id,
							))
							.to_owned(),
					)
					.to_string(PostgresQueryBuilder),
			)
			.execute(&mut **lease.tx())
			.await?;
		}
	}
	Ok(())
}

/// Search is a disposable projection. Unit CAS above remains the canonical
/// mutation fence; an index-only revision never substitutes for a unit revision.
pub(crate) async fn project(
	lease: &mut Lease<'_>,
	unit: &Unit,
	actor: &str,
	provider: Option<&aidash_domain::registry::EntityRef>,
) -> Result<()> {
	project_with_preloaded(lease, unit, actor, provider, None).await
}

async fn project_with_preloaded(
	lease: &mut Lease<'_>,
	unit: &Unit,
	actor: &str,
	provider: Option<&aidash_domain::registry::EntityRef>,
	preloaded_projection: Option<&PreloadedProjection>,
) -> Result<()> {
	use crate::apps::knowledge::services::core;
	use aidash_domain::semantic::{Source, mutations::Entry};
	let policy_provider = match provider {
		Some(provider) => Some(provider.clone()),
		None => super::bank_settings::get(lease, &unit.bank)
			.await?
			.map(|settings| settings.provider),
	};
	// Built-in Memory embeds with its Thread index only while that index is
	// enabled, and a Unit the index cannot take stays keyword-only instead of
	// failing the memory write (#1123).
	let mut optional = false;
	if let Some(provider) = &policy_provider {
		// Fencing can update a dependent bank whose provider the initiating
		// subject cannot read. This internal projection decision needs only the
		// pinned definition; it must not grant or disclose that definition.
		let entry = crate::apps::registry::models::Definition::read_of(
			&mut **lease.tx(),
			&unit.bank.tenant,
			&provider.id,
			&provider.version,
		)
		.await?;
		if entry.kind != "memory" {
			return Err(Error::Invalid(
				"memory provider definition changed kind".into(),
			));
		}
		let config: ProviderConfig = serde_json::from_value(entry.config)?;
		if config.policy.embedding.is_none() && !config.policy.thread_index_embedding {
			return Ok(());
		}
		optional = config.policy.thread_index_embedding;
	}
	let loaded_index;
	let index = match preloaded_projection {
		Some((Some(index), _)) => index,
		Some((None, _)) => return Ok(()),
		None => {
			let Some(index) = crate::apps::knowledge::models::SemanticIndexe::locked_late(
				lease.tx(),
				unit.bank.thread,
				true,
			)
			.await?
			else {
				return Ok(());
			};
			loaded_index = index;
			&loaded_index
		}
	};
	let spec = index.configuration()?;
	let loaded_prior;
	let prior: Option<&core::Entry> =
		match preloaded_projection.and_then(|(_, entries)| entries.get(&unit.id)) {
			Some(prior) => prior.as_ref(),
			None => {
				let mut entry_query = Query::select();
				entry_query
					.column(ColumnRef::Asterisk)
					.from(Alias::new("semantic_entries"))
					.and_where(Expr::col("id").eq(Expr::value(unit.id)));
				let keys = vec![LockKey::Uuid(unit.id)];
				let behavior = lock_order::late(lease.tx(), LockResource::SemanticEntries, &keys);
				loaded_prior = lock_order::queries::query_optional_as(
					lease.tx().as_mut(),
					LockResource::SemanticEntries,
					keys,
					LockMode::Update,
					behavior,
					entry_query,
				)
				.await?;
				loaded_prior.as_ref()
			}
		};
	// A deletion or revocation always reaches an existing projection; only a
	// new or changed visible Unit waits for an enabled index.
	if optional && !spec.enabled && (prior.is_none() || unit.visible()) {
		return Ok(());
	}
	if let Some(prior) = &prior {
		if prior.thread_id != unit.bank.thread
			|| serde_json::from_value::<Source>(prior.source.clone())?
				!= (Source::Unit { id: unit.id })
		{
			return Err(Error::Conflict(
				"memory search projection identity is already in use".into(),
			));
		}
	} else if !unit.deleted {
		let count: i64 = native::query_scalar(
			&Query::select()
				.expr(Func::count(Expr::col(ColumnRef::Asterisk).into()))
				.from(Alias::new("semantic_entries"))
				.and_where(Expr::col("thread_id").eq(Expr::value(unit.bank.thread)))
				.and_where(Expr::col("deleted").eq(false))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_one(&mut **lease.tx())
		.await?;
		if count >= spec.max_sources as i64 {
			if optional {
				return Ok(());
			}
			return Err(Error::Conflict("Thread search source limit reached".into()));
		}
	}
	// A built-in Unit the index cannot take is withdrawn from it rather than
	// left at an older revision; it stays reachable by keyword.
	let mut withdrawn = false;
	if unit.visible()
		&& let Err(error) = aidash_domain::semantic::indexing::validate_text(
			&unit.content.text,
			spec.max_input_bytes,
		) {
		if !optional {
			return Err(error.into());
		}
		if prior.is_none() {
			return Ok(());
		}
		withdrawn = true;
	}
	let revision = prior.as_ref().map_or(Ok(1), |old| {
		old.revision
			.checked_add(1)
			.filter(|v| *v < i64::MAX)
			.ok_or_else(|| Error::Invalid("memory projection revision exhausted".into()))
	})?;
	let state = if unit.deleted {
		"DELETED"
	} else if !unit.visible() || withdrawn {
		"REVOKED"
	} else {
		"PENDING"
	};
	let now = Utc::now();
	let origin =
		super::unit_origins::load(lease, unit.id)
			.await?
			.ok_or(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotVisible,
			))?;
	if origin.revision != unit.revision {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::AuthorityChanged,
		));
	}
	let saved = serde_json::to_value(origin.authority)?;
	let provider = provider
		.map(serde_json::to_value)
		.transpose()?
		.or_else(|| {
			prior
				.as_ref()
				.and_then(|entry| entry.metadata.get("provider").cloned())
		})
		.ok_or_else(|| Error::Conflict("memory projection requires a pinned provider".into()))?;
	let entry = Entry {
		id: unit.id,
		thread_id: unit.bank.thread,
		key: format!("memory-unit:{}", unit.id),
		source: serde_json::to_value(Source::Unit { id: unit.id })?,
		agent: unit.bank.participant.map(|id| format!("participant:{id}")),
		metadata: serde_json::json!({
			"unit_revision": unit.revision,
			"bank": unit.bank,
			"provider": provider,
			"thread_index_embedding": optional,
		}),
		revision,
		point_id: Uuid::now_v7(),
		index_revision: index.revision,
		deleted: unit.deleted,
		state: state.into(),
		attempts: 0,
		last_error: None,
		created_by: prior
			.as_ref()
			.map_or(actor.to_owned(), |old| old.created_by.clone()),
		updated_at: now,
	};
	let values: Vec<(&str, SimpleExpr)> = vec![
		("id", Expr::value(entry.id).into()),
		("thread_id", Expr::value(entry.thread_id).into()),
		("key", Expr::value(&entry.key).into()),
		("source", Expr::value(entry.source.clone()).into()),
		("agent", Expr::value(entry.agent.clone()).into()),
		("metadata", Expr::value(entry.metadata.clone()).into()),
		("revision", Expr::value(entry.revision).into()),
		("point_id", Expr::value(entry.point_id).into()),
		("index_revision", Expr::value(entry.index_revision).into()),
		("deleted", Expr::value(entry.deleted).into()),
		("state", Expr::value(&entry.state).into()),
		("attempts", Expr::value(0_i32).into()),
		("last_error", Expr::value(Option::<String>::None).into()),
		("created_by", Expr::value(&entry.created_by).into()),
		("authority", Expr::value(saved).into()),
		("updated_at", Expr::value(now).into()),
		("next_attempt", Expr::value(now).into()),
		("tenant", Expr::value(unit.bank.tenant.clone()).into()),
	];
	let columns: Vec<_> = values.iter().map(|(name, _)| Alias::new(*name)).collect();
	let mut select = Query::select();
	for (_, value) in values {
		select.expr(value);
	}
	native::query(
		&Query::insert()
			.into_table(Alias::new("semantic_entries"))
			.columns(columns.clone())
			.from_subquery(select)
			.on_conflict(
				OnConflict::column(Alias::new("id"))
					.update_columns(columns.iter().skip(3).cloned())
					.to_owned(),
			)
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut **lease.tx())
	.await?;
	let projection: core::Entry = entry.into();
	super::storage::schedule_point(lease.tx(), &projection, &index.collection).await?;
	super::storage::history(
		lease.tx(),
		unit.bank.thread,
		Some(unit.id),
		revision,
		state,
		"native unit revision projected",
	)
	.await?;
	Ok(())
}
/// Built-in Units admitted or changed while their Thread index was missing or
/// disabled enter it now, under the authority of the person configuring it (#1123).
/// Units the index cannot take stay keyword-only, as in [`project`].
pub(crate) async fn backfill_builtin(lease: &mut Lease<'_>, thread: Uuid) -> Result<()> {
	use aidash_domain::registry::bindings::memory_defaults;
	let actor = lease.principal();
	let ids: Vec<Uuid> = native::query_scalar(
		&Query::select()
			.column(("u", "id"))
			.from_as(Alias::new("memory_units"), Alias::new("u"))
			.inner_join(
				Alias::new("memory_banks"),
				Expr::col(("u", "bank_id")).equals(("memory_banks", "id")),
			)
			.inner_join(
				Alias::new("memory_bank_settings"),
				Expr::col(("u", "bank_id")).equals(("memory_bank_settings", "bank_id")),
			)
			.and_where(Expr::col(("memory_banks", "thread_id")).eq(Expr::value(thread)))
			.and_where(
				Expr::col(("memory_bank_settings", "provider_id")).eq(memory_defaults::MEMORY_ID),
			)
			.and_where(
				Expr::col(("memory_bank_settings", "provider_version"))
					.eq(memory_defaults::VERSION),
			)
			.and_where(Expr::col(("u", "deleted")).eq(false))
			.order_by(("u", "id"), Order::Asc)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_all(&mut **lease.tx())
	.await?;
	let provider = aidash_domain::registry::EntityRef {
		id: memory_defaults::MEMORY_ID.into(),
		version: memory_defaults::VERSION.into(),
	};
	for id in ids {
		let Some(unit) = units::load(lease, id, false).await? else {
			continue;
		};
		if !unit.visible() {
			continue;
		}
		// Re-project a Unit with no live projection, or one left at an older
		// revision while the index was disabled or could not take it.
		let current: Option<serde_json::Value> = native::query_scalar(
			&Query::select()
				.column(Alias::new("metadata"))
				.from(Alias::new("semantic_entries"))
				.and_where(Expr::col("id").eq(Expr::value(id)))
				.and_where(Expr::col("deleted").eq(false))
				.and_where(Expr::col("state").ne("REVOKED"))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(&mut **lease.tx())
		.await?;
		if current.is_some_and(|metadata| metadata["unit_revision"].as_i64() == Some(unit.revision))
		{
			continue;
		}
		project(lease, &unit, &actor, Some(&provider)).await?;
	}
	Ok(())
}
pub(crate) async fn bump_bank_locked(
	lease: &mut Lease<'_>,
	proof: &HeldProof<lock_order::MemoryBanks, lock_order::Update>,
) -> Result<()> {
	let id = proof.id();
	proof.require::<lock_order::Update>(lease.tx(), id)?;
	lock_order::execute_update_for(
		lease.tx().as_mut(),
		LockResource::MemoryBanks,
		vec![LockKey::Uuid(id)],
		false,
		|update| {
			update
				.value_expr(Alias::new("revision"), Expr::col("revision").add(1_i64))
				.and_where(Expr::col("id").eq(Expr::value(id)));
		},
	)
	.await?;
	Ok(())
}
/// Every Unit that transitively supports `unit`, following the same edges as
/// [`units::current_for_run`]: Unit evidence, a Publication's source Unit and
/// the Units a Run evidence read. It visits at most `max_visits` evidence
/// entries, the bound admission's provenance check already passed.
async fn supporting_units(
	lease: &mut Lease<'_>,
	unit: &Unit,
	max_visits: usize,
) -> Result<BTreeSet<Uuid>> {
	let mut pending: VecDeque<Evidence> = unit.content.evidence.iter().cloned().collect();
	let mut support = BTreeSet::new();
	let mut visits = 0_usize;
	while let Some(evidence) = pending.pop_front() {
		visits += 1;
		if visits > max_visits {
			return Err(Error::Invalid(
				"memory evidence traversal exceeds its bound".into(),
			));
		}
		let id = match evidence {
			Evidence::Unit { id, .. } => id,
			Evidence::Publication { id, revision } => {
				super::publications::source(lease, id, revision).await?.0
			}
			Evidence::Run { id, .. } => {
				let reads = native::query(
					&Query::select()
						.column(Alias::new("unit_id"))
						.from(Alias::new("memory_run_reads"))
						.and_where(Expr::col("run_id").eq(Expr::value(id)))
						.limit(max_visits as u64 + 1)
						.to_string(PostgresQueryBuilder),
				)
				.fetch_all(&mut **lease.tx())
				.await?;
				for read in reads {
					if let Some(source) =
						units::load(lease, read.try_get("unit_id")?, false).await?
					{
						pending.push_back(source.evidence());
					}
				}
				continue;
			}
			_ => continue,
		};
		if !support.insert(id) {
			continue;
		}
		if let Some(source) = units::load(lease, id, false).await? {
			pending.extend(source.content.evidence);
		}
	}
	Ok(support)
}
/// The bank a Unit is stored in.
async fn unit_bank(lease: &mut Lease<'_>, unit: Uuid) -> Result<Option<Uuid>> {
	native::query_scalar(
		&Query::select()
			.column(Alias::new("bank_id"))
			.from(Alias::new("memory_units"))
			.and_where(Expr::col("id").eq(Expr::value(unit)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **lease.tx())
	.await
}

/// Take banks for update before anything reads their Units: reading one shares
/// its bank, and a held lock is never strengthened. The settings come first,
/// when no one else holds them, because the banks' maintenance is rescheduled.
/// Banks that precede a held lock are refused rather than waited for.
async fn claim_banks(lease: &mut Lease<'_>, banks: BTreeSet<Uuid>) -> Result<()> {
	let mut wanted = Vec::new();
	for bank in banks {
		let key = LockKey::Uuid(bank);
		if lock_order::is_held(
			lease.tx(),
			LockResource::MemoryBanks,
			&key,
			LockMode::Update,
		) {
			continue;
		}
		if !lock_order::is_held(
			lease.tx(),
			LockResource::MemoryBankSettings,
			&key,
			LockMode::KeyShare,
		) {
			super::bank_settings::try_lock_for_update_skip_locked(lease, bank).await?;
		}
		wanted.push(bank);
	}
	if wanted.is_empty() {
		return Ok(());
	}
	let ids = lock_order::SortedIds::new(wanted);
	let keys: Vec<LockKey> = ids.iter().copied().map(LockKey::Uuid).collect();
	let mut query = Query::select();
	query
		.column(Alias::new("id"))
		.from(Alias::new("memory_banks"))
		.and_where(Expr::col("id").is_in(ids.iter().copied().map(Expr::value)))
		.order_by(Alias::new("id"), Order::Asc);
	let behavior = lock_order::late(lease.tx(), LockResource::MemoryBanks, &keys);
	lock_order::locked_ids(
		lease.tx().as_mut(),
		LockResource::MemoryBanks,
		keys,
		LockMode::Update,
		behavior,
		query,
		"id",
	)
	.await?;
	Ok(())
}

/// Take the mutation's bank together with every other bank whose Units its
/// changes make stale, such as one a changed Unit was published to. Checking a
/// change reads Units, and those reads would only share these banks. The Thread
/// is held, so the dependents found here are the ones `fence_dependents` meets.
async fn claim_affected_banks(
	lease: &mut Lease<'_>,
	own: Uuid,
	mutation: &Mutation,
	bounds: &Bounds,
) -> Result<()> {
	let mut level: BTreeSet<Uuid> = mutation
		.changes
		.iter()
		.filter(|change| !matches!(change, Change::Add { .. }))
		.map(Change::id)
		.collect();
	let cap = bounds.max_graph_visits.saturating_mul(level.len());
	let mut seen = level.clone();
	let mut banks = BTreeSet::from([own]);
	// `fence_dependents` reports an impact beyond the bound; here it only ends
	// the search.
	while !level.is_empty() && seen.len() <= cap {
		let rows = native::query(
			&Query::select()
				.distinct()
				.columns([("d", "unit_id"), ("memory_units", "bank_id")])
				.from_as(Alias::new("memory_dependencies"), Alias::new("d"))
				.inner_join(
					Alias::new("memory_units"),
					Expr::col(("d", "unit_id")).equals(("memory_units", "id")),
				)
				.and_where(Expr::col(("d", "source_kind")).eq("unit"))
				.and_where(
					Expr::col(("d", "source_id")).is_in(level.iter().copied().map(Expr::value)),
				)
				.and_where(Expr::col(("memory_units", "deleted")).eq(false))
				.and_where(Expr::col(("memory_units", "stale")).eq(false))
				.order_by(("d", "unit_id"), Order::Asc)
				.limit(cap as u64 + 1)
				.to_string(PostgresQueryBuilder),
		)
		.fetch_all(&mut **lease.tx())
		.await?;
		level = BTreeSet::new();
		for row in rows {
			let unit: Uuid = row.try_get("unit_id")?;
			if seen.insert(unit) {
				level.insert(unit);
				banks.insert(row.try_get("bank_id")?);
			}
		}
	}
	if banks.len() == 1 {
		return Ok(());
	}
	claim_banks(lease, banks).await
}

async fn fence_dependents(
	lease: &mut Lease<'_>,
	thread: Uuid,
	changed: &[Unit],
	operation: Uuid,
	actor: &str,
	bounds: &Bounds,
) -> Result<()> {
	// Each changed root gets its declared traversal budget; a batch is bounded
	// by max_candidates * max_graph_visits rather than consuming one shared cap.
	let mut fenced: BTreeSet<_> = changed.iter().map(|unit| unit.id).collect();
	for root in changed {
		let mut pending = VecDeque::from([root.id]);
		let mut seen = BTreeSet::from([root.id]);
		while let Some(id) = pending.pop_front() {
			let rows = dependencies::dependents(lease, id, bounds.max_graph_visits).await?;
			let source = units::require(lease, id, false).await?;
			for row in rows {
				if row.try_get::<i64>("source_revision")? == source.revision && source.visible() {
					continue;
				}
				let dependent: Uuid = row.try_get("unit_id")?;
				if !seen.insert(dependent) {
					continue;
				}
				if seen.len() > bounds.max_graph_visits {
					return Err(Error::Conflict(
						"memory change impact exceeds its declared bound".into(),
					));
				}
				if !fenced.insert(dependent) {
					continue;
				}
				let bank = unit_bank(lease, dependent)
					.await?
					.ok_or(Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::NotVisible,
					))?;
				claim_banks(lease, BTreeSet::from([bank])).await?;
				let mut unit = units::require(lease, dependent, true).await?;
				if unit.bank.thread != thread {
					return Err(Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::WrongScope,
					));
				}
				unit.stale = true;
				unit.revision = unit
					.revision
					.checked_add(1)
					.filter(|revision| *revision < i64::MAX)
					.ok_or_else(|| Error::Conflict("memory unit revision exhausted".into()))?;
				unit.updated_at = Utc::now();
				let dep_proof = lock_order::lock_one_held::<
					lock_order::MemoryBanks,
					lock_order::Update,
				>(lease.tx(), bank)
				.await?
				.ok_or(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotVisible,
				))?;
				save(lease, bank, &unit, operation, actor, None).await?;
				bump_bank_locked(lease, &dep_proof).await?;
				super::bank_settings::schedule_maintenance(lease, bank, Utc::now()).await?;
				pending.push_back(unit.id);
			}
		}
	}
	Ok(())
}

/// Take the sources behind a bank's live Units, and behind `extra`, before the
/// bank itself: a memory operation checks them while it holds the bank. Returns
/// the Runs among them, for [`units::prelock_run_bindings`].
pub(crate) async fn prelock_bank_sources(
	lease: &mut Lease<'_>,
	bank: &Bank,
	extra: &[Evidence],
	reader: Option<Uuid>,
) -> Result<BTreeSet<Uuid>> {
	let mut seeds = extra.to_vec();
	if let Some(id) = bank_id(lease, bank, false).await? {
		let rows = native::query(
			&Query::select()
				.column(Alias::new("evidence"))
				.from(Alias::new("memory_units"))
				.and_where(Expr::col("bank_id").eq(Expr::value(id)))
				.and_where(Expr::col("deleted").eq(false))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_all(&mut **lease.tx())
		.await?;
		for row in rows {
			seeds.extend(row.try_get::<Vec<Evidence>>("evidence")?);
		}
	}
	units::prelock_evidence_sources(lease, bank.thread, &seeds, reader).await
}

/// Take a bank for a change before anything reads it: its settings when no one
/// else holds them, then the bank for update. A held lock is never strengthened,
/// so this comes before the authorization that would share the bank.
pub(crate) async fn claim_bank_by_id(lease: &mut Lease<'_>, id: Uuid) -> Result<()> {
	if !lock_order::is_held(
		lease.tx(),
		LockResource::MemoryBankSettings,
		&LockKey::Uuid(id),
		LockMode::KeyShare,
	) {
		if super::bank_settings::is_unset(lease, id).await? {
			super::bank_settings::lock_for_update(lease, id).await?;
		} else {
			super::bank_settings::try_lock_for_update_skip_locked(lease, id).await?;
		}
	}
	let _ = super::bank_settings::get_by_id(lease, id).await?;
	lock_order::lock_one_held::<lock_order::MemoryBanks, lock_order::Update>(lease.tx(), id)
		.await?
		.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotVisible,
		))?;
	Ok(())
}

/// What work on `bank` meets later, in order: the sources behind its Units and
/// behind `extra`, its settings, and the bank itself, for update when the work
/// `writes`. The caller holds the Thread, and calls this before it authorizes.
pub(crate) async fn hold_bank(
	lease: &mut Lease<'_>,
	bank: &Bank,
	extra: &[Evidence],
	reader: Option<Uuid>,
	writes: bool,
) -> Result<()> {
	let binding_runs = prelock_bank_sources(lease, bank, extra, reader).await?;
	let Some(id) = bank_id(lease, bank, false).await? else {
		return Ok(());
	};
	if writes {
		claim_bank_by_id(lease, id).await?;
	}
	let _ = super::bank_settings::get_by_id(lease, id).await?;
	let mut bank_query = Query::select();
	bank_query
		.column(Alias::new("id"))
		.from(Alias::new("memory_banks"))
		.and_where(Expr::col(Alias::new("id")).eq(Expr::value(id)));
	let _ = lock_order::queries::gateway_select_optional(
		lease.tx(),
		bank_query,
		GatewayLock::Bank(id).late(),
	)
	.await?;
	let participants = bank.participant.into_iter().collect();
	units::prelock_run_bindings(lease, &binding_runs, &participants).await
}

/// Take the Thread's index and the projections of `ids` before their Units, for
/// the graph and diversification that read vectors after the snapshot.
async fn hold_projections(
	lease: &mut Lease<'_>,
	bank: &Bank,
	bank_id: Uuid,
	ids: &[Uuid],
) -> Result<()> {
	if ids.is_empty() {
		return Ok(());
	}
	let Some(settings) = super::bank_settings::get(lease, bank).await? else {
		return Ok(());
	};
	// Only the pinned definition decides this, so it needs no reader's grant.
	let entry = crate::apps::registry::models::Definition::read_of(
		&mut **lease.tx(),
		&bank.tenant,
		&settings.provider.id,
		&settings.provider.version,
	)
	.await?;
	let config: ProviderConfig = serde_json::from_value(entry.config)?;
	if config.policy.embedding.is_none() && !config.policy.thread_index_embedding {
		return Ok(());
	}
	// A writer reindexes what it changes, so it takes them for update at once.
	let exclusive = lock_order::is_held(
		lease.tx(),
		LockResource::MemoryBanks,
		&LockKey::Uuid(bank_id),
		LockMode::Update,
	);
	if crate::apps::knowledge::models::SemanticIndexe::locked_late(
		lease.tx(),
		bank.thread,
		exclusive,
	)
	.await?
	.is_none()
	{
		return Ok(());
	}
	let ids: lock_order::SortedIds<Uuid> = ids.iter().copied().collect();
	let keys: Vec<LockKey> = ids.iter().copied().map(LockKey::Uuid).collect();
	let mut query = Query::select();
	query
		.column(Alias::new("id"))
		.from(Alias::new("semantic_entries"))
		.and_where(Expr::col("id").is_in(ids.iter().copied().map(Expr::value)))
		.order_by(Alias::new("id"), Order::Asc);
	let mode = if exclusive {
		LockMode::Update
	} else {
		LockMode::Share
	};
	let behavior = lock_order::late(lease.tx(), LockResource::SemanticEntries, &keys);
	lock_order::query_all(
		lease.tx().as_mut(),
		LockResource::SemanticEntries,
		keys,
		mode,
		behavior,
		query,
		None,
		Some("id"),
	)
	.await?;
	Ok(())
}

pub(crate) async fn list(
	lease: &mut Lease<'_>,
	bank: &Bank,
	limit: usize,
	max_graph_visits: usize,
) -> Result<Vec<Unit>> {
	list_mode(lease, bank, limit, max_graph_visits, ListMode::All).await
}

#[derive(Clone, Copy)]
pub(crate) enum ListMode {
	All,
	Recall,
	Dormant,
}

pub(crate) async fn list_mode(
	lease: &mut Lease<'_>,
	bank: &Bank,
	limit: usize,
	max_graph_visits: usize,
	mode: ListMode,
) -> Result<Vec<Unit>> {
	lock_thread(lease, bank.thread, false).await?;
	hold_bank(lease, bank, &[], None, false).await?;
	units::authorize(lease, bank, "memory.read").await?;
	if matches!(mode, ListMode::Dormant) {
		units::authorize(lease, bank, "memory.read_dormant").await?;
	}
	let Some(bank_id) = bank_id(lease, bank, false).await? else {
		return Ok(Vec::new());
	};
	let mut query = Query::select();
	query
		.column(Alias::new("id"))
		.from(Alias::new("memory_units"))
		.and_where(Expr::col("bank_id").eq(Expr::value(bank_id)))
		.and_where(Expr::col("deleted").eq(false))
		.and_where(Expr::col("stale").eq(false))
		.and_where(Expr::col("verification").ne("contradicted"))
		.order_by(Alias::new("id"), Order::Asc)
		.limit(limit as u64 + 1);
	if !matches!(mode, ListMode::All) {
		let settings = super::bank_settings::require(lease, bank).await?;
		let policy =
			crate::semantic::native_memory::policy(lease, &bank.tenant, &settings.provider).await?;
		if policy.decay.as_ref().is_some_and(|d| d.dormancy.is_some()) {
			let dormant = super::memory_decay::dormant_filter(bank_id, &settings.provider)?;
			if matches!(mode, ListMode::Dormant) {
				query.and_where(Expr::col("id").in_subquery(dormant));
			} else {
				query.and_where(Expr::col("id").not_in_subquery(dormant));
			}
		} else if matches!(mode, ListMode::Dormant) {
			return Ok(Vec::new());
		}
	}
	let ids: Vec<Uuid> = native::query_scalar(&query.to_string(PostgresQueryBuilder))
		.scalar_all(&mut **lease.tx())
		.await?;
	if ids.len() > limit {
		return Err(Error::Conflict(
			"memory snapshot exceeds its declared bound".into(),
		));
	}
	hold_projections(lease, bank, bank_id, &ids).await?;
	load_snapshot(lease, bank, &ids, max_graph_visits).await
}

async fn load_snapshot(
	lease: &mut Lease<'_>,
	bank: &Bank,
	ids: &[Uuid],
	max_graph_visits: usize,
) -> Result<Vec<Unit>> {
	let mut result = Vec::new();
	for &id in ids {
		lease.begin_row();
		let unit = units::require(lease, id, false).await?;
		let current = async {
			units::unexpired(lease, &unit).await?;
			super::deletion_marks::require_read(lease, &unit).await?;
			units::current(lease, bank.thread, &unit.content.evidence, max_graph_visits).await
		}
		.await;
		match current {
			Err(Error::Conflict(_) | Error::ForbiddenBecause(_)) => {
				// A unit whose support a Node did not confirm is left out and
				// counted; one that was refused or has changed is not (#770).
				if let Some(node) = lease.take_row_silence() {
					lease.leave_out(
						&node,
						aidash_domain::unconfirmed::Kind::MemoryUnit,
						bank.thread,
					);
				}
				continue;
			}
			// A source read that names the silent Node as an error is the same
			// silence, and must not fail the whole list (#751).
			Err(Error::NodeUnreachable { node, .. }) => {
				lease.leave_out(
					&node,
					aidash_domain::unconfirmed::Kind::MemoryUnit,
					bank.thread,
				);
				continue;
			}
			result => result?,
		}
		result.push(unit);
	}
	Ok(result)
}

/// Classify both recall partitions in one PostgreSQL statement snapshot. Source
/// hydration may overlap retention changes, but cannot change captured membership.
pub(crate) async fn recall_including_dormant(
	lease: &mut Lease<'_>,
	bank: &Bank,
	limit: usize,
	max_graph_visits: usize,
) -> Result<(Vec<Unit>, Vec<Unit>)> {
	lock_thread(lease, bank.thread, false).await?;
	hold_bank(lease, bank, &[], None, false).await?;
	units::authorize(lease, bank, "memory.read").await?;
	units::authorize(lease, bank, "memory.read_dormant").await?;
	let Some(bank_id) = bank_id(lease, bank, false).await? else {
		return Ok((Vec::new(), Vec::new()));
	};
	let settings = super::bank_settings::require(lease, bank).await?;
	let policy =
		crate::semantic::native_memory::policy(lease, &bank.tenant, &settings.provider).await?;
	let dormant = if policy
		.decay
		.as_ref()
		.is_some_and(|decay| decay.dormancy.is_some())
	{
		Expr::col("id").in_subquery(super::memory_decay::dormant_filter(
			bank_id,
			&settings.provider,
		)?)
	} else {
		Expr::value(false)
	};
	let total_limit = limit
		.checked_mul(2)
		.and_then(|value| value.checked_add(1))
		.ok_or_else(|| Error::Invalid("memory snapshot bound overflow".into()))?;
	let rows = native::query(
		&Query::select()
			.column(Alias::new("id"))
			.expr_as(dormant, Alias::new("dormant"))
			.from(Alias::new("memory_units"))
			.and_where(Expr::col("bank_id").eq(Expr::value(bank_id)))
			.and_where(Expr::col("deleted").eq(false))
			.and_where(Expr::col("stale").eq(false))
			.and_where(Expr::col("verification").ne("contradicted"))
			.order_by(Alias::new("id"), Order::Asc)
			.limit(total_limit as u64)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(&mut **lease.tx())
	.await?;
	let mut active = Vec::new();
	let mut dormant = Vec::new();
	for row in rows {
		let partition = if row.try_get::<bool>("dormant")? {
			&mut dormant
		} else {
			&mut active
		};
		partition.push(row.try_get::<Uuid>("id")?);
		if partition.len() > limit {
			return Err(Error::Conflict(
				"memory snapshot exceeds its declared bound".into(),
			));
		}
	}
	let ids: Vec<Uuid> = active.iter().chain(&dormant).copied().collect();
	hold_projections(lease, bank, bank_id, &ids).await?;
	Ok((
		load_snapshot(lease, bank, &active, max_graph_visits).await?,
		load_snapshot(lease, bank, &dormant, max_graph_visits).await?,
	))
}

pub(crate) async fn keyword(
	lease: &mut Lease<'_>,
	bank: &Bank,
	query: KeywordQuery<'_>,
	allowed: &[Uuid],
	limit: usize,
) -> Result<Vec<(Uuid, i32)>> {
	if allowed.is_empty() {
		return Ok(Vec::new());
	}
	let bank_id = require_bank_id(lease, bank).await?;
	let (expression, matched_terms, score) = match query {
		KeywordQuery::Text(text) => (
			SimpleExpr::CustomWithExpr(
				"? &@~ ?".into(),
				vec![Expr::col("text").into(), Expr::value(text).into()],
			),
			Expr::value(0),
			Expr::cust("pgroonga_score(tableoid, ctid)"),
		),
		KeywordQuery::Any(terms) => {
			if terms.is_empty() {
				return Ok(Vec::new());
			}
			let keywords = Expr::value(Value::Array(
				ArrayType::String,
				Some(Box::new(terms.iter().copied().map(Value::from).collect())),
			));
			// Each distinct term contributes once even when its text repeats.
			let matched_terms = terms.iter().fold(Expr::value(0), |score, term| {
				let matched = SimpleExpr::CustomWithExpr(
					"? &@ ?".into(),
					vec![Expr::col("text").into(), Expr::value(*term).into()],
				);
				score
					.add(Expr::case().when(matched, 1).else_result(0))
					.into()
			});
			(
				// PGroonga interprets each array element as a literal keyword.
				SimpleExpr::CustomWithExpr(
					"? &@| ?::text[]".into(),
					vec![Expr::col("text").into(), keywords.into()],
				),
				matched_terms,
				Expr::col("matched_terms"),
			)
		}
	};
	let rows = native::query(
		&Query::select()
			.column(Alias::new("id"))
			.expr_as(matched_terms, Alias::new("matched_terms"))
			.from(Alias::new("memory_units"))
			.and_where(Expr::col("bank_id").eq(Expr::value(bank_id)))
			.and_where(Expr::col("id").is_in(allowed.iter().copied().map(Expr::value)))
			.and_where(expression)
			.and_where(Expr::col("deleted").eq(false))
			.and_where(Expr::col("stale").eq(false))
			.order_by_expr(Expr::col("deletion_marks").is_not_null(), Order::Asc)
			.order_by_expr(score, Order::Desc)
			.order_by(Alias::new("id"), Order::Asc)
			.limit(limit as u64)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(&mut **lease.tx())
	.await?;
	rows.into_iter()
		.map(|row| Ok((row.try_get("id")?, row.try_get("matched_terms")?)))
		.collect()
}

/// Negative identities and audit receipts have an explicit finite bank capacity.
pub(crate) async fn record_capacity(
	lease: &mut Lease<'_>,
	bank: uuid::Uuid,
	table: &str,
	limit: usize,
) -> Result<()> {
	let count: i64 = native::query_scalar(
		&Query::select()
			.expr(Func::count(Expr::col("bank_id").into()))
			.from(Alias::new(table))
			.and_where(Expr::col("bank_id").eq(Expr::value(bank)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut **lease.tx())
	.await?;
	if count >= limit as i64 {
		return Err(Error::Conflict(
			"memory audit record capacity reached".into(),
		));
	}
	Ok(())
}
