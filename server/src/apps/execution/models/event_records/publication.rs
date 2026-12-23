//! The physical transaction owns its pending rows, including across erased
//! executor borrows and nested ORM savepoints. The temporary relation survives
//! connection reuse empty. No pending ordinal ever enters a public cursor.

use reinhardt::core::exception::{DatabaseError, DatabaseErrorKind};
use reinhardt::db::backends::{TransactionExecutor, error::Result};
use reinhardt::db::orm::execution::convert_values;
use reinhardt::query::{
	Alias, Expr, ExprTrait as _, Order, PostgresQueryBuilder, Query, QueryStatementBuilder,
	SimpleExpr,
};
use std::collections::BTreeMap;
use std::time::Instant;
use uuid::Uuid;

mod progress;

/// No build or runtime flag can admit an immediate writer in production.
#[derive(Clone, Copy)]
pub(crate) enum Mode {
	Commit,
	#[cfg(test)]
	Legacy,
}

impl Mode {
	pub(crate) fn marker(self) -> &'static str {
		match self {
			Self::Commit => "staged",
			#[cfg(test)]
			Self::Legacy => "legacy-test",
		}
	}
}

pub(super) const SEQUENCE_LOCK: i64 = 71003201;

fn lock_error(error: crate::Error) -> reinhardt::core::exception::Error {
	match error {
		crate::Error::Framework(inner) => inner,
		other => DatabaseError::new(DatabaseErrorKind::Transaction, other.to_string()).into(),
	}
}

pub(super) async fn try_sequence(tx: &mut dyn TransactionExecutor) -> Result<bool> {
	crate::database::lock_order::try_advisory_xact(
		tx,
		crate::database::lock_order::LockResource::AdvisoryEventPublicationSequence,
		crate::database::lock_order::LockKey::All,
		vec![Expr::value(SEQUENCE_LOCK).into()],
	)
	.await
	.map_err(lock_error)
}

pub(crate) const SETTING: &str = "aidash.event_publication";
pub(super) const BUFFER: &str = "aidash_pending_events";

pub(super) async fn open(tx: &mut dyn TransactionExecutor) -> Result<bool> {
	let (sql, values) = Query::select()
		.expr_as(
			Expr::cust("public.aidash_open_event_buffer()"),
			Alias::new("staged"),
		)
		.build(PostgresQueryBuilder);
	Ok(tx
		.fetch_one(&sql, convert_values(values))
		.await?
		.get::<bool>("staged")?)
}

pub(super) async fn pending(tx: &mut dyn TransactionExecutor) -> Result<bool> {
	let (sql, values) = Query::select()
		.expr_as(
			Expr::cust(
				"current_setting('aidash.event_publication', true) IS NOT DISTINCT FROM 'pending'",
			),
			Alias::new("pending"),
		)
		.build(PostgresQueryBuilder);
	Ok(tx
		.fetch_one(&sql, convert_values(values))
		.await?
		.get("pending")?)
}

fn invariant(reason: &'static str) -> reinhardt::core::exception::Error {
	DatabaseError::new(DatabaseErrorKind::Transaction, reason).into()
}

struct Attempt {
	started: Instant,
	stream: i64,
	subject: i64,
	backend_pid: i32,
	event_count: i64,
	buffer_bytes: i64,
	sent: Instant,
	reply: Option<Instant>,
	acquired: Option<bool>,
}

impl Attempt {
	fn sample(&self, confirmed: bool, end: Instant) -> Sample {
		let end_known = confirmed && self.acquired.is_some();
		let wait_us = self
			.reply
			.map(|reply| reply.duration_since(self.sent).as_micros() as u64);
		let hold_us = self
			.reply
			.filter(|_| end_known && self.acquired == Some(true))
			.map(|reply| end.duration_since(reply).as_micros() as u64);
		Sample {
			wait_us,
			hold_us,
			end_known,
		}
	}

	fn record(&self, committed: bool, confirmed: bool) {
		let end = Instant::now();
		let Sample {
			wait_us,
			hold_us,
			end_known,
		} = self.sample(confirmed, end);
		let outcome = if !end_known {
			"unknown"
		} else if self.acquired == Some(false) {
			"busy"
		} else if committed {
			"committed"
		} else {
			"rolled_back"
		};
		tracing::info!(
			target: "aidash::event_publication",
			backend_pid = self.backend_pid, event_count = self.event_count,
			buffer_bytes = self.buffer_bytes, acquired = self.acquired,
			wait_us, hold_us, end_known, outcome,
			"event sequence lock"
		);
		if end_known && self.acquired == Some(false) {
			progress::observe(
				self.stream,
				self.subject,
				Some(end.duration_since(self.started)),
			);
		} else if end_known && committed {
			progress::observe(self.stream, self.subject, None);
		}
	}
}

#[derive(Debug, PartialEq, Eq)]
struct Sample {
	wait_us: Option<u64>,
	hold_us: Option<u64>,
	end_known: bool,
}

/// Lives through the outer COMMIT or ROLLBACK reply. If that future is
/// cancelled there is no evidence of when PostgreSQL released the lock.
#[derive(Default)]
pub(crate) struct Publication(Option<Attempt>);

impl Drop for Publication {
	fn drop(&mut self) {
		if let Some(attempt) = self.0.take() {
			attempt.record(false, false);
		}
	}
}

impl Publication {
	/// A SQL rejection at COMMIT (for example a deferred constraint) differs
	/// from a lost reply. Preserve the original driver cause in both cases.
	/// A transaction without events needs the same distinction: its changes
	/// may be durable, so a caller must not repeat them as if they were lost.
	pub(crate) fn committed(self, reply: Result<()>) -> Result<()> {
		match reply {
			Ok(()) => {
				self.finished(true, true);
				Ok(())
			}
			Err(cause) => {
				let rejected =
					cause
						.database_error()
						.and_then(|db| db.code())
						.is_some_and(|code| {
							code.len() == 5
								&& !code.starts_with("08")
								&& !code.starts_with("57P0")
								&& code != "40003"
						});
				self.finished(false, rejected);
				if rejected {
					Err(cause)
				} else {
					Err(DatabaseError::new(
						DatabaseErrorKind::Transaction,
						"commit unconfirmed; reconcile the original operation",
					)
					.with_code("08007")
					.with_source(cause)
					.into())
				}
			}
		}
	}

	fn finished(mut self, committed: bool, confirmed: bool) {
		if let Some(attempt) = self.0.take() {
			attempt.record(committed, confirmed);
		}
	}

	/// BoundedTransaction::rollback returns Ok without contacting PostgreSQL
	/// after a lost statement reply. That is not evidence of a lock release.
	pub(crate) fn aborted(self, cause: &reinhardt::core::exception::Error, rollback_ok: bool) {
		let lost = cause.database_error().is_some_and(|error| {
			matches!(
				error.kind(),
				DatabaseErrorKind::Connection | DatabaseErrorKind::Timeout
			)
		});
		self.finished(false, rollback_ok && !lost);
	}

	/// Called exactly once, after audit and memory preparation. The caller
	/// owns termination even when a preflight or the final INSERT fails.
	pub(crate) async fn flush(
		&mut self,
		tx: &mut dyn TransactionExecutor,
		started: Instant,
	) -> Result<()> {
		if !pending(tx).await? {
			return Ok(());
		}
		// A session-local reservation could expose a higher cursor before
		// this backend uses the rest of its range. Check before acquisition.
		let identity = Query::select()
			.column("seqrelid")
			.from(("pg_catalog", "pg_sequence"))
			.and_where(
				Expr::col("seqrelid").eq(Expr::cust("'public.events_sequence_seq'::regclass")),
			)
			.and_where(Expr::col("seqcache").eq(1_i64))
			.and_where(Expr::col("seqincrement").eq(1_i64))
			.and_where(Expr::col("seqcycle").eq(false))
			.to_owned();
		// This fingerprint is only for warning suppression. Prefer durable
		// identities over newly generated message/event UUIDs. Never expose
		// payloads or use this value for retry, authorization or deduplication.
		let subject = Query::select()
            .expr(Expr::cust(
                "hashtextextended(jsonb_build_array(current_database(), tenant, node, thread_id, kind, \
                 data->>'revision', coalesce(data->>'idempotency_key', data#>>'{task,id}', \
                 data->>'run_id', data->>'task_id', data->>'key', data->>'id', data::text))::text, 0)"
            ))
            .from(("pg_temp", BUFFER))
            .order_by_expr(Expr::cust("completion_task IS NULL"), Order::Asc)
            .order_by("ordinal", Order::Asc).limit(1).to_owned();
		let (sql, values) = Query::select()
			.expr_as(Expr::cust("pg_backend_pid()"), Alias::new("backend_pid"))
			.expr_as(Expr::exists(identity), Alias::new("ordered"))
			.expr_as(
				Expr::cust("hashtextextended(current_database()::text, 0)"),
				Alias::new("stream"),
			)
			.expr_as(
				SimpleExpr::SubQuery(None, Box::new(subject)),
				Alias::new("subject"),
			)
			.expr_as(Expr::cust("count(*)"), Alias::new("event_count"))
			.expr_as(Expr::cust("count(layer_id)"), Alias::new("layer_count"))
			.expr_as(
				Expr::cust("coalesce(sum(pg_column_size(p)), 0)"),
				Alias::new("buffer_bytes"),
			)
			.expr(crate::database::scope::set_config(
				SETTING,
				"publishing".into(),
			))
			.from(reinhardt::query::TableRef::schema_table_alias(
				"pg_temp", BUFFER, "p",
			))
			.build(PostgresQueryBuilder);
		let stats = tx.fetch_one(&sql, convert_values(values)).await?;
		let event_count: i64 = stats.get("event_count")?;
		if event_count == 0 {
			return Ok(());
		}
		if !stats.get::<bool>("ordered")? {
			return Err(invariant(
				"event identity requires ascending CACHE 1 without cycling",
			));
		}
		let mut layers = if stats.get::<i64>("layer_count")? > 0 {
			surviving_layers(tx).await?
		} else {
			BTreeMap::new()
		};
		let columns = ["id", "tenant", "node", "thread_id", "kind", "data"];
		let mut insert = Query::insert();
		insert.into_table("events").columns(columns).from_subquery(
			Query::select()
				.columns(columns)
				.from(("pg_temp", BUFFER))
				.order_by("ordinal", Order::Asc)
				.to_owned(),
		);
		if !layers.is_empty() {
			insert.returning(["id", "sequence"]);
		}
		let (sql, values) = insert.build(PostgresQueryBuilder);
		let attempt = self.0.insert(Attempt {
			started,
			stream: stats.get("stream")?,
			subject: stats.get("subject")?,
			backend_pid: stats.get("backend_pid")?,
			event_count,
			buffer_bytes: stats.get("buffer_bytes")?,
			sent: Instant::now(),
			reply: None,
			acquired: None,
		});
		let locked = try_sequence(tx).await?;
		attempt.reply = Some(Instant::now());
		attempt.acquired = Some(locked);
		if !locked {
			return Err(super::busy());
		}
		// No further reads of business state. The generated identity has CACHE 1.
		if layers.is_empty() {
			let changed = tx.execute(&sql, convert_values(values)).await?;
			if changed.rows_affected != event_count as u64 {
				return Err(invariant("incomplete event publication"));
			}
		} else {
			let rows = tx.fetch_all(&sql, convert_values(values)).await?;
			if rows.len() != event_count as usize {
				return Err(invariant("incomplete event publication"));
			}
			// RETURNING is a set. Match by UUID, never by row position.
			let mut updates = BTreeMap::new();
			for row in rows {
				let event: Uuid = row.get("id")?;
				if let Some(target) = layers.remove(&event) {
					let sequence: i64 = row.get("sequence")?;
					updates
						.entry(target)
						.and_modify(|previous: &mut i64| *previous = (*previous).max(sequence))
						.or_insert(sequence);
				}
			}
			if !layers.is_empty() {
				return Err(invariant("missing Task completion event"));
			}
			write_sequences(tx, updates).await?;
		}
		Ok(())
	}
}

/// Bound statement size and round trips while holding the sequence lock.
/// Every predicate names an already locked Layer and its original Task.
async fn write_sequences(
	tx: &mut dyn TransactionExecutor,
	updates: BTreeMap<(Uuid, Uuid), i64>,
) -> Result<()> {
	let updates: Vec<_> = updates.into_iter().collect();
	for batch in updates.chunks(128) {
		let mut targets = reinhardt::query::Condition::any();
		let mut sequence = Expr::case();
		for &((layer, task), value) in batch {
			let target = Expr::col("id")
				.eq(Expr::value(layer))
				.and(Expr::col("task_id").eq(Expr::value(task)));
			targets = targets.add(target.clone());
			sequence = sequence.when(target, Expr::value(value));
		}
		let (sql, values) = Query::update()
			.table("execution_task_layers")
			.value_expr(
				"completion_sequence",
				sequence.else_result(Expr::col("completion_sequence")),
			)
			.cond_where(targets)
			.build(PostgresQueryBuilder);
		if tx
			.execute(&sql, convert_values(values))
			.await?
			.rows_affected
			!= batch.len() as u64
		{
			return Err(invariant("Task Layer completion was not published"));
		}
	}
	Ok(())
}

/// The staging trigger already holds each target FOR NO KEY UPDATE. A Fold
/// may delete it or keep it after consuming its result. A restart may transfer
/// the Layer to another Task. Only a surviving original pair gets a sequence.
async fn surviving_layers(
	tx: &mut dyn TransactionExecutor,
) -> Result<BTreeMap<Uuid, (Uuid, Uuid)>> {
	let (sql, values) = Query::select()
		.columns([("p", "id"), ("p", "layer_id"), ("p", "completion_task")])
		.from(reinhardt::query::TableRef::schema_table_alias(
			"pg_temp", BUFFER, "p",
		))
		.inner_join(
			"execution_task_layers",
			Expr::col(("p", "layer_id"))
				.equals(("execution_task_layers", "id"))
				.and(
					Expr::col(("p", "completion_task"))
						.equals(("execution_task_layers", "task_id")),
				),
		)
		.build(PostgresQueryBuilder);
	let mut layers = BTreeMap::new();
	for row in tx.fetch_all(&sql, convert_values(values)).await? {
		layers.insert(
			row.get("id")?,
			(row.get("layer_id")?, row.get("completion_task")?),
		);
	}
	Ok(layers)
}

#[cfg(test)]
mod tests {
	use super::*;
	use std::time::Duration;

	#[test]
	fn publication_reports_separate_wait_and_confirmed_hold_only() {
		let sent = Instant::now();
		let reply = sent + Duration::from_micros(37);
		let end = reply + Duration::from_micros(104);
		let mut attempt = Attempt {
			started: sent,
			stream: 1,
			subject: 1,
			backend_pid: 1,
			event_count: 2,
			buffer_bytes: 300,
			sent,
			reply: None,
			acquired: None,
		};
		assert_eq!(
			attempt.sample(true, end),
			Sample {
				wait_us: None,
				hold_us: None,
				end_known: false
			}
		);
		attempt.reply = Some(reply);
		attempt.acquired = Some(false);
		assert_eq!(
			attempt.sample(true, end),
			Sample {
				wait_us: Some(37),
				hold_us: None,
				end_known: true
			}
		);
		attempt.acquired = Some(true);
		assert_eq!(
			attempt.sample(false, end),
			Sample {
				wait_us: Some(37),
				hold_us: None,
				end_known: false
			}
		);
		assert_eq!(
			attempt.sample(true, end),
			Sample {
				wait_us: Some(37),
				hold_us: Some(104),
				end_known: true
			}
		);
	}
}
