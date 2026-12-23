//! Remote dependency journals use canonical Unit revisions, never disposable index generations.
use super::{access::Lease, units};
use crate::database::leased_settlement::{
	self, CommitOutcome, RetentionReason, SettlementDeadline, SettlementError, SettlementPolicy,
};
use crate::{Error, Result, authorization::access::Access, database::native, store::Store};
pub(crate) const SETTLE_POLICY: SettlementPolicy = leased_settlement::DEFAULT_POLICY;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum EraseFailureAction {
	/// Transient contention or ambiguous commit (`08007`) must defer cleanup
	/// without consuming the receiver cache's finite business `attempts` budget.
	DeferWithoutConsumingAttempt {
		outcome: CommitOutcome,
		reason: RetentionReason,
	},
	/// Only non-transient failures consume a cleanup attempt.
	ConsumeAttempt,
}

pub(super) fn classify_erase_failure(error: &SettlementError) -> EraseFailureAction {
	match error {
		SettlementError::RetryExhausted { outcome, .. } => {
			EraseFailureAction::DeferWithoutConsumingAttempt {
				outcome: *outcome,
				reason: RetentionReason::LeaseActiveWithoutRevocation,
			}
		}
		SettlementError::AmbiguousCommit { outcome, .. } => {
			EraseFailureAction::DeferWithoutConsumingAttempt {
				outcome: *outcome,
				reason: RetentionReason::OutcomeUnknownAfterCrash,
			}
		}
		SettlementError::NonRetryable { .. } => EraseFailureAction::ConsumeAttempt,
	}
}
use aidash_domain::{
	memory::Recall,
	semantic::{
		Failure,
		remote::{Binding, NativeBinding, NativeContext},
	},
};
use reinhardt::db::{backends::TransactionExecutor, orm::execution::convert_values};
use reinhardt::query::{
	Alias, ColumnRef, Condition, Expr, ExprTrait, Func, OnConflict, Order, PostgresQueryBuilder,
	Query, QueryStatementBuilder, SimpleExpr,
};
use uuid::Uuid;
/// A grant can span Runs. Every admitted recall contributes at most max_results
/// reads and consumes a durable model operation in each declared bank.
pub(crate) async fn capacity(lease: &mut Lease<'_>, binding: &NativeBinding) -> Result<usize> {
	let mut capacity = 0_usize;
	for declared in &binding.banks {
		let policy = crate::semantic::native_memory::policy(
			lease,
			&declared.bank.tenant,
			&declared.provider.entry,
		)
		.await?;
		// PostgreSQL COUNT cannot exceed i64::MAX. Saturation preserves otherwise
		// valid extreme policies without overflowing the aggregate allowance.
		capacity = capacity
			.saturating_add(
				policy
					.retention
					.max_model_operations
					.saturating_mul(policy.bounds.max_results),
			)
			.min(i64::MAX as usize);
	}
	Ok(capacity)
}

/// Receiver cache bodies are disposable; permanent operation identities and
/// budget/attempt receipts remain. Primary execution journals are separate.
pub(crate) async fn erase_receiver(store: &Store, run: &aidash_domain::RunMetadata) -> Result<()> {
	// Commit a content-free intent first. A failure during physical cleanup can
	// then be retried by maintenance, even after the Run has stopped executing.
	super::receiver_caches::invalidate(store, run.id).await?;
	super::receiver_caches::purge(store, run).await
}

#[cfg_attr(not(test), allow(dead_code))]
pub(super) async fn erase_receiver_body(
	store: &Store,
	run: &aidash_domain::RunMetadata,
) -> Result<()> {
	erase_receiver_body_with_policy(store, run, SETTLE_POLICY)
		.await
		.map_err(SettlementError::into_error)
}

pub(super) async fn erase_receiver_body_with_policy(
	store: &Store,
	run: &aidash_domain::RunMetadata,
	policy: SettlementPolicy,
) -> std::result::Result<(), SettlementError> {
	leased_settlement::retry_settlement("remote_memory_erase_receiver", policy, |deadline| {
		erase_receiver_body_once(store, run, deadline)
	})
	.await
}

async fn erase_receiver_body_once(
	store: &Store,
	run: &aidash_domain::RunMetadata,
	deadline: SettlementDeadline,
) -> Result<()> {
	if deadline.remaining_lock_timeout().is_none() {
		return Err(Error::SweepBusy("remote_memory_erase_receiver"));
	}
	let scope = store.run_tenancy(run.id).await?;
	let pool = store.pool.clone();
	let deployment = store.deployment.clone();
	let run = run.clone();
	let output = crate::database::provider_io::try_isolated_root_scoped(move |outside| {
		Box::pin(async move {
			pool.scoped_with(outside, &scope, async |tx| {
				let gate = super::receiver_caches::lock_with_deadline(
					tx,
					run.id,
					Some(&deadline),
					"remote_memory_erase_receiver",
				)
				.await?;
				if gate.as_ref().is_none_or(|gate| gate.state == "purged") {
					return Ok(());
				}
				if gate.as_ref().is_some_and(|gate| gate.state == "failed") {
					return Err(Error::Conflict(
						"receiver cache cleanup allowance exhausted".into(),
					));
				}
				let description: Option<serde_json::Value> = native::query_scalar(
					&Query::select()
						.column(Alias::new("description"))
						.from(Alias::new("authorization_remote_admissions"))
						.and_where(Expr::col("id").eq(Expr::value(run.id)))
						.and_where(Expr::col("source_node").eq(run.home_node.as_str()))
						.to_string(PostgresQueryBuilder),
				)
				.scalar_optional(&mut **tx)
				.await?;
				let Some(description) = description else {
					return Ok(());
				};
				let description: crate::authorization::remote::Description =
					serde_json::from_value(description)?;
				if description.semantic.native().is_none() {
					return Ok(());
				}
				let receiver = deployment.node(run.node.clone()).to_string();
				if description.source_node != run.home_node || description.target_node != receiver {
					return Err(Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::WrongScope,
					));
				}
				native::query(
					&Query::update()
						.table(Alias::new("semantic_remote_operations"))
						.value(Alias::new("receipt"), None::<serde_json::Value>)
						.value(Alias::new("state"), "INVALIDATED")
						.value(Alias::new("error"), "invalidated")
						.value_expr(Alias::new("fence"), Expr::col("fence").add(1_i64))
						.value(Alias::new("attempt_id"), None::<Uuid>)
						.value(
							Alias::new("lease_until"),
							None::<chrono::DateTime<chrono::Utc>>,
						)
						.value(
							Alias::new("next_attempt"),
							None::<chrono::DateTime<chrono::Utc>>,
						)
						.and_where(Expr::col("home_node").eq(run.home_node.as_str()))
						.and_where(Expr::col("grant_id").eq(Expr::value(description.grant_id)))
						.and_where(Expr::col("admission_id").eq(Expr::value(run.id)))
						.and_where(Expr::col("state").ne("INVALIDATED"))
						.to_string(PostgresQueryBuilder),
				)
				.execute(&mut **tx)
				.await?;
				native::query(
					&Query::delete()
						.from_table(Alias::new("semantic_remote_receipts"))
						.and_where(Expr::col("run_id").eq(Expr::value(run.id)))
						.to_string(PostgresQueryBuilder),
				)
				.execute(&mut **tx)
				.await?;
				super::receiver_caches::complete(tx, run.id).await?;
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

pub(crate) async fn erase_receipts(
	lease: &mut Lease<'_>,
	unit: &aidash_domain::memory::Unit,
	withdrawn: bool,
) -> Result<()> {
	erase_receipts_in(
		&mut **lease.tx(),
		&unit.bank.tenant,
		unit.id,
		unit.revision,
		withdrawn,
	)
	.await
}

/// Existing source invalidation shared by Unit retention and Node purge.
/// Keeps content-free read provenance while clearing every derived grant cache.
pub(crate) async fn erase_receipts_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	unit: Uuid,
	revision: i64,
	withdrawn: bool,
) -> Result<()> {
	let mut grants = Query::select();
	grants
		.distinct()
		.column(Alias::new("grant_id"))
		.from(Alias::new("memory_remote_reads"))
		.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
		.and_where(Expr::col("unit_id").eq(Expr::value(unit)));
	if !withdrawn {
		grants.and_where(Expr::col("revision").lt(revision));
	}
	invalidate_receipts_in(tx, tenant, Expr::col("grant_id").in_subquery(grants).into()).await
}

/// Entry-only retrievals have no native Unit membership. The exact read pair
/// proves which journal cache derived its quotation from this source Entry.
pub(crate) async fn erase_entry_receipts_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	entry: Uuid,
) -> Result<()> {
	let pairs = Query::select()
		.expr(Expr::value(1_i32))
		.from(Alias::new("semantic_remote_reads"))
		.and_where(
			Expr::col((Alias::new("semantic_remote_reads"), Alias::new("tenant")))
				.eq(Expr::value(tenant)),
		)
		.and_where(
			Expr::col((Alias::new("semantic_remote_reads"), Alias::new("entry_id")))
				.eq(Expr::value(entry)),
		)
		.and_where(
			Expr::col((Alias::new("semantic_remote_reads"), Alias::new("grant_id"))).eq(Expr::col(
				(
					Alias::new("semantic_remote_operations"),
					Alias::new("grant_id"),
				),
			)),
		)
		.and_where(
			Expr::col((
				Alias::new("semantic_remote_reads"),
				Alias::new("admission_id"),
			))
			.eq(Expr::col((
				Alias::new("semantic_remote_operations"),
				Alias::new("admission_id"),
			))),
		)
		.to_owned();
	invalidate_receipts_in(tx, tenant, Expr::exists(pairs).into()).await
}

/// One source-invalidation transition. Locks serialize reply persistence, and
/// exact operation/admission/digest membership erases only derived local copies.
/// The transaction and its lock waits belong to the caller, which deletes the source.
async fn invalidate_receipts_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	affected: SimpleExpr,
) -> Result<()> {
	let scope = Expr::col("tenant")
		.eq(Expr::value(tenant))
		.and(affected.clone());
	let mut lock_query = Query::select();
	lock_query
		.column(Alias::new("id"))
		.from(Alias::new("semantic_remote_operations"))
		.and_where(scope.clone())
		.order_by(Alias::new("id"), Order::Asc);
	// A Node purge calls this once for every source, so the later calls come
	// after rows of this and of higher tables.
	let resource = crate::database::lock_order::LockResource::SemanticRemoteOperations;
	let keys = vec![crate::database::lock_order::LockKey::All];
	let behavior = crate::database::lock_order::late_in(&mut *tx, resource, &keys).await?;
	crate::database::lock_order::query_all(
		&mut *tx,
		resource,
		keys,
		crate::database::lock_order::LockMode::Update,
		behavior,
		lock_query,
		None,
		Some("id"),
	)
	.await?;
	let c = |t: &str, f: &str| Expr::col((Alias::new(t), Alias::new(f)));
	let journals = Query::select()
		.expr(Expr::value(1_i32))
		.from(Alias::new("semantic_remote_operations"))
		.and_where(scope.clone())
		.and_where(
			c("semantic_remote_operations", "id").eq(c("semantic_remote_receipts", "operation_id")),
		)
		.and_where(
			c("semantic_remote_operations", "admission_id")
				.eq(c("semantic_remote_receipts", "run_id")),
		)
		.and_where(
			c("semantic_remote_operations", "digest").eq(c("semantic_remote_receipts", "digest")),
		)
		.to_owned();
	let (sql, values) = Query::delete()
		.from_table(Alias::new("semantic_remote_receipts"))
		.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
		.and_where(Expr::exists(journals))
		.build(PostgresQueryBuilder);
	tx.execute(&sql, convert_values(values)).await?;
	let (sql, values) = Query::update()
		.table(Alias::new("semantic_remote_operations"))
		.value(Alias::new("receipt"), None::<serde_json::Value>)
		.value(Alias::new("state"), "INVALIDATED")
		.value(Alias::new("error"), "invalidated")
		.value_expr(Alias::new("fence"), Expr::col("fence").add(1_i64))
		.value(Alias::new("attempt_id"), None::<Uuid>)
		.value(
			Alias::new("lease_until"),
			None::<chrono::DateTime<chrono::Utc>>,
		)
		.value(
			Alias::new("next_attempt"),
			None::<chrono::DateTime<chrono::Utc>>,
		)
		.and_where(scope)
		.build(PostgresQueryBuilder);
	tx.execute(&sql, convert_values(values)).await?;
	Ok(())
}

/// Create the row that serializes the reads of a grant, and lock it.
pub(super) async fn open_gate(
	tx: &mut dyn TransactionExecutor,
	grant: Uuid,
	deadline: Option<&SettlementDeadline>,
) -> Result<()> {
	use crate::database::lock_order::{self, LockKey, LockMode, LockResource};
	native::query(
		&Query::insert()
			.into_table(Alias::new("memory_remote_read_gates"))
			.columns([Alias::new("grant_id"), Alias::new("tenant")])
			.from_subquery(
				Query::select()
					.expr(Expr::value(grant))
					.expr(crate::database::scope::tenant_of(
						"authorization_remote_grants",
						"id",
						grant,
					))
					.to_owned(),
			)
			.on_conflict(
				OnConflict::column(Alias::new("grant_id"))
					.do_nothing()
					.to_owned(),
			)
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await?;
	let mut gate_query = Query::select();
	gate_query
		.column(Alias::new("grant_id"))
		.from(Alias::new("memory_remote_read_gates"))
		.and_where(Expr::col("grant_id").eq(Expr::value(grant)));
	let guard = match deadline {
		Some(deadline) => Some(
			deadline
				.begin_lock("remote_memory_reads_record", &mut *tx)
				.await?,
		),
		None => None,
	};
	let held = lock_order::query_one(
		&mut *tx,
		LockResource::MemoryRemoteReadGates,
		vec![LockKey::Uuid(grant)],
		LockMode::Update,
		None,
		gate_query,
	)
	.await;
	match guard {
		Some(guard) => {
			guard.settle(tx, held).await?;
		}
		None => {
			held?;
		}
	}
	Ok(())
}

pub(crate) async fn record(
	tx: &mut native::Transaction,
	grant: Uuid,
	binding: &NativeBinding,
	context: &NativeContext,
	capacity: usize,
) -> Result<()> {
	record_with_deadline(tx, grant, binding, context, capacity, None).await
}

pub(crate) async fn record_with_deadline(
	tx: &mut native::Transaction,
	grant: Uuid,
	binding: &NativeBinding,
	context: &NativeContext,
	capacity: usize,
	deadline: Option<&SettlementDeadline>,
) -> Result<()> {
	use crate::database::lock_order::{self, LockKey, LockMode, LockResource, SortedIds};
	if let Some(deadline) = deadline
		&& deadline.remaining_lock_timeout().is_none()
	{
		return Err(Error::SweepBusy("remote_memory_reads_record"));
	}
	let mut unit_ids = Vec::new();
	for item in &context.banks {
		if !binding
			.banks
			.iter()
			.any(|declared| declared.bank == item.bank && declared.provider.entry == item.provider)
		{
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotGranted,
			));
		}
		if let Recall::Ready { units } = &item.recall {
			for unit in units {
				if unit.bank != item.bank || !unit.visible() {
					return Err(Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::NotVisible,
					));
				}
				unit_ids.push(unit.id);
			}
		}
	}
	// Lock memory_units (2800) in ascending ID order BEFORE
	// memory_remote_read_gates (2865), matching `deletion_marks::apply`.
	let sorted_units: SortedIds<Uuid> = unit_ids.into_iter().collect();
	if !sorted_units.is_empty() {
		let mut unit_query = Query::select();
		unit_query
			.column(Alias::new("id"))
			.from(Alias::new("memory_units"))
			.and_where(Expr::col("id").is_in(sorted_units.iter().copied().map(Expr::value)))
			.and_where(Expr::col("tenant").eq(crate::database::scope::tenant_of(
				"authorization_remote_grants",
				"id",
				grant,
			)))
			.order_by(Alias::new("id"), Order::Asc);
		let guard = match deadline {
			Some(deadline) => Some(
				deadline
					.begin_lock("remote_memory_reads_record", tx.as_mut())
					.await?,
			),
			None => None,
		};
		let held = lock_order::query_all(
			tx.as_mut(),
			LockResource::MemoryUnits,
			sorted_units.iter().copied().map(LockKey::Uuid).collect(),
			LockMode::KeyShare,
			None,
			unit_query,
			None,
			Some("id"),
		)
		.await;
		let locked = match guard {
			Some(guard) => guard.settle(tx.as_mut(), held).await?,
			None => held?,
		};
		if locked.len() != sorted_units.as_slice().len() {
			return Err(Error::RemoteSemantic(Failure::Invalidated));
		}
	}
	open_gate(tx.as_mut(), grant, deadline).await?;
	for item in &context.banks {
		if let Recall::Ready { units } = &item.recall {
			for unit in units {
				native::query(
					&Query::insert()
						.into_table(Alias::new("memory_remote_reads"))
						.columns(
							[
								"grant_id",
								"unit_id",
								"revision",
								"tenant",
								"deletion_causes",
							]
							.map(Alias::new),
						)
						.from_subquery(
							Query::select()
								.expr(Expr::value(grant))
								.expr(Expr::value(unit.id))
								.expr(Expr::value(unit.revision))
								.expr(crate::database::scope::tenant_of(
									"authorization_remote_grants",
									"id",
									grant,
								))
								.expr(Expr::value(super::deletion_marks::read_causes(unit)?))
								.to_owned(),
						)
						.on_conflict(
							OnConflict::columns(
								["grant_id", "unit_id", "revision"].map(Alias::new),
							)
							.do_nothing()
							.to_owned(),
						)
						.to_string(PostgresQueryBuilder),
				)
				.execute(&mut **tx)
				.await?;
			}
		}
	}
	let count: i64 = native::query_scalar(
		&Query::select()
			.expr(Func::count(Expr::col(ColumnRef::Asterisk).into()))
			.from(Alias::new("memory_remote_reads"))
			.and_where(Expr::col("grant_id").eq(Expr::value(grant)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut **tx)
	.await?;
	if usize::try_from(count)
		.ok()
		.is_none_or(|count| count > capacity)
	{
		return Err(Error::Conflict(
			"remote memory dependency limit reached".into(),
		));
	}
	Ok(())
}

pub(crate) async fn visible(access: &mut Access, grant: Uuid) -> Result<()> {
	let Some(_visit) = access.authority_read_visit("native-memory-grant", grant) else {
		return Err(Error::RemoteSemantic(Failure::Invalidated));
	};
	let mut grant_query = Query::select();
	grant_query
		.column(Alias::new("semantic"))
		.from(Alias::new("authorization_remote_grants"))
		.and_where(Expr::col("id").eq(Expr::value(grant)));
	let semantic: Option<serde_json::Value> =
		crate::database::lock_order::queries::gateway_select_optional(
			&mut access.tx,
			grant_query,
			crate::database::lock_order::GatewayLock::RemoteGrant(grant).late(),
		)
		.await?
		.map(|row| row.try_get("semantic"))
		.transpose()?;
	let semantic: Binding = serde_json::from_value(semantic.ok_or(Error::ForbiddenBecause(
		aidash_domain::ForbiddenReason::NotVisible,
	))?)?;
	if !crate::apps::knowledge::services::memory_lookup::visible(
		access,
		super::memory_lookup::Reader::Grant(grant),
		semantic.native().map(|b| b.write_bank()),
	)
	.await?
	{
		return Err(Error::RemoteSemantic(Failure::Authority));
	}
	let home = access.node_id.clone();
	let mut lease = Lease::Inherited(access);
	let Some(binding) = semantic.native() else {
		let read = native::query(
			&Query::select()
				.column(Alias::new("unit_id"))
				.from(Alias::new("memory_remote_reads"))
				.and_where(Expr::col("grant_id").eq(Expr::value(grant)))
				.limit(1)
				.to_string(PostgresQueryBuilder),
		)
		.fetch_optional(&mut **lease.tx())
		.await?;
		return if read.is_none() {
			Ok(())
		} else {
			Err(Error::RemoteSemantic(Failure::Invalidated))
		};
	};
	let capacity = capacity(&mut lease, binding).await?;

	if crate::apps::knowledge::services::remote_memory::bind(
		&home,
		&mut lease,
		binding.participant.bank.thread,
		&binding.selection,
		binding.generation.as_ref(),
	)
	.await?
	.pinned_by(binding)
		!= *binding
	{
		return Err(Error::RemoteSemantic(Failure::Invalidated));
	}
	// Binding validation holds the current bank/provider/catalog locks for this
	// lease. Read each pinned policy once instead of repeating role admission for
	// every lifetime read; per-unit authority, TTL and support checks remain live.
	let mut policies = Vec::new();
	for declared in &binding.banks {
		// Unconfigured empty banks are valid declarations, but they cannot
		// supply a Unit dependency without their canonical policy settings.
		let Some(settings) = super::bank_settings::get(&mut lease, &declared.bank).await? else {
			continue;
		};
		if settings.provider != declared.provider.entry {
			return Err(Error::RemoteSemantic(Failure::Invalidated));
		}
		policies.push((
			declared.bank.clone(),
			crate::semantic::native_memory::policy(
				&mut lease,
				&declared.bank.tenant,
				&declared.provider.entry,
			)
			.await?,
		));
	}
	// Check every accumulated revision in bounded pages, including later Runs.
	let mut cursor: Option<(Uuid, i64)> = None;
	let mut count = 0_usize;
	loop {
		let mut query = Query::select();
		query
			.columns(["unit_id", "revision"].map(Alias::new))
			.from(Alias::new("memory_remote_reads"))
			.and_where(Expr::col("grant_id").eq(Expr::value(grant)))
			.order_by(Alias::new("unit_id"), Order::Asc)
			.order_by(Alias::new("revision"), Order::Asc)
			.limit(256);
		if let Some((id, revision)) = cursor {
			query.cond_where(
				Condition::any()
					.add(Expr::col("unit_id").gt(Expr::value(id)))
					.add(
						Condition::all()
							.add(Expr::col("unit_id").eq(Expr::value(id)))
							.add(Expr::col("revision").gt(Expr::value(revision))),
					),
			);
		}
		let reads = native::query(&query.to_string(PostgresQueryBuilder))
			.fetch_all(&mut **lease.tx())
			.await?;
		if reads.is_empty() {
			return Ok(());
		}
		for read in reads {
			let id: Uuid = read.try_get("unit_id")?;
			let revision: i64 = read.try_get("revision")?;
			cursor = Some((id, revision));
			count += 1;
			if count > capacity {
				return Err(Error::RemoteSemantic(Failure::Invalidated));
			}
			let unit = units::load(&mut lease, id, false)
				.await?
				.ok_or(Error::RemoteSemantic(Failure::Invalidated))?;
			let person_deleted = unit.deleted
				&& super::bank_settings::is_builtin(&mut lease, &unit.bank).await?
				&& super::deletion_marks::deleted_quote(&mut lease, id)
					.await?
					.is_some();
			if !person_deleted && (!unit.visible() || unit.revision != revision) {
				return Err(Error::RemoteSemantic(Failure::Invalidated));
			}
			let (_, policy) = policies
				.iter()
				.find(|(bank, _)| bank == &unit.bank)
				.ok_or(Error::RemoteSemantic(Failure::Invalidated))?;
			units::authorize(&mut lease, &unit.bank, "memory.read").await?;
			if !person_deleted
				&& policy
					.retention
					.unit_expired(unit.learned_at, chrono::Utc::now())
			{
				return Err(Error::Conflict("memory unit retention expired".into()));
			}
			// Match admission: the checked root is outside its content traversal.
			units::current(
				&mut lease,
				unit.bank.thread,
				&unit.content.evidence,
				policy.bounds.max_graph_visits,
			)
			.await?;
		}
	}
}

#[cfg(test)]
mod tests;
