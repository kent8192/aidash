//! Canonical source revisions are independent of disposable search generations.
use super::{access::Lease, bindings, units};
use crate::{Error, Result, database::native};
use aidash_domain::{
	RunMetadata,
	memory::{Bank, Evidence, Unit},
	semantic::Failure,
};
use reinhardt::query::{
	Alias, ColumnRef, Condition, Expr, ExprTrait, LockType, OnConflict, Order,
	PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use uuid::Uuid;

/// The exact non-Unit source references survive changes to the selected revision.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ReadSources {
	pub(super) bank: Bank,
	pub(super) evidence: Vec<Evidence>,
}

async fn source_references(lease: &mut Lease<'_>, unit: &Unit, cap: usize) -> Result<ReadSources> {
	let mut pending = unit.content.evidence.clone();
	let mut seen = std::collections::BTreeSet::new();
	let mut evidence = Vec::new();
	while let Some(source) = pending.pop() {
		if !seen.insert(source.clone()) {
			continue;
		}
		if seen.len() > cap {
			return Err(Error::Conflict(
				"Run memory read journal exceeds its provenance bound".into(),
			));
		}
		if let Evidence::Unit { id, revision, .. } = source {
			let source = units::load(lease, id, false)
				.await?
				.ok_or(Error::Forbidden)?;
			if source.revision != revision {
				return Err(Error::Conflict("memory support revision changed".into()));
			}
			pending.extend(source.content.evidence);
		} else {
			evidence.push(source);
		}
	}
	Ok(ReadSources {
		bank: unit.bank.clone(),
		evidence,
	})
}

pub(crate) async fn record(lease: &mut Lease<'_>, run: Uuid, selected: &[Unit]) -> Result<()> {
	// The delivery transaction owns durability. A savepoint also prevents a
	// rejected operation leaking staged roots when an inherited caller recovers.
	let savepoint = format!("memory_reads_{}", Uuid::new_v4().simple());
	lease.tx().savepoint(&savepoint).await?;
	let result = record_in(lease, run, selected).await;
	if result.is_err() {
		lease.tx().rollback_to_savepoint(&savepoint).await?;
	}
	lease.tx().release_savepoint(&savepoint).await?;
	result
}

async fn record_in(lease: &mut Lease<'_>, run: Uuid, selected: &[Unit]) -> Result<()> {
	let metadata = crate::database::query_as::<RunMetadata>(
		&Query::select()
			.column(ColumnRef::Asterisk)
			.from(Alias::new("task_executions"))
			.and_where(Expr::col("id").eq(Expr::value(run)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(&mut **lease.tx())
	.await?;
	let binding = bindings::load(&mut **lease.tx(), &metadata)
		.await?
		.ok_or(Error::Forbidden)?;
	let policy =
		crate::semantic::native_memory::policy(lease, &binding.bank.tenant, &binding.provider)
			.await?;
	// Separate gate avoids upgrading the binding lock held by the calling scope.
	native::query(
		&Query::insert()
			.into_table(Alias::new("memory_run_read_gates"))
			.columns([Alias::new("run_id"), Alias::new("tenant")])
			.from_subquery(
				Query::select()
					.expr(Expr::value(run))
					.expr(crate::database::scope::tenant_of(
						"task_executions",
						"id",
						run,
					))
					.to_owned(),
			)
			.on_conflict(
				OnConflict::column(Alias::new("run_id"))
					.do_nothing()
					.to_owned(),
			)
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut **lease.tx())
	.await?;
	// Lock order: this gate, then each selected Unit. A person's deletion
	// (`deletion_marks::apply`) and the purge redaction lock Units before they
	// append to or rewrite this gate's notices, the inverse order. PostgreSQL
	// then aborts one side with 40P01, a transient error
	// (`Error::is_transient_database`): nothing stale is delivered and the
	// aborted transaction may be retried as a whole.
	native::query(
		&Query::select()
			.column(Alias::new("run_id"))
			.from(Alias::new("memory_run_read_gates"))
			.and_where(Expr::col("run_id").eq(Expr::value(run)))
			.lock(LockType::Update)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(&mut **lease.tx())
	.await?;
	let mut ordered: Vec<_> = selected.iter().collect();
	ordered.sort_by_key(|unit| unit.id);
	for unit in ordered {
		let current = units::load(lease, unit.id, false)
			.await?
			.ok_or(Error::Forbidden)?;
		// A deletion mark does not bump the revision. Compare marks too, so a
		// delivery that raced a person's deletion retries and carries the mark.
		if current.bank != unit.bank
			|| current.revision != unit.revision
			|| current.deletion_marks != unit.deletion_marks
			|| !current.visible()
		{
			return Err(Error::Conflict(
				"memory source changed before delivery".into(),
			));
		}
		let prior: Option<Uuid> = native::query_scalar(
			&Query::select()
				.column(Alias::new("unit_id"))
				.from(Alias::new("memory_run_reads"))
				.and_where(Expr::col("run_id").eq(Expr::value(run)))
				.and_where(Expr::col("unit_id").eq(Expr::value(unit.id)))
				.limit(1)
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(&mut **lease.tx())
		.await?;
		let references = source_references(lease, &current, policy.bounds.max_graph_visits).await?;
		let inserted = native::query(
			&Query::insert()
				.into_table(Alias::new("memory_run_reads"))
				.columns(
					[
						"run_id",
						"unit_id",
						"revision",
						"tenant",
						"source_references",
						"deletion_causes",
					]
					.map(Alias::new),
				)
				.from_subquery(
					Query::select()
						.expr(Expr::value(run))
						.expr(Expr::value(unit.id))
						.expr(Expr::value(unit.revision))
						.expr(crate::database::scope::tenant_of(
							"task_executions",
							"id",
							run,
						))
						.expr(Expr::value(serde_json::to_value(references)?))
						.expr(Expr::value(super::deletion_marks::read_causes(&current)?))
						.to_owned(),
				)
				.on_conflict(
					OnConflict::columns([
						Alias::new("run_id"),
						Alias::new("unit_id"),
						Alias::new("revision"),
					])
					.do_nothing()
					.to_owned(),
				)
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut **lease.tx())
		.await?;
		if metadata.home_node == unit.bank.home {
			super::memory_decay::delivery(
				lease,
				unit,
				inserted.rows_affected() > 0 && prior.is_none(),
			)
			.await?;
		}
	}
	// A future Run proof also visits the Run itself. Automatic learning validates
	// that proof together with all canonical input/output evidence, whose finite
	// envelope includes the Run root. Reserve the entire admitted envelope so a
	// full journal cannot make an otherwise bounded learning input unprovable.
	let reserved = if policy.learn_from_runs {
		policy
			.bounds
			.max_evidence
			.min(policy.bounds.max_graph_visits)
	} else {
		1
	};
	let journal_visits = policy.bounds.max_graph_visits - reserved;
	let reads = native::query(
		&Query::select()
			.columns(["unit_id", "revision", "source_references"].map(Alias::new))
			.from(Alias::new("memory_run_reads"))
			.and_where(Expr::col("run_id").eq(Expr::value(run)))
			.order_by(Alias::new("unit_id"), Order::Asc)
			.order_by(Alias::new("revision"), Order::Asc)
			.limit(journal_visits as u64 + 1)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(&mut **lease.tx())
	.await?;
	if reads.len() > journal_visits {
		return Err(Error::Conflict(
			"Run memory read journal exceeds its provenance bound".into(),
		));
	}
	// Built-in Memory changes its Units on its own (eviction, correction,
	// reconciliation). An earlier read whose Unit changed is not this read's
	// failure (#852 decision 8), but a withdrawn source behind it (revoked or
	// expired Research, ADR 0046) is: the Run's earlier memory tool results
	// quote that source and nothing redacts them.
	let builtin = binding.provider.id
		== aidash_domain::registry::bindings::memory_defaults::MEMORY_ID
		&& binding.provider.version == aidash_domain::registry::bindings::memory_defaults::VERSION;
	let mut evidence = std::collections::BTreeMap::<Uuid, Vec<Evidence>>::new();
	for read in reads {
		let revision: i64 = read.try_get("revision")?;
		let references: Option<ReadSources> = read.try_get("source_references")?;
		let id = read.try_get("unit_id")?;
		let Some(unit) = units::load(lease, id, false).await? else {
			if builtin {
				if let Some(references) = references {
					check_retained_bank(lease, &binding.bank, &references.bank).await?;
					evidence
						.entry(references.bank.thread)
						.or_default()
						.extend(references.evidence);
				} else {
					check_historical_bank(lease, &binding.bank, id, revision).await?;
				}
				continue;
			}
			return Err(Error::Forbidden);
		};
		if builtin {
			if !read_allowed(
				lease,
				&unit,
				&metadata,
				&binding.bank.tenant,
				policy.bounds.max_graph_visits,
			)
			.await?
			{
				return Err(Error::Forbidden);
			}
			if unit.bank.thread != metadata.thread_id {
				units::authorize(lease, &unit.bank, "memory.read").await?;
			}
		}
		if builtin
			&& !unit.stale
			&& let Some(references) = references
		{
			evidence
				.entry(references.bank.thread)
				.or_default()
				.extend(references.evidence);
			continue;
		}
		evidence
			.entry(unit.bank.thread)
			.or_default()
			.push(Evidence::Unit {
				bank: unit.bank,
				id: unit.id,
				revision,
			});
	}
	let mut visits = 0;
	let unit_changes = if builtin {
		units::UnitChanges::Forgive
	} else {
		units::UnitChanges::Refuse
	};
	for (thread, sources) in evidence {
		match units::sources_in_reader(
			lease,
			thread,
			&sources,
			journal_visits,
			&mut visits,
			Some(run),
			unit_changes,
		)
		.await
		{
			Err(Error::Invalid(message))
				if message == "memory evidence traversal exceeds its bound" =>
			{
				return Err(Error::Conflict(
					"Run memory read journal exceeds its provenance bound".into(),
				));
			}
			result => result?,
		}
	}
	Ok(())
}

/// Read journals predating source snapshots may have outlived the current
/// Unit. Recover only the original bank identity from its recorded revision.
async fn check_historical_bank(
	lease: &mut Lease<'_>,
	bound: &Bank,
	id: Uuid,
	revision: i64,
) -> Result<()> {
	let row = native::query(
		&Query::select()
			.columns(
				["home", "tenant", "thread_id", "participant_id"]
					.map(|name| (Alias::new("memory_banks"), Alias::new(name))),
			)
			.from(Alias::new("memory_history"))
			.inner_join(
				Alias::new("memory_banks"),
				Expr::col(("memory_history", "bank_id")).equals(("memory_banks", "id")),
			)
			.and_where(Expr::col(("memory_history", "unit_id")).eq(Expr::value(id)))
			.and_where(Expr::col(("memory_history", "revision")).eq(revision))
			.and_where(Expr::col(("memory_banks", "tenant")).eq(bound.tenant.as_str()))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut **lease.tx())
	.await?
	.ok_or(Error::Forbidden)?;
	let bank = Bank {
		home: row.try_get("home")?,
		tenant: row.try_get("tenant")?,
		thread: row.try_get("thread_id")?,
		participant: row.try_get("participant_id")?,
	};
	check_retained_bank(lease, bound, &bank).await
}
async fn check_retained_bank(lease: &mut Lease<'_>, bound: &Bank, source: &Bank) -> Result<()> {
	if bound.tenant != source.tenant
		|| !super::sharing::may_read(lease, bound.thread, source).await?
		|| (source.thread != bound.thread
			&& super::sharing::get(&mut **lease.tx(), &source.tenant)
				.await?
				.0 != aidash_domain::memory::SharingScope::TenantAgent)
	{
		return Err(Error::Forbidden);
	}
	units::authorize(lease, source, "memory.read").await
}

/// Recheck the requester and the recorded ownership boundary on replay,
/// including Runs that execute without a credential.
async fn read_allowed(
	lease: &mut Lease<'_>,
	unit: &Unit,
	run: &RunMetadata,
	tenant: &str,
	max_visits: usize,
) -> Result<bool> {
	if unit.bank.tenant != tenant {
		return Ok(false);
	}
	match super::sharing::require_unit(lease, unit, run, max_visits).await {
		Ok(()) => Ok(true),
		Err(Error::Forbidden) => Ok(false),
		Err(error) => Err(error),
	}
}

pub(crate) async fn visible(lease: &mut Lease<'_>, run_id: Uuid) -> Result<bool> {
	Ok(invalidity(lease, run_id).await?.is_none())
}

/// A Run depends on private memory only after at least one Unit was delivered.
pub(crate) async fn has_reads(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	run_id: Uuid,
) -> Result<bool> {
	Ok(native::query(
		&Query::select()
			.column(Alias::new("unit_id"))
			.from(Alias::new("memory_run_reads"))
			.and_where(Expr::col("run_id").eq(Expr::value(run_id)))
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(tx)
	.await?
	.is_some())
}

/// Why a Run's memory read journal no longer holds, or `None` while it does.
/// A changed, withdrawn, deleted or expired source is `Invalidated`; a changed
/// participant or provider is `Configuration`; lost access is `Authority`.
///
/// Built-in Memory (#852 decision 8, ADR 0126) evicts, corrects, deletes and
/// reconciles its Units automatically, and its failures are tool errors, never
/// a Run stop. For it a read Unit that changed, left the bank or expired is not
/// a failure: the Run already holds what it read, and Run-start hydration drops
/// that Unit from later inferences. Lost authority still fails, and so does a
/// withdrawn source behind a read Unit, such as revoked or expired Research.
pub(crate) async fn invalidity(lease: &mut Lease<'_>, run_id: Uuid) -> Result<Option<Failure>> {
	// Error kinds of the shared helpers: `Conflict` reports a changed or removed
	// source, `Forbidden` lost authority.
	let source = |error: Error| match error {
		Error::Conflict(_) => Ok(Some(Failure::Invalidated)),
		Error::Forbidden => Ok(Some(Failure::Authority)),
		error => Err(error),
	};
	let binding_change = |error: Error| match error {
		Error::Conflict(_) | Error::NotFound(_) | Error::Invalid(_) => {
			Ok(Some(Failure::Configuration))
		}
		Error::Forbidden => Ok(Some(Failure::Authority)),
		error => Err(error),
	};
	let cached_run = lease
		.access()
		.and_then(|access| access.state_metadata(run_id));
	let run = if let Some(run) = cached_run {
		Some(run)
	} else {
		crate::database::query_as::<RunMetadata>(
			&Query::select()
				.column(ColumnRef::Asterisk)
				.from(Alias::new("task_executions"))
				.and_where(Expr::col("id").eq(Expr::value(run_id)))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_optional(&mut **lease.tx())
		.await?
	};
	let Some(run) = run else {
		return Ok(Some(Failure::Authority));
	};
	let binding = match if lease
		.access()
		.and_then(|access| access.state_binding_exists(run_id))
		== Some(false)
	{
		Ok(None)
	} else {
		bindings::load(&mut **lease.tx(), &run).await
	} {
		Ok(binding) => binding,
		Err(error) => return binding_change(error),
	};
	let cached_reads = lease
		.access()
		.and_then(|access| access.state_memory_reads(run_id));
	let reads = if let Some(reads) = cached_reads {
		reads
	} else {
		has_reads(&mut **lease.tx(), run_id).await?
	};
	let Some(binding) = binding else {
		return Ok(reads.then_some(Failure::Authority));
	};
	let builtin = binding.provider.id
		== aidash_domain::registry::bindings::memory_defaults::MEMORY_ID
		&& binding.provider.version == aidash_domain::registry::bindings::memory_defaults::VERSION;
	if !reads {
		return Ok(None);
	}
	if let Err(error) = units::authorize(lease, &binding.bank, "memory.read").await {
		return binding_change(error);
	}
	let policy = match crate::apps::knowledge::services::native_memory::policy(
		lease,
		&binding.bank.tenant,
		&binding.provider,
	)
	.await
	{
		Ok(policy) => policy,
		Err(error) => return binding_change(error),
	};
	// The journal spans the whole Run. Each bounded page still validates every
	// delivered revision; accumulated dependencies must never be sampled away.
	let page_size = policy.bounds.max_graph_visits.min(256) as u64;
	let mut cursor: Option<(Uuid, i64)> = None;
	loop {
		let mut query = Query::select();
		query
			.columns(["unit_id", "revision", "source_references"].map(Alias::new))
			.from(Alias::new("memory_run_reads"))
			.and_where(Expr::col("run_id").eq(Expr::value(run_id)))
			.order_by(Alias::new("unit_id"), Order::Asc)
			.order_by(Alias::new("revision"), Order::Asc)
			.limit(page_size);
		if let Some((unit, revision)) = cursor {
			query.cond_where(
				Condition::any()
					.add(Expr::col("unit_id").gt(Expr::value(unit)))
					.add(
						Condition::all()
							.add(Expr::col("unit_id").eq(Expr::value(unit)))
							.add(Expr::col("revision").gt(Expr::value(revision))),
					),
			);
		}
		let reads = native::query(&query.to_string(PostgresQueryBuilder))
			.fetch_all(&mut **lease.tx())
			.await?;
		if reads.is_empty() {
			return Ok(None);
		}
		for read in reads {
			let id: Uuid = read.try_get("unit_id")?;
			let revision: i64 = read.try_get("revision")?;
			cursor = Some((id, revision));
			let references: Option<ReadSources> = read.try_get("source_references")?;
			let Some(unit) = units::load(lease, id, false).await? else {
				if builtin {
					if let Some(references) = references {
						if let Err(error) =
							check_retained_bank(lease, &binding.bank, &references.bank).await
						{
							return source(error);
						}
						if let Err(error) = units::sources_in_reader(
							lease,
							references.bank.thread,
							&references.evidence,
							policy.bounds.max_graph_visits,
							&mut 0,
							Some(run_id),
							units::UnitChanges::Forgive,
						)
						.await
						{
							return source(error);
						}
					} else if let Err(error) =
						check_historical_bank(lease, &binding.bank, id, revision).await
					{
						return source(error);
					}
					continue;
				}
				return Ok(Some(Failure::Invalidated));
			};
			// Authority over another Thread's Unit is checked before any change
			// to it is forgiven: losing it fails the Run even then.
			if builtin
				&& !read_allowed(
					lease,
					&unit,
					&run,
					&binding.bank.tenant,
					policy.bounds.max_graph_visits,
				)
				.await?
			{
				return Ok(Some(Failure::Authority));
			}
			if unit.bank.thread != run.thread_id {
				if !builtin {
					return Ok(Some(Failure::Authority));
				}
				if let Err(error) = units::authorize(lease, &unit.bank, "memory.read").await {
					return source(error);
				}
			}
			if builtin {
				if unit.stale {
					return Ok(Some(Failure::Invalidated));
				}
				if let Some(references) = references {
					if let Err(error) = units::sources_in_reader(
						lease,
						references.bank.thread,
						&references.evidence,
						policy.bounds.max_graph_visits,
						&mut 0,
						Some(run_id),
						units::UnitChanges::Forgive,
					)
					.await
					{
						return source(error);
					}
					continue;
				}
				// A Unit that changed, left the bank or expired is forgiven, but
				// a withdrawn source behind it (revoked or expired Research, ADR
				// 0046) still invalidates the Run: its earlier memory_recall and
				// memory_reflect results quote that source, Run-start hydration
				// refreshes only MemoryRecall events and Research redaction does
				// not recognize memory results.
				if let Err(error) = units::sources_in_reader(
					lease,
					unit.bank.thread,
					&[Evidence::Unit {
						bank: unit.bank.clone(),
						id: unit.id,
						revision,
					}],
					policy.bounds.max_graph_visits,
					&mut 0,
					Some(run_id),
					units::UnitChanges::Forgive,
				)
				.await
				{
					return source(error);
				}
				continue;
			}
			if !unit.visible() || unit.revision != revision {
				return Ok(Some(Failure::Invalidated));
			}
			let policy = match units::unexpired(lease, &unit).await {
				Ok(policy) => policy,
				Err(error) => return source(error),
			};
			if let Err(error) = units::current_for_run(
				lease,
				unit.bank.thread,
				&[Evidence::Unit {
					bank: unit.bank.clone(),
					id: unit.id,
					revision: unit.revision,
				}],
				policy.bounds.max_graph_visits,
				Some(run_id),
			)
			.await && let Some(failure) = source(error)?
			{
				return Ok(Some(failure));
			}
		}
	}
}

#[cfg(test)]
#[path = "memory_reads/tests.rs"]
mod tests;
