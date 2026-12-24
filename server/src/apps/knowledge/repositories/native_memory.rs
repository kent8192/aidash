//! Memory bank locks, identity resolution, and bounded audit record capacity.
use super::{access::Lease, units};
use crate::database::lock_order::{self, GatewayLock, LockKey, LockMode, LockResource};
use crate::{Error, Result, database::native};
use aidash_domain::memory::{Bank, Evidence};
use reinhardt::query::{
	Alias, Expr, ExprTrait, Func, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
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

/// Take a bank for a change before anything reads it. A held lock is never
/// strengthened, so this comes before the authorization that would share the bank.
pub(crate) async fn claim_bank_by_id(lease: &mut Lease<'_>, id: Uuid) -> Result<()> {
	lock_order::lock_one_held::<lock_order::MemoryBanks, lock_order::Update>(lease.tx(), id)
		.await?
		.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotVisible,
		))?;
	Ok(())
}

/// What work on `bank` meets later, in order: its `sources`, and the bank
/// itself, for update when the work `writes`. The caller holds the Thread, and
/// calls this before it authorizes.
pub(crate) async fn hold_bank(
	lease: &mut Lease<'_>,
	bank: &Bank,
	sources: &[Evidence],
	writes: bool,
) -> Result<()> {
	let binding_runs = units::prelock_evidence_sources(lease, bank.thread, sources).await?;
	let Some(id) = bank_id(lease, bank, false).await? else {
		return Ok(());
	};
	if writes {
		claim_bank_by_id(lease, id).await?;
	}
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

/// Audit receipts and engine jobs have an explicit finite bank capacity.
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
