//! A bank pins its Registry policy; callers cannot substitute larger read/storage caps.
//! A keyword-only policy needs no Thread index. Switching a nonempty indexed
//! bank to keyword-only is refused until its old projections have been retired.
//! The canonical built-in provider uses PostgreSQL keyword, temporal and link
//! search without a semantic index or recovery ledger. Its ordinary database
//! backup/restore has no independent anti-rollback fence; every read still checks
//! current source authority. Explicit providers retain the recovery fence.
//! The default bounds are 64 live Units, 32 candidates, 8 recall results,
//! 8192 bytes per Unit, 16384 input bytes, 16 entities/evidence/links per Unit,
//! 3 graph hops, 64 graph visits, and 8192 context tokens. A model operation
//! has at most 4 calls, 65536 tokens, 1,000,000 microcurrency, 2 retries, and
//! 180 seconds per call, so a reasoning model's call finishes and a failed
//! attempt can be retried (#1122). Oldest eligible Units are evicted at the live cap;
//! Units that the current Run cannot read are protected from its eviction, so
//! admission fails if too few Units are eligible. Research identities are
//! retained independently of Journal contents to enforce expiry and revocation.
//! 4096 retained identities and 4096 model/receipt records remain separate
//! finite limits. Unit ages are unlimited; candidates, history and model
//! results retain 30 days, backups 7 days, with 8 history versions and purge
//! batches of 128, due after 3600 seconds. A Journal range has at most 10,000
//! entries. Tenant-wide initial recall examines at most 256 banks and returns
//! at most 8 results in 1024 UTF-8-bounded tokens; a larger bank inventory is
//! reported unavailable instead of being truncated. Tenant-wide tool recall
//! uses the same bank and result limits; reflection remains Thread-scoped.
//! Cross-Thread records must have exclusively Journal-range provenance
//! from the same Agent, including every leaf of derived observations.
//! These bounds are for the
//! canonical built-in version; explicit providers retain their own policies.
use super::{access::Lease, native_memory::bank_id};
use crate::database::lock_order::{
	self, GatewayLock, LockKey, LockMode, LockResource, NonBlocking,
};
use crate::{Error, Result, database::native};
use aidash_domain::{memory::Bank, registry::EntityRef};
use reinhardt::query::{
	Alias, ColumnRef, Expr, ExprTrait, Func, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Settings {
	pub provider: EntityRef,
	pub revision: i64,
}

/// [`get`] for a bank the caller names: one without settings reads like a hidden one.
pub(crate) async fn require(lease: &mut Lease<'_>, bank: &Bank) -> Result<Settings> {
	get(lease, bank).await?.ok_or(Error::ForbiddenBecause(
		aidash_domain::ForbiddenReason::NotVisible,
	))
}

pub(crate) async fn get(lease: &mut Lease<'_>, bank: &Bank) -> Result<Option<Settings>> {
	let Some(id) = bank_id(lease, bank, false).await? else {
		return Ok(None);
	};
	get_by_id(lease, id).await
}

pub(crate) async fn get_by_id(lease: &mut Lease<'_>, id: uuid::Uuid) -> Result<Option<Settings>> {
	let mut settings = Query::select();
	settings
		.column(ColumnRef::Asterisk)
		.from(Alias::new("memory_bank_settings"))
		.and_where(Expr::col("bank_id").eq(Expr::value(id)));
	lock_order::queries::gateway_select_optional(
		lease.tx(),
		settings,
		GatewayLock::BankSettings(id).late(),
	)
	.await?
	.map(settings_of)
	.transpose()
}

/// Take a bank's settings for update, waiting for a reader. Only a caller that
/// changes the settings, or finds the bank without any, needs this.
pub(crate) async fn lock_for_update(
	lease: &mut Lease<'_>,
	bank: uuid::Uuid,
) -> Result<Option<Settings>> {
	let mut query = Query::select();
	query
		.column(ColumnRef::Asterisk)
		.from(Alias::new("memory_bank_settings"))
		.and_where(Expr::col("bank_id").eq(Expr::value(bank)));
	let keys = vec![LockKey::Uuid(bank)];
	let behavior = lock_order::late(lease.tx(), LockResource::MemoryBankSettings, &keys);
	lock_order::query_optional(
		lease.tx().as_mut(),
		LockResource::MemoryBankSettings,
		keys,
		LockMode::Update,
		behavior,
		query,
		None,
	)
	.await?
	.map(settings_of)
	.transpose()
}

fn settings_of(row: native::Row) -> Result<Settings> {
	Ok(Settings {
		provider: EntityRef {
			id: row.try_get("provider_id")?,
			version: row.try_get("provider_version")?,
		},
		revision: row.try_get("revision")?,
	})
}

/// Whether the bank's first settings are still to be written. A share lock on
/// the missing row would have to be strengthened to write them.
pub(crate) async fn is_unset(lease: &mut Lease<'_>, bank: uuid::Uuid) -> Result<bool> {
	Ok(native::query(
		&Query::select()
			.column(Alias::new("bank_id"))
			.from(Alias::new("memory_bank_settings"))
			.and_where(Expr::col("bank_id").eq(Expr::value(bank)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut **lease.tx())
	.await?
	.is_none())
}

/// Take what a policy change writes before anything authorizes it, because an
/// authorization shares the settings and the bank. A bank without settings has
/// no row to lock here; [`prepare_set`] then adds the first one without waiting.
pub(crate) async fn claim_for_change(lease: &mut Lease<'_>, bank: &Bank) -> Result<()> {
	let Some(id) = bank_id(lease, bank, false).await? else {
		return Ok(());
	};
	lock_for_update(lease, id).await?;
	lock_order::lock_one_held::<lock_order::MemoryBanks, lock_order::Update>(lease.tx(), id)
		.await?
		.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotVisible,
		))?;
	super::memory_decay::lock_for_update(lease, id).await
}

/// Acquire `memory_bank_settings` for `Update` without waiting (`SKIP LOCKED`),
/// returning `None` if missing or currently held by another transaction.
pub(crate) async fn try_lock_for_update_skip_locked(
	lease: &mut Lease<'_>,
	bank: uuid::Uuid,
) -> Result<Option<Settings>> {
	let mut query = Query::select();
	query
		.column(ColumnRef::Asterisk)
		.from(Alias::new("memory_bank_settings"))
		.and_where(Expr::col("bank_id").eq(Expr::value(bank)));
	lock_order::query_optional(
		lease.tx().as_mut(),
		LockResource::MemoryBankSettings,
		vec![LockKey::Uuid(bank)],
		LockMode::Update,
		Some(NonBlocking::SkipLocked),
		query,
		None,
	)
	.await?
	.map(settings_of)
	.transpose()
}

/// Make the bank's next maintenance due at `at`, unless another transaction holds its
/// settings row. The caller holds the Thread, and a Run start takes the row before the
/// Thread, so waiting here can close a lock cycle (#1450). A skipped bank keeps its
/// due time and is picked up by a later cycle. Returns whether the time was written.
pub(crate) async fn schedule_maintenance(
	lease: &mut Lease<'_>,
	bank: uuid::Uuid,
	at: chrono::DateTime<chrono::Utc>,
) -> Result<bool> {
	let key = LockKey::Uuid(bank);
	if !lock_order::is_held(
		lease.tx(),
		LockResource::MemoryBankSettings,
		&key,
		LockMode::Update,
	) {
		if lock_order::is_held(
			lease.tx(),
			LockResource::MemoryBankSettings,
			&key,
			LockMode::KeyShare,
		) {
			// Avoid upgrading a Share lock already held by this transaction.
			return Ok(false);
		}
		if try_lock_for_update_skip_locked(lease, bank)
			.await?
			.is_none()
		{
			return Ok(false);
		}
	}
	lock_order::execute_update_for(
		lease.tx().as_mut(),
		LockResource::MemoryBankSettings,
		vec![key],
		false,
		|update| {
			update
				.value(Alias::new("next_maintenance"), at)
				.and_where(Expr::col("bank_id").eq(Expr::value(bank)));
		},
	)
	.await?;
	Ok(true)
}

pub(crate) async fn is_builtin(lease: &mut Lease<'_>, bank: &Bank) -> Result<bool> {
	use aidash_domain::registry::bindings::memory_defaults;
	Ok(get(lease, bank).await?.is_some_and(|settings| {
		settings.provider.id == memory_defaults::MEMORY_ID
			&& settings.provider.version == memory_defaults::VERSION
	}))
}
pub(crate) async fn ensure(
	lease: &mut Lease<'_>,
	bank: &Bank,
	provider: &EntityRef,
) -> Result<Settings> {
	if let Some(id) = bank_id(lease, bank, false).await?
		&& !lock_order::is_created(lease.tx(), LockResource::MemoryBanks, &LockKey::Uuid(id))
		&& is_unset(lease, id).await?
	{
		lock_for_update(lease, id).await?;
	}
	if let Some(settings) = get(lease, bank).await? {
		if settings.provider != *provider {
			return Err(Error::Conflict(
				"memory bank policy changed; select its exact Registry version".into(),
			));
		}
		return Ok(settings);
	}
	if bank.participant.is_none() {
		// The bank has no settings yet, so its provider decides whether it is
		// Built-in Memory, which never waits on the external memory engine.
		use aidash_domain::registry::bindings::memory_defaults;
		if provider.id == memory_defaults::MEMORY_ID && provider.version == memory_defaults::VERSION
		{
			super::units::authorize_initial_builtin(lease, bank, "memory.configure").await?;
		} else {
			super::units::authorize(lease, bank, "memory.configure").await?;
		}
	}
	set(lease, bank, provider, 0).await
}
pub(crate) struct PreparedSet {
	bank: Bank,
	id: uuid::Uuid,
	current: Option<Settings>,
	provider: EntityRef,
	revision: i64,
	policy: aidash_domain::memory::Policy,
}

/// Lock the bank's settings/decay rows before higher-rank locks such as
/// `memory_participants`, `semantic_indexes`, or `memory_units`.
pub(crate) async fn prepare_set(
	lease: &mut Lease<'_>,
	bank: &Bank,
	provider: &EntityRef,
	expected: i64,
) -> Result<PreparedSet> {
	let existing_id = bank_id(lease, bank, false).await?;
	let fresh_bank = existing_id.is_some_and(|id| {
		lock_order::is_created(lease.tx(), LockResource::MemoryBanks, &LockKey::Uuid(id))
	});
	let current = match existing_id {
		Some(id) if !fresh_bank => lock_for_update(lease, id).await?,
		_ => None,
	};
	if expected < 0 || current.as_ref().map_or(0, |c| c.revision) != expected {
		return Err(Error::Conflict(
			"observed memory bank policy revision changed".into(),
		));
	}
	let revision = expected
		.checked_add(1)
		.filter(|v| *v < i64::MAX)
		.ok_or_else(|| Error::Invalid("memory bank policy revision exhausted".into()))?;
	let id = match existing_id {
		Some(id) => id,
		None => bank_id(lease, bank, true)
			.await?
			.ok_or_else(|| Error::Internal("memory bank was not created".into()))?,
	};
	let created_bank =
		lock_order::is_created(lease.tx(), LockResource::MemoryBanks, &LockKey::Uuid(id));
	// When the bank already existed without settings, claim the PK slot at
	// rank 2650 before touching higher-rank tables (`memory_participants` 2730,
	// `semantic_indexes` 2740, `memory_units` 2800). Validation errors roll back.
	// A caller that authorized the change first holds the bank already. No lock
	// can be taken on a row that does not exist, so that caller is refused, not
	// made to wait, when another transaction is adding the same row.
	if current.is_none() && !created_bank {
		let now = chrono::Utc::now();
		let added = lock_order::queries::execute_insert_late(
			lease.tx().as_mut(),
			LockResource::MemoryBankSettings,
			LockKey::Uuid(id),
			LockMode::Update,
			|insert| {
				insert
					.columns(
						[
							"bank_id",
							"provider_id",
							"provider_version",
							"revision",
							"next_maintenance",
							"recovery_eligible_at",
							"tenant",
						]
						.map(Alias::new),
					)
					.from_subquery(
						Query::select()
							.expr(Expr::value(id))
							.expr(Expr::value(&provider.id))
							.expr(Expr::value(&provider.version))
							.expr(Expr::value(revision))
							.expr(Expr::value(now))
							.expr(Expr::value(now))
							.expr(Expr::value(bank.tenant.clone()))
							.to_owned(),
					)
					.on_conflict(
						reinhardt::query::OnConflict::column(Alias::new("bank_id"))
							.do_nothing()
							.to_owned(),
					);
			},
		)
		.await?;
		if added == 0 {
			return Err(Error::Conflict(
				"observed memory bank policy revision changed".into(),
			));
		}
	}
	if !created_bank {
		let _ = lock_order::lock_one_held::<lock_order::MemoryBanks, lock_order::Update>(
			lease.tx(),
			id,
		)
		.await?;
		super::memory_decay::lock_for_update(lease, id).await?;
	}
	let policy = crate::semantic::native_memory::policy(lease, &bank.tenant, provider).await?;
	Ok(PreparedSet {
		bank: bank.clone(),
		id,
		current,
		provider: provider.clone(),
		revision,
		policy,
	})
}

pub(crate) async fn set(
	lease: &mut Lease<'_>,
	bank: &Bank,
	provider: &EntityRef,
	expected: i64,
) -> Result<Settings> {
	let prepared = prepare_set(lease, bank, provider, expected).await?;
	apply_set(lease, prepared).await
}

pub(crate) async fn apply_set(lease: &mut Lease<'_>, prepared: PreparedSet) -> Result<Settings> {
	let PreparedSet {
		bank,
		id,
		current,
		provider,
		revision,
		policy,
	} = prepared;
	// Thread mutation locks also cover policy replacement. Tombstones count
	// toward record capacity; every non-deleted row counts toward live capacity.
	// Mutation receipts and model operations remain durable after body retention.
	// Rejection rolls back both settings and any participant update in this lease.
	if let Some(role) = &policy.embedding {
		let index =
			crate::semantic::models::SemanticIndexe::locked_late(lease.tx(), bank.thread, false)
				.await?
				.ok_or_else(|| {
					Error::Conflict("memory banks require an enabled Thread index".into())
				})?;
		let embedding =
			crate::semantic::native_memory::definition(lease, &bank.tenant, role, "embedding")
				.await?;
		let embedding: aidash_domain::semantic::EmbeddingConfig =
			serde_json::from_value(embedding.config)?;
		let configuration = index.configuration()?;
		if !configuration.enabled {
			return Err(Error::Conflict(
				"memory banks require an enabled Thread index".into(),
			));
		}
		if configuration.embedding != embedding {
			return Err(Error::Conflict(
				"memory bank embedding differs from its Thread index".into(),
			));
		}
	}
	let pending: i64 = native::query_scalar(
		&Query::select()
			.expr(Func::count(Expr::col(ColumnRef::Asterisk).into()))
			.from(Alias::new("memory_candidates"))
			.and_where(Expr::col("bank_id").eq(Expr::value(id)))
			.and_where(Expr::col("state").eq("pending"))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut **lease.tx())
	.await?;
	if usize::try_from(pending)
		.ok()
		.is_none_or(|count| count > policy.bounds.max_candidates)
	{
		return Err(Error::Conflict(
			"replacement memory policy is below the pending candidate queue".into(),
		));
	}
	for (table, live_only, cap) in [
		("memory_units", false, policy.retention.max_unit_records),
		("memory_units", true, policy.bounds.max_units),
		(
			"memory_receipts",
			false,
			policy.retention.max_model_operations,
		),
		(
			"memory_model_operations",
			false,
			policy.retention.max_model_operations,
		),
		(
			"memory_candidates",
			false,
			policy.retention.max_model_operations,
		),
		(
			"memory_candidate_reviews",
			false,
			policy.retention.max_model_operations,
		),
		(
			"memory_engine_jobs",
			false,
			policy.retention.max_model_operations,
		),
	] {
		let mut query = Query::select();
		query
			.expr(Func::count(Expr::col(ColumnRef::Asterisk).into()))
			.from(Alias::new(table))
			.and_where(Expr::col("bank_id").eq(Expr::value(id)));
		if live_only {
			query.and_where(Expr::col("deleted").eq(false));
		}
		let count: i64 = native::query_scalar(&query.to_string(PostgresQueryBuilder))
			.scalar_one(&mut **lease.tx())
			.await?;
		if usize::try_from(count).ok().is_none_or(|count| count > cap) {
			return Err(Error::Conflict(
				"replacement memory policy is below existing bank storage".into(),
			));
		}
	}
	let rows = native::query(
		&Query::select()
			.column(ColumnRef::Asterisk)
			.from(Alias::new("memory_units"))
			.and_where(Expr::col("bank_id").eq(Expr::value(id)))
			.and_where(Expr::col("deleted").eq(false))
			.limit(policy.bounds.max_units as u64 + 1)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(&mut **lease.tx())
	.await?;
	let mut unit_ids = Vec::with_capacity(rows.len());
	for row in rows {
		if super::units::content(&row)?
			.validate(&policy.bounds)
			.is_err()
		{
			return Err(Error::Conflict(
				"replacement memory policy is below existing unit content bounds".into(),
			));
		}
		unit_ids.push(row.try_get::<uuid::Uuid>("id")?);
	}
	if let Some(current) = current.as_ref() {
		let previous =
			crate::semantic::native_memory::policy(lease, &bank.tenant, &current.provider).await?;
		// Existing projections belong to the old embedding generation. They must
		// be retired before a keyword-only policy can take over the bank.
		if previous.embedding.is_some() && policy.embedding.is_none() && !unit_ids.is_empty() {
			return Err(Error::Conflict(
				"clear the bank before removing its indexed embedding".into(),
			));
		}
		if previous.thread_index_embedding
			&& policy.embedding.is_none()
			&& !policy.thread_index_embedding
		{
			let sorted_units: lock_order::SortedIds<uuid::Uuid> =
				unit_ids.iter().copied().collect();
			let mut retired = Vec::new();
			if !sorted_units.is_empty() {
				let keys: Vec<String> = sorted_units
					.iter()
					.map(|unit| format!("memory-unit:{unit}"))
					.collect();
				let mut select_entries = Query::select();
				select_entries
					.columns(["id", "revision"].map(Alias::new))
					.from(Alias::new("semantic_entries"))
					.and_where(Expr::col("id").is_in(sorted_units.iter().copied().map(Expr::value)))
					.and_where(Expr::col("thread_id").eq(Expr::value(bank.thread)))
					.and_where(Expr::col("key").is_in(keys))
					.and_where(Expr::col("deleted").eq(false))
					.order_by(Alias::new("id"), reinhardt::query::Order::Asc);
				let entry_keys: Vec<LockKey> =
					sorted_units.iter().copied().map(LockKey::Uuid).collect();
				let behavior =
					lock_order::late(lease.tx(), LockResource::SemanticEntries, &entry_keys);
				let locked_entries = lock_order::query_all(
					lease.tx().as_mut(),
					LockResource::SemanticEntries,
					entry_keys,
					LockMode::Update,
					behavior,
					select_entries,
					None,
					Some("id"),
				)
				.await?;
				let mut retired_ids = Vec::with_capacity(locked_entries.len());
				for row in locked_entries {
					let unit_id: uuid::Uuid = row.try_get("id")?;
					let revision: i64 = row.try_get("revision")?;
					retired_ids.push(unit_id);
					retired.push((unit_id, revision + 1));
				}
				if !retired_ids.is_empty() {
					let retired_keys: Vec<LockKey> =
						retired_ids.iter().copied().map(LockKey::Uuid).collect();
					lock_order::execute_update_for(
						lease.tx().as_mut(),
						LockResource::SemanticEntries,
						retired_keys,
						false,
						|update| {
							update
								.value_expr(Alias::new("deleted"), Expr::value(true))
								.value_expr(Alias::new("state"), Expr::value("DELETED"))
								.value_expr(
									Alias::new("revision"),
									Expr::col("revision").add(1_i64),
								)
								.value_expr(
									Alias::new("updated_at"),
									Expr::cust("CLOCK_TIMESTAMP()"),
								)
								.and_where(
									Expr::col("id").is_in(retired_ids.into_iter().map(Expr::value)),
								)
								.and_where(Expr::col("thread_id").eq(Expr::value(bank.thread)));
						},
					)
					.await?;
				}
			}
			for (unit, _) in &retired {
				super::storage::retire_points(lease.tx(), *unit).await?;
			}
			for (unit, revision) in retired {
				super::storage::history(
					lease.tx(),
					bank.thread,
					Some(unit),
					revision,
					"DELETED",
					"memory bank switched to keyword search",
				)
				.await?;
			}
		}
		if policy.bounds.max_graph_visits < previous.bounds.max_graph_visits {
			let rows = native::query(
				&Query::select()
					.column(Alias::new("evidence"))
					.from(Alias::new("memory_units"))
					.and_where(Expr::col("bank_id").eq(Expr::value(id)))
					.and_where(Expr::col("deleted").eq(false))
					.and_where(Expr::col("stale").eq(false))
					.limit(policy.bounds.max_units as u64 + 1)
					.to_string(PostgresQueryBuilder),
			)
			.fetch_all(&mut **lease.tx())
			.await?;
			for row in rows {
				let evidence: Vec<aidash_domain::memory::Evidence> = row.try_get("evidence")?;
				match super::units::current(
					lease,
					bank.thread,
					&evidence,
					policy.bounds.max_graph_visits,
				)
				.await
				{
					Ok(())
					| Err(Error::Forbidden | Error::ForbiddenBecause(_) | Error::Conflict(_)) => {}
					Err(Error::Invalid(_)) => {
						return Err(Error::Conflict(
							"replacement memory policy is below existing provenance".into(),
						));
					}
					Err(error) => return Err(error),
				}
			}
		}
	}
	// Preserve the existing forward-provenance rejection before checking impact.
	for unit in unit_ids {
		super::native_memory::validate_impact(lease, unit, policy.bounds.max_graph_visits).await?;
	}
	let created_bank =
		lock_order::is_created(lease.tx(), LockResource::MemoryBanks, &LockKey::Uuid(id));
	let now = chrono::Utc::now();
	let build = |insert: &mut reinhardt::query::InsertStatement| {
		insert
			.columns(
				[
					"bank_id",
					"provider_id",
					"provider_version",
					"revision",
					"next_maintenance",
					"recovery_eligible_at",
					"tenant",
				]
				.map(Alias::new),
			)
			.from_subquery(
				Query::select()
					.expr(Expr::value(id))
					.expr(Expr::value(&provider.id))
					.expr(Expr::value(&provider.version))
					.expr(Expr::value(revision))
					.expr(Expr::value(now))
					.expr(Expr::value(now))
					.expr(Expr::value(bank.tenant.clone()))
					.to_owned(),
			)
			.on_conflict(
				reinhardt::query::OnConflict::column(Alias::new("bank_id"))
					.update_columns(
						[
							"provider_id",
							"provider_version",
							"revision",
							"next_maintenance",
							"recovery_eligible_at",
						]
						.map(Alias::new),
					)
					.to_owned(),
			);
	};
	if created_bank {
		lock_order::execute_fresh_row(
			lease.tx().as_mut(),
			LockResource::MemoryBankSettings,
			LockKey::Uuid(id),
			Some((LockResource::MemoryBanks, LockKey::Uuid(id))),
			build,
		)
		.await?;
	} else {
		lock_order::execute_insert_for(
			lease.tx().as_mut(),
			LockResource::MemoryBankSettings,
			vec![LockKey::Uuid(id)],
			false,
			build,
		)
		.await?;
	}
	super::memory_decay::configure(lease, id, &provider, &policy).await?;
	Ok(Settings { provider, revision })
}

/// A network retry uses the same request identity; an obsolete receipt never changes policy again.
pub(crate) async fn configure(
	lease: &mut Lease<'_>,
	bank: &Bank,
	provider: &EntityRef,
	expected: i64,
	operation: uuid::Uuid,
	capacity: usize,
) -> Result<Settings> {
	if operation.is_nil() {
		return Err(Error::Invalid(
			"policy change operation ID is required".into(),
		));
	}
	let id = bank_id(lease, bank, true)
		.await?
		.ok_or_else(|| Error::Internal("memory bank was not created".into()))?;
	let digest = aidash_domain::semantic::indexing::content_digest(&serde_json::to_string(&(
		bank, provider, expected,
	))?);
	if let Some(receipt) = native::query(
		&Query::select()
			.columns(["bank_id", "digest", "applied_revision"].map(Alias::new))
			.from(Alias::new("memory_bank_policy_changes"))
			.and_where(Expr::col("operation_id").eq(Expr::value(operation)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut **lease.tx())
	.await?
	{
		if receipt.try_get::<uuid::Uuid>("bank_id")? != id
			|| receipt.try_get::<String>("digest")? != digest
		{
			return Err(Error::Conflict(
				"policy change key reused for a different request".into(),
			));
		}
		let current = get(lease, bank).await?.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotVisible,
		))?;
		if current.provider != *provider
			|| current.revision != receipt.try_get::<i64>("applied_revision")?
		{
			return Err(Error::Conflict(
				"completed policy change has since been superseded".into(),
			));
		}
		return Ok(current);
	}
	super::native_memory::record_capacity(lease, id, "memory_bank_policy_changes", capacity)
		.await?;
	let settings = set(lease, bank, provider, expected).await?;
	let actor = lease.saved()?;
	native::query(
		&Query::insert()
			.into_table(Alias::new("memory_bank_policy_changes"))
			.columns(
				[
					"operation_id",
					"bank_id",
					"digest",
					"applied_revision",
					"actor",
					"created_at",
					"tenant",
				]
				.map(Alias::new),
			)
			.from_subquery(
				Query::select()
					.expr(Expr::value(operation))
					.expr(Expr::value(id))
					.expr(Expr::value(digest))
					.expr(Expr::value(settings.revision))
					.expr(Expr::value(actor))
					.expr(Expr::value(chrono::Utc::now()))
					.expr(Expr::value(bank.tenant.clone()))
					.to_owned(),
			)
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut **lease.tx())
	.await?;
	Ok(settings)
}
