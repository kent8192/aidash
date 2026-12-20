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
use crate::{Error, Result, database::native};
use aidash_domain::{memory::Bank, registry::EntityRef};
use reinhardt::query::{
	Alias, ColumnRef, Expr, ExprTrait, Func, LockBehavior, LockType, PostgresQueryBuilder, Query,
	QueryStatementBuilder,
};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Settings {
	pub provider: EntityRef,
	pub revision: i64,
}
pub(crate) async fn get(lease: &mut Lease<'_>, bank: &Bank) -> Result<Option<Settings>> {
	let Some(id) = bank_id(lease, bank, false).await? else {
		return Ok(None);
	};
	let mut settings = Query::select();
	settings
		.column(ColumnRef::Asterisk)
		.from(Alias::new("memory_bank_settings"))
		.and_where(Expr::col("bank_id").eq(Expr::value(id)));
	if crate::database::gateway_locks::deployment(lease.tx()) {
		settings.lock(LockType::Share);
	} else if !crate::database::gateway_locks::found(
		&mut **lease.tx(),
		"public.aidash_lock_bank_settings(?)",
		vec![Expr::value(id).into()],
	)
	.await?
	{
		return Ok(None);
	}
	native::query(&settings.to_string(PostgresQueryBuilder))
		.fetch_optional(&mut **lease.tx())
		.await?
		.map(|row| -> Result<Settings> {
			Ok(Settings {
				provider: EntityRef {
					id: row.try_get("provider_id")?,
					version: row.try_get("provider_version")?,
				},
				revision: row.try_get("revision")?,
			})
		})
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
	if native::query(
		&Query::select()
			.column(Alias::new("bank_id"))
			.from(Alias::new("memory_bank_settings"))
			.and_where(Expr::col("bank_id").eq(Expr::value(bank)))
			.lock(LockType::Update)
			.lock_behavior(LockBehavior::SkipLocked)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut **lease.tx())
	.await?
	.is_none()
	{
		return Ok(false);
	}
	native::query(
		&Query::update()
			.table(Alias::new("memory_bank_settings"))
			.value(Alias::new("next_maintenance"), at)
			.and_where(Expr::col("bank_id").eq(Expr::value(bank)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut **lease.tx())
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
pub(crate) async fn set(
	lease: &mut Lease<'_>,
	bank: &Bank,
	provider: &EntityRef,
	expected: i64,
) -> Result<Settings> {
	let id = bank_id(lease, bank, true).await?.ok_or(Error::Forbidden(
		aidash_domain::settlement::ForbiddenReason::Unspecified,
	))?;
	let current = get(lease, bank).await?;
	if expected < 0 || current.as_ref().map_or(0, |c| c.revision) != expected {
		return Err(Error::Conflict(
			"observed memory bank policy revision changed".into(),
		));
	}
	// Thread mutation locks also cover policy replacement. Tombstones count
	// toward record capacity; every non-deleted row counts toward live capacity.
	// Mutation receipts and model operations remain durable after body retention.
	// Rejection rolls back both settings and any participant update in this lease.
	let policy = crate::semantic::native_memory::policy(lease, &bank.tenant, provider).await?;
	if let Some(role) = &policy.embedding {
		let index =
			crate::semantic::models::SemanticIndexe::locked(&mut **lease.tx(), bank.thread, false)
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
			for unit in &unit_ids {
				let revision: Option<i64> = native::query_scalar(
					&Query::update()
						.table(Alias::new("semantic_entries"))
						.value_expr(Alias::new("deleted"), Expr::value(true))
						.value_expr(Alias::new("state"), Expr::value("DELETED"))
						.value_expr(Alias::new("revision"), Expr::col("revision").add(1_i64))
						.value_expr(Alias::new("updated_at"), Expr::cust("CLOCK_TIMESTAMP()"))
						.and_where(Expr::col("id").eq(Expr::value(*unit)))
						.and_where(Expr::col("thread_id").eq(Expr::value(bank.thread)))
						.and_where(Expr::col("key").eq(format!("memory-unit:{unit}")))
						.and_where(Expr::col("deleted").eq(false))
						.returning([Alias::new("revision")])
						.to_string(PostgresQueryBuilder),
				)
				.scalar_optional(&mut **lease.tx())
				.await?;
				if let Some(revision) = revision {
					super::storage::retire_points(lease.tx(), *unit).await?;
					super::storage::history(
						lease.tx(),
						bank.thread,
						Some(*unit),
						revision,
						"DELETED",
						"memory bank switched to keyword search",
					)
					.await?;
				}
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
					Ok(()) | Err(Error::Forbidden(_) | Error::Conflict(_)) => {}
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
	let revision = expected
		.checked_add(1)
		.filter(|v| *v < i64::MAX)
		.ok_or_else(|| Error::Invalid("memory bank policy revision exhausted".into()))?;
	let values = [
		"bank_id",
		"provider_id",
		"provider_version",
		"revision",
		"next_maintenance",
		"recovery_eligible_at",
		"tenant",
	]
	.map(Alias::new);
	native::query(
		&Query::insert()
			.into_table(Alias::new("memory_bank_settings"))
			.columns(values)
			.from_subquery(
				Query::select()
					.expr(Expr::value(id))
					.expr(Expr::value(&provider.id))
					.expr(Expr::value(&provider.version))
					.expr(Expr::value(revision))
					.expr(Expr::value(chrono::Utc::now()))
					.expr(Expr::value(chrono::Utc::now()))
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
			)
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut **lease.tx())
	.await?;
	super::memory_decay::configure(lease, id, provider, &policy).await?;
	Ok(Settings {
		provider: provider.clone(),
		revision,
	})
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
	let id = bank_id(lease, bank, true).await?.ok_or(Error::Forbidden(
		aidash_domain::settlement::ForbiddenReason::Unspecified,
	))?;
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
		let current = get(lease, bank).await?.ok_or(Error::Forbidden(
			aidash_domain::settlement::ForbiddenReason::Unspecified,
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
