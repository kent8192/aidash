//! Native memory bank locks, identity resolution, and bounded audit record capacity.
use super::access::Lease;
use crate::{Error, Result, database::native};
use aidash_domain::memory::Bank;
use reinhardt::query::{
	Alias, Expr, ExprTrait, Func, LockType, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use uuid::Uuid;

pub(crate) async fn lock_thread(
	lease: &mut Lease<'_>,
	thread: Uuid,
	exclusive: bool,
) -> Result<()> {
	let found = native::query(
		&Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("threads"))
			.and_where(Expr::col("id").eq(Expr::value(thread)))
			// Memory locks the Thread before reading Runs; a Run step may
			// lock its Run before inserting an event referencing the Thread.
			// NO KEY UPDATE still serializes memory writers but permits the
			// foreign key's KEY SHARE, avoiding the inverse-order deadlock.
			.lock(if exclusive {
				LockType::NoKeyUpdate
			} else {
				LockType::Share
			})
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut **lease.tx())
	.await?;
	if found.is_none() {
		return Err(Error::Forbidden);
	}
	Ok(())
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
	native::query(
		&Query::insert()
			.into_table(Alias::new("memory_banks"))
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
			)
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut **lease.tx())
	.await?;
	Ok(Some(id))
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
