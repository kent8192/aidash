//! Deletion excludes immediately; body purge is a durable, idempotent PostgreSQL job.
use super::{access::Lease, native_memory as repository, units};
use crate::apps::knowledge::models::memory_units::MemoryBank;
use crate::{Error, Result, database::native, store::Store};
use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
use aidash_domain::memory::{Bank, Change, Mutation, Retention, Unit};
use chrono::{Duration, Utc};
use reinhardt::core::exception::Error as FrameworkError;
use reinhardt::db::orm::{Model, execution::convert_values};
use reinhardt::query::{
	Alias, ColumnRef, Expr, ExprTrait, OnConflict, Order, PostgresQueryBuilder, Query,
	QueryStatementBuilder,
};
mod dependencies;

const MAINTENANCE: TenancyScope =
	TenancyScope::Deployment(DeploymentScopeReason::SemanticMaintenance);

pub(crate) async fn schedule(
	lease: &mut Lease<'_>,
	bank: uuid::Uuid,
	unit: &Unit,
	retention: &Retention,
) -> Result<()> {
	let now = Utc::now();
	native::query(
		&Query::insert()
			.into_table(Alias::new("memory_purge_jobs"))
			.columns(
				[
					"unit_id",
					"bank_id",
					"revision",
					"purge_after",
					"backup_until",
					"state",
					"updated_at",
					"tenant",
				]
				.map(Alias::new),
			)
			.from_subquery(
				Query::select()
					.expr(Expr::value(unit.id))
					.expr(Expr::value(bank))
					.expr(Expr::value(unit.revision))
					.expr(Expr::value(
						now + Duration::seconds(i64::from(retention.purge_after_seconds)),
					))
					.expr(Expr::value(
						now + Duration::days(i64::from(retention.backup_days)),
					))
					.expr(Expr::value("pending"))
					.expr(Expr::value(now))
					.expr(crate::database::scope::tenant_of(
						"memory_banks",
						"id",
						bank,
					))
					.to_owned(),
			)
			.on_conflict(
				OnConflict::column(Alias::new("unit_id"))
					.do_nothing()
					.to_owned(),
			)
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut **lease.tx())
	.await?;
	Ok(())
}

pub(crate) async fn history(
	lease: &mut Lease<'_>,
	unit: &Unit,
	retention: &Retention,
) -> Result<()> {
	let boundary = unit
		.revision
		.saturating_sub(retention.history_versions as i64);
	let (sql, values) = Query::delete()
		.from_table(Alias::new("memory_history"))
		.and_where(Expr::col("unit_id").eq(Expr::value(unit.id)))
		.and_where(
			reinhardt::query::Condition::any()
				.add(Expr::col("revision").lte(boundary))
				.add(Expr::col("updated_at").lt(Expr::value(
					Utc::now() - Duration::days(i64::from(retention.history_days)),
				))),
		)
		.build(PostgresQueryBuilder);
	// Unbounded until #744 splits it into batches.
	crate::database::limits::execute_unlimited(&mut **lease.tx(), &sql, convert_values(values))
		.await?;
	Ok(())
}

pub(crate) async fn sweep(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
) -> Result<usize> {
	let rows = native::query(
		&Query::select()
			.columns(["unit_id", "bank_id", "attempts"].map(Alias::new))
			.from(Alias::new("memory_purge_jobs"))
			.and_where(Expr::col("state").eq("pending"))
			.and_where(Expr::col("purge_after").lte(Expr::value(Utc::now())))
			.and_where(Expr::col("next_attempt").lte(Expr::value(Utc::now())))
			.order_by(Alias::new("updated_at"), Order::Asc)
			.order_by(Alias::new("unit_id"), Order::Asc)
			.limit(32)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(store.pool.in_scope(&MAINTENANCE))
	.await?;
	let mut completed = 0;
	for row in rows {
		let id = row.try_get("unit_id")?;
		let attempts: i32 = row.try_get("attempts")?;
		let mut max_retries = None;
		let bank: uuid::Uuid = row.try_get("bank_id")?;
		let result = Lease::scoped_deployment(
			outside,
			store,
			DeploymentScopeReason::SemanticMaintenance,
			async |lease| {
				let thread: uuid::Uuid = native::query_scalar(
					&Query::select()
						.column(Alias::new("thread_id"))
						.from(Alias::new("memory_banks"))
						.and_where(Expr::col("id").eq(Expr::value(bank)))
						.and_where(crate::database::scope::in_deployment(
							"home",
							store.deployment.as_str(),
						))
						.to_string(PostgresQueryBuilder),
				)
				.scalar_optional(&mut **lease.tx())
				.await?
				.ok_or(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotVisible,
				))?;
				repository::lock_thread(lease, thread, true).await?;
				// The bank settings (2650) and the bank (2660), then every Unit and
				// gate this purge writes (2800 to 2865), then its job (2980).
				repository::claim_bank_by_id(lease, bank).await?;
				let settings = super::bank_settings::get_by_id(lease, bank).await?.ok_or(
					Error::ForbiddenBecause(aidash_domain::ForbiddenReason::NotVisible),
				)?;
				let unit = units::require(lease, id, true).await?;
				// A person's deletion copied the quote into marks and notices.
				let copies = super::deletion_marks::hold_copies(lease, id).await?;
				let mut job_query = Query::select();
				job_query
					.column(ColumnRef::Asterisk)
					.from(Alias::new("memory_purge_jobs"))
					.and_where(Expr::col("unit_id").eq(Expr::value(id)));
				let job = crate::database::lock_order::query_one(
					lease.tx().as_mut(),
					crate::database::lock_order::LockResource::MemoryPurgeJobs,
					vec![crate::database::lock_order::LockKey::Uuid(id)],
					crate::database::lock_order::LockMode::Update,
					None,
					job_query,
				)
				.await?;
				if job.try_get::<String>("state")? != "pending"
					|| job.try_get::<i32>("attempts")? != attempts
				{
					return Ok(false);
				}
				if !unit.deleted || job.try_get::<i64>("revision")? != unit.revision {
					return Err(Error::Conflict("purge deletion fence changed".into()));
				}
				let policy = crate::semantic::native_memory::policy(
					lease,
					&unit.bank.tenant,
					&settings.provider,
				)
				.await?;
				max_retries = Some(policy.bounds.max_retries);
				super::deletion_marks::redact(lease, id, copies).await?;
				native::query(
					&Query::delete()
						.from_table(Alias::new("memory_unit_retention"))
						.and_where(Expr::col("unit_id").eq(Expr::value(id)))
						.to_string(PostgresQueryBuilder),
				)
				.execute(&mut **lease.tx())
				.await?;
				let affected_banks =
					dependencies::erase(lease, &unit, bank, &policy.bounds).await?;
				// A model result can quote several units. Clearing the bank's result
				// bodies avoids claiming substring matching proves complete erasure.
				let operations = Query::select()
					.column(Alias::new("id"))
					.from(Alias::new("memory_model_operations"))
					.and_where(
						Expr::col("bank_id").is_in(affected_banks.into_iter().map(Expr::value)),
					)
					.to_owned();
				native::query(
					&Query::update()
						.table(Alias::new("memory_model_attempts"))
						.value_expr(Alias::new("output"), Expr::value(None::<serde_json::Value>))
						.value_expr(Alias::new("state"), Expr::value("purged"))
						.and_where(Expr::col("operation_id").in_subquery(operations))
						.to_string(PostgresQueryBuilder),
				)
				.execute(&mut **lease.tx())
				.await?;
				// Existing cleanup rows enumerate every physical vector generation.
				let points = Query::select()
					.column(Alias::new("id"))
					.from(Alias::new("semantic_points"))
					.and_where(Expr::col("entry_id").eq(Expr::value(id)))
					.to_owned();
				native::query(
					&Query::delete()
						.from_table(Alias::new("semantic_vectors"))
						.and_where(Expr::col("id").in_subquery(points))
						.to_string(PostgresQueryBuilder),
				)
				.execute(&mut **lease.tx())
				.await?;
				native::query(
					&Query::update()
						.table(Alias::new("memory_purge_jobs"))
						.value_expr(Alias::new("state"), Expr::value("purged"))
						.value(Alias::new("attempts"), attempts.saturating_add(1))
						.value(Alias::new("last_error"), None::<String>)
						.value_expr(Alias::new("updated_at"), Expr::value(Utc::now()))
						.and_where(Expr::col("unit_id").eq(Expr::value(id)))
						.to_string(PostgresQueryBuilder),
				)
				.execute(&mut **lease.tx())
				.await?;
				Ok(true)
			},
		)
		.await;
		match result {
			Ok(true) => completed += 1,
			Ok(false) => {}
			Err(error) => {
				// A failing oldest deletion cannot stop later banks or indexing.
				// Store only redacted categories and the finite retry outcome.
				let code = match error {
					Error::ForbiddenBecause(_) => "purge_authority_unavailable",
					Error::Conflict(_) => "purge_dependency_limit_or_fence",
					_ => "purge_storage_unavailable",
				};
				// Do not consume a retry before its policy could be loaded, or
				// because the database could not serve this attempt (#728).
				let attempt = if max_retries.is_some() && !error.is_transient_database() {
					attempts.saturating_add(1)
				} else {
					attempts
				};
				let state = if max_retries.is_none_or(|limit| (attempt as usize) < limit) {
					"pending"
				} else {
					"failed"
				};
				outside.continue_after(error)?;
				store
					.pool
					.scoped_with(outside, &MAINTENANCE, async |tx| {
						native::query(
							&Query::update()
								.table(Alias::new("memory_purge_jobs"))
								.value(Alias::new("attempts"), attempt)
								.value(Alias::new("state"), state)
								.value(Alias::new("last_error"), code)
								.value(Alias::new("updated_at"), Utc::now())
								.value(
									Alias::new("next_attempt"),
									Utc::now() + Duration::seconds(30),
								)
								.and_where(Expr::col("unit_id").eq(Expr::value(id)))
								.and_where(Expr::col("state").eq("pending"))
								.and_where(Expr::col("attempts").eq(attempts))
								.to_string(PostgresQueryBuilder),
						)
						.execute(&mut **tx)
						.await?;
						Ok(())
					})
					.await?;
			}
		}
	}
	Ok(completed)
}

/// Delete every Unit that a Run is an origin of, and have its body purged without
/// the usual delay. The purge also clears what other Units, candidates and model
/// results copied from them. Candidates that quote the Run's journal are cleared
/// here, because they may never have become Units.
pub(crate) async fn erase_run(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	run: uuid::Uuid,
) -> Result<()> {
	let derived = |column: &'static str| {
		let origins = |table: &'static str, origin: &'static str| {
			Query::select()
				.column(Alias::new("unit_id"))
				.from(Alias::new(table))
				.and_where(Expr::col(origin).eq(Expr::value(run)))
				.to_owned()
		};
		Expr::col(column)
			.in_subquery(origins("memory_unit_run_origins", "run_id"))
			.or(Expr::col(column).in_subquery(origins("memory_unit_origins", "origin_run")))
	};
	loop {
		// orm-query-exception: `derived` filters by a subquery on another table
		let live = Query::select()
			.column(Alias::new("bank_id"))
			.from(Alias::new("memory_units"))
			.and_where(Expr::col("deleted").eq(false))
			.and_where(derived("id"))
			.limit(1)
			.to_string(PostgresQueryBuilder);
		let bank: Option<uuid::Uuid> = store
			.pool
			.scoped_with(outside, &MAINTENANCE, async |tx| {
				native::query_scalar(&live).scalar_optional(&mut **tx).await
			})
			.await?;
		let Some(bank) = bank else {
			break;
		};
		Lease::scoped_deployment(
			outside,
			store,
			DeploymentScopeReason::SemanticMaintenance,
			async |lease| {
				let row = MemoryBank::objects()
					.filter(MemoryBank::field_id().eq(bank))
					.all_with_executor(&mut **lease.tx())
					.await
					.map_err(FrameworkError::from)?
					.pop()
					.ok_or_else(|| Error::NotFound("memory bank".into()))?;
				let owner = Bank {
					home: row.home,
					tenant: row.tenant,
					thread: row.thread_id(),
					participant: row.participant_id(),
				};
				repository::lock_thread(lease, owner.thread, true).await?;
				repository::claim_bank_by_id(lease, bank).await?;
				let provider = super::bank_settings::get_by_id(lease, bank)
					.await?
					.ok_or_else(|| Error::NotFound("memory bank settings".into()))?
					.provider;
				let policy =
					crate::semantic::native_memory::policy(lease, &owner.tenant, &provider).await?;
				let units = native::query(
					// orm-query-exception: `derived` filters by a subquery on another table
					&Query::select()
						.columns(["id", "revision"].map(Alias::new))
						.from(Alias::new("memory_units"))
						.and_where(Expr::col("bank_id").eq(Expr::value(bank)))
						.and_where(Expr::col("deleted").eq(false))
						.and_where(derived("id"))
						.order_by(Alias::new("id"), Order::Asc)
						.limit(policy.bounds.max_candidates as u64)
						.to_string(PostgresQueryBuilder),
				)
				.fetch_all(&mut **lease.tx())
				.await?;
				if units.is_empty() {
					return Ok(());
				}
				let mutation = Mutation {
					operation_id: uuid::Uuid::now_v7(),
					provider,
					bank: owner,
					changes: units
						.iter()
						.map(|unit| {
							Ok(Change::Delete {
								id: unit.try_get("id")?,
								expected_revision: unit.try_get("revision")?,
							})
						})
						.collect::<Result<_>>()?,
				};
				let projection =
					repository::preload_projection(lease, Some(bank), &mutation, &policy, false)
						.await?;
				repository::mutate_with_receipt(
					lease,
					&mutation,
					&policy.bounds,
					None,
					None,
					projection,
				)
				.await?;
				Ok(())
			},
		)
		.await?;
	}
	let now = Utc::now();
	store
		.pool
		.scoped_with(outside, &MAINTENANCE, async |tx| {
			native::query(
				&dependencies::empty_body(
					Query::update()
						.table(Alias::new("memory_candidates"))
						.value(Alias::new("evidence"), serde_json::json!([]))
						.value(Alias::new("state"), "invalidated")
						.value_expr(Alias::new("revision"), Expr::col("revision").add(1_i64))
						.value(Alias::new("updated_at"), now),
				)
				.and_where(dependencies::contains_journal_range(run))
				.to_string(PostgresQueryBuilder),
			)
			.execute(&mut **tx)
			.await?;
			native::query(
				// orm-query-exception: `derived` filters by a subquery on another table
				&Query::update()
					.table(Alias::new("memory_purge_jobs"))
					.value(Alias::new("purge_after"), now)
					.and_where(Expr::col("state").eq("pending"))
					.and_where(Expr::col("purge_after").gt(Expr::value(now)))
					.and_where(derived("unit_id"))
					.to_string(PostgresQueryBuilder),
			)
			.execute(&mut **tx)
			.await?;
			Ok(())
		})
		.await
}
