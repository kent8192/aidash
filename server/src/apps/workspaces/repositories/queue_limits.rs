//! The person-owned protective concurrency ceiling of each Work Queue in a
//! Conducted Thread (ADR 0193). The Conductor's Topology document never
//! carries it: only a person's queue limit control writes here, keyed by
//! (Thread, queue), and every edit names the revision it read.
use crate::{Error, Result, database::native};
use aidash_domain::topology::work_queue::QueueLimit;
use chrono::{DateTime, Utc};
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::query::{
	Alias, Expr, ExprTrait, Order, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use uuid::Uuid;

/// One person-set limit, as the Graph View reads it back.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub(crate) struct Limit {
	pub queue: String,
	pub max_concurrency: u32,
	pub why_limit: String,
	pub revision: i64,
	/// The person who set it, as the Tenant's policy names them.
	pub updated_by: String,
	pub updated_at: DateTime<Utc>,
}

/// What a write answered: the stored limit, or the cleared state.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, JsonSchema)]
pub(crate) struct Applied {
	/// `None` after a clear: the queue scales unbounded-but-scaled.
	pub limit: Option<Limit>,
	/// The revision the client should name next; 0 only before the first write.
	pub revision: i64,
}

/// Every limit of a Thread, by queue name.
pub(crate) async fn all(
	tx: &mut dyn TransactionExecutor,
	thread: Uuid,
) -> Result<(BTreeMap<String, Limit>, BTreeMap<String, i64>)> {
	let rows = native::query(
		&Query::select()
			.columns(
				[
					"queue",
					"cleared",
					"max_concurrency",
					"why_limit",
					"revision",
					"updated_by",
					"updated_at",
				]
				.map(Alias::new),
			)
			.from(Alias::new("thread_queue_limits"))
			.and_where(Expr::col("thread_id").eq(Expr::value(thread)))
			.order_by(Alias::new("queue"), Order::Asc)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(&mut *tx)
	.await?;
	let mut limits = BTreeMap::new();
	let mut cleared = BTreeMap::new();
	for row in rows {
		if row.try_get::<bool>("cleared")? {
			cleared.insert(row.try_get("queue")?, row.try_get("revision")?);
			continue;
		}
		let max_concurrency: i64 = row.try_get("max_concurrency")?;
		let limit = Limit {
			queue: row.try_get("queue")?,
			max_concurrency: max_concurrency as u32,
			why_limit: row.try_get("why_limit")?,
			revision: row.try_get("revision")?,
			updated_by: row.try_get("updated_by")?,
			updated_at: row.try_get("updated_at")?,
		};
		limits.insert(limit.queue.clone(), limit);
	}
	Ok((limits, cleared))
}

/// The ceiling each queue dispatches under, for the runtime's scaler.
pub(crate) async fn caps(
	tx: &mut dyn TransactionExecutor,
	thread: Uuid,
) -> Result<BTreeMap<String, u32>> {
	Ok(all(tx, thread)
		.await?
		.0
		.into_iter()
		.map(|(queue, limit)| (queue, limit.max_concurrency))
		.collect())
}

/// Set, replace or clear a Thread queue's person-owned limit. `limit` is
/// `None` to clear it. `expected_revision` is the revision the person read;
/// 0 means no limit was set yet.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn write(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	thread: Uuid,
	queue: &str,
	limit: Option<&QueueLimit>,
	expected_revision: i64,
	by: &str,
) -> Result<Applied> {
	let stored: Option<i64> = crate::database::lock_order::scalar_optional(
		&mut *tx,
		crate::database::lock_order::LockResource::ThreadQueueLimits,
		vec![crate::database::lock_order::LockKey::Text(format!(
			"{tenant}:{thread}:{queue}"
		))],
		crate::database::lock_order::LockMode::Update,
		None,
		Query::select()
			.column(Alias::new("revision"))
			.from(Alias::new("thread_queue_limits"))
			.and_where(Expr::col("tenant").eq(tenant.to_owned()))
			.and_where(Expr::col("thread_id").eq(Expr::value(thread)))
			.and_where(Expr::col("queue").eq(queue.to_owned()))
			.to_owned(),
	)
	.await?;
	if stored.unwrap_or(0) != expected_revision {
		return Err(Error::Conflict(
			"Read the current queue limit before changing it.".into(),
		));
	}
	let now = Utc::now();
	match (stored, limit) {
		// Clearing when nothing was set is the state the person already read.
		(None, None) => Ok(Applied {
			limit: None,
			revision: 0,
		}),
		(None, Some(limit)) => {
			native::query(
				&Query::insert()
					.into_table(Alias::new("thread_queue_limits"))
					.columns(
						[
							"tenant",
							"thread_id",
							"queue",
							"max_concurrency",
							"why_limit",
							"revision",
							"updated_by",
							"updated_at",
						]
						.map(Alias::new),
					)
					.values_panic([
						reinhardt::query::IntoValue::into_value(tenant.to_owned()),
						reinhardt::query::IntoValue::into_value(thread),
						reinhardt::query::IntoValue::into_value(queue.to_owned()),
						reinhardt::query::IntoValue::into_value(i64::from(limit.max_concurrency)),
						reinhardt::query::IntoValue::into_value(limit.why_limit.clone()),
						reinhardt::query::IntoValue::into_value(1_i64),
						reinhardt::query::IntoValue::into_value(by.to_owned()),
						reinhardt::query::IntoValue::into_value(now),
					])
					.to_string(PostgresQueryBuilder),
			)
			.execute(&mut *tx)
			.await?;
			Ok(Applied {
				limit: Some(Limit {
					queue: queue.to_owned(),
					max_concurrency: limit.max_concurrency,
					why_limit: limit.why_limit.clone(),
					revision: 1,
					updated_by: by.to_owned(),
					updated_at: now,
				}),
				revision: 1,
			})
		}
		(Some(revision), Some(limit)) => {
			native::query(
				&Query::update()
					.table(Alias::new("thread_queue_limits"))
					.value(
						Alias::new("max_concurrency"),
						i64::from(limit.max_concurrency),
					)
					.value(Alias::new("why_limit"), limit.why_limit.clone())
					.value(Alias::new("cleared"), false)
					.value(Alias::new("revision"), revision + 1)
					.value(Alias::new("updated_by"), by.to_owned())
					.value(Alias::new("updated_at"), now)
					.and_where(Expr::col("tenant").eq(tenant.to_owned()))
					.and_where(Expr::col("thread_id").eq(Expr::value(thread)))
					.and_where(Expr::col("queue").eq(queue.to_owned()))
					.to_string(PostgresQueryBuilder),
			)
			.execute(&mut *tx)
			.await?;
			Ok(Applied {
				limit: Some(Limit {
					queue: queue.to_owned(),
					max_concurrency: limit.max_concurrency,
					why_limit: limit.why_limit.clone(),
					revision: revision + 1,
					updated_by: by.to_owned(),
					updated_at: now,
				}),
				revision: revision + 1,
			})
		}
		(Some(revision), None) => {
			native::query(
				&Query::update()
					.table(Alias::new("thread_queue_limits"))
					.value(Alias::new("cleared"), true)
					.value(Alias::new("revision"), revision + 1)
					.value(Alias::new("updated_by"), by.to_owned())
					.value(Alias::new("updated_at"), now)
					.and_where(Expr::col("tenant").eq(tenant.to_owned()))
					.and_where(Expr::col("thread_id").eq(Expr::value(thread)))
					.and_where(Expr::col("queue").eq(queue.to_owned()))
					.to_string(PostgresQueryBuilder),
			)
			.execute(&mut *tx)
			.await?;
			Ok(Applied {
				limit: None,
				revision: revision + 1,
			})
		}
	}
}
