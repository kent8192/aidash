//! Who was refused a lock and who held it (#1847).
//!
//! Every transaction opened in a Tenant or No-Tenant scope carries
//! `application_name = aidash:<operation>@<file>:<line>`. The operation is the
//! innermost [`operation`] label of the task, and the location is the caller of
//! `Pool::begin_with`. A refused statement (SQLSTATE 55P03, or 40P01 for a deadlock
//! victim) is counted by relation and operation. Where a caller knows the
//! refused row, [`sample_holder`] reads that row's `xmax` from a separate
//! connection. Row locks are not listed in `pg_locks`, so the row is the only
//! reliable way to find the holder. `pg_locks` then maps that transaction, which
//! may be a savepoint, to its backend, and `pg_stat_activity` names it.
use std::collections::{HashMap, VecDeque};
use std::panic::Location;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use aidash_application::tenancy::TenancyScope;
use reinhardt::query::{
	Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder as _, TableRef,
};
use uuid::Uuid;

use super::native::Pool;

tokio::task_local! {
	static OPERATION: &'static str;
	static ROW: (&'static str, Uuid);
}

/// The longest `application_name` PostgreSQL keeps (NAMEDATALEN - 1).
const NAME_LIMIT: usize = 63;
/// At most one holder sample per relation in this period.
const SAMPLE_PERIOD: Duration = Duration::from_secs(1);
/// Holder reports kept for tests and diagnostics.
const RECENT_LIMIT: usize = 64;
const UNLABELLED: &str = "unlabelled";

/// Label the transactions that `work` opens. The innermost label wins.
///
/// `work` is boxed and this is not an `async fn`: it can hold a whole
/// completion or worker step, and every extra layer around its type deepens
/// the callers' layouts toward the compiler's query depth limit.
pub(crate) fn operation<F: Future>(
	label: &'static str,
	work: F,
) -> impl Future<Output = F::Output> {
	OPERATION.scope(label, Box::pin(work))
}

/// The label of the running operation, to hand on to a child task.
pub(crate) fn capture() -> Option<&'static str> {
	OPERATION.try_with(|label| *label).ok()
}

/// The label of the running operation, or `unlabelled`.
pub(crate) fn current() -> &'static str {
	OPERATION.try_with(|label| *label).unwrap_or(UNLABELLED)
}

/// Mark `work` as locking `table` row `id`, so a refusal inside it samples
/// that row's holder. Shaped like [`operation`], for the same reason.
pub(crate) fn row<F: Future>(
	table: &'static str,
	id: Uuid,
	work: F,
) -> impl Future<Output = F::Output> {
	ROW.scope((table, id), Box::pin(work))
}

/// The row the running statement locks, when its caller named one.
pub(crate) fn locking_row() -> Option<(&'static str, Uuid)> {
	ROW.try_with(|row| *row).ok()
}

/// The `application_name` of a transaction opened at `site` by the running
/// operation, cut to the length PostgreSQL keeps. The file keeps only its last
/// path segment, so the line stays visible.
pub(crate) fn application_name(site: Option<&'static Location<'static>>) -> String {
	let mut name = match site {
		Some(site) => {
			let file = site.file().rsplit('/').next().unwrap_or(site.file());
			format!("aidash:{}@{}:{}", current(), file, site.line())
		}
		None => format!("aidash:{}", current()),
	};
	if name.len() > NAME_LIMIT {
		let mut end = NAME_LIMIT;
		while !name.is_char_boundary(end) {
			end -= 1;
		}
		name.truncate(end);
	}
	name
}

/// The relation named by a lock refusal, as in
/// `could not obtain lock on row in relation "threads"`.
fn relation_of(message: &str) -> &str {
	message
		.split_once("relation \"")
		.and_then(|(_, rest)| rest.split_once('"'))
		.map_or("unknown", |(relation, _)| relation)
}

/// Count a statement the database refused a lock (55P03) or chose as a
/// deadlock victim (40P01). `transaction` is that transaction's
/// `application_name`.
pub(crate) fn refused(sqlstate: &str, message: &str, transaction: &str) {
	let relation = relation_of(message).to_owned();
	let operation = current();
	metrics::counter!(
		"aidash_lock_refusals_total",
		"relation" => relation.clone(),
		"sqlstate" => sqlstate.to_owned(),
		"operation" => operation,
	)
	.increment(1);
	tracing::info!(
		target: "aidash::contention",
		%relation,
		sqlstate,
		operation,
		transaction,
		"lock refused"
	);
}

/// Count a refusal that Aidash raised itself instead of PostgreSQL, such as a
/// busy event publication. `source` names the lock that was busy.
pub(crate) fn refused_by_aidash(source: &'static str) {
	metrics::counter!(
		"aidash_lock_refusals_total",
		"relation" => source,
		"sqlstate" => "55P03",
		"operation" => current(),
	)
	.increment(1);
	tracing::info!(
		target: "aidash::contention",
		relation = source,
		sqlstate = "55P03",
		operation = current(),
		"lock refused"
	);
}

/// Record how long a transaction stayed open, from begin to its end.
pub(crate) fn finished(operation: &'static str, opened: Instant, outcome: &'static str) {
	metrics::histogram!(
		"aidash_transaction_seconds",
		"operation" => operation,
		"outcome" => outcome,
	)
	.record(opened.elapsed().as_secs_f64());
}

/// One transaction that held a refused row.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Holder {
	/// `None` when the sampling role may not see that backend's details.
	pub application_name: Option<String>,
	pub state: Option<String>,
	/// Seconds since the holding backend's transaction started (`xact_start`),
	/// not necessarily how long it held this specific row lock.
	pub holder_transaction_age_seconds: Option<f64>,
}

/// The outcome of one holder sample.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct HolderReport {
	pub table: &'static str,
	pub row: Uuid,
	pub refused_operation: &'static str,
	/// Empty when the holder had already ended by the time of the sample,
	/// which means it held the row only briefly.
	pub holders: Vec<Holder>,
}

fn recent() -> &'static Mutex<VecDeque<HolderReport>> {
	static RECENT: OnceLock<Mutex<VecDeque<HolderReport>>> = OnceLock::new();
	RECENT.get_or_init(|| Mutex::new(VecDeque::with_capacity(RECENT_LIMIT)))
}

fn allow_sample(table: &'static str) -> bool {
	static LAST: OnceLock<Mutex<HashMap<&'static str, Instant>>> = OnceLock::new();
	let mut last = LAST
		.get_or_init(|| Mutex::new(HashMap::new()))
		.lock()
		.unwrap_or_else(std::sync::PoisonError::into_inner);
	let now = Instant::now();
	match last.get(table) {
		Some(at) if now.duration_since(*at) < SAMPLE_PERIOD => false,
		_ => {
			last.insert(table, now);
			true
		}
	}
}

/// After a refusal on `table` row `row`, name the transactions holding it.
/// Runs on its own task and connection, so the refused transaction neither
/// waits for it nor holds anything it reads. At most one sample per table per
/// second.
pub(crate) fn sample_holder(pool: &Pool, scope: &TenancyScope, table: &'static str, row: Uuid) {
	if !allow_sample(table) {
		return;
	}
	let pool = pool.clone();
	let scope = scope.clone();
	let refused_operation = current();
	tokio::spawn(operation("contention_sample", async move {
		let sampled = super::run_owner(super::run_root(async |outside| {
			holders(outside, &pool, &scope, table, row).await
		}));
		match sampled.await {
			Ok(holders) => {
				let report = HolderReport {
					table,
					row,
					refused_operation,
					holders,
				};
				tracing::info!(target: "aidash::contention", ?report, "lock holder");
				let mut recent = recent()
					.lock()
					.unwrap_or_else(std::sync::PoisonError::into_inner);
				if recent.len() == RECENT_LIMIT {
					recent.pop_front();
				}
				recent.push_back(report);
			}
			Err(error) => {
				tracing::warn!(target: "aidash::contention", %error, table, "holder sample failed");
			}
		}
	}));
}

fn key_column(table: &'static str) -> &'static str {
	match table {
		"card_heads" => "card_id",
		_ => "id",
	}
}

async fn holders(
	outside: &mut aidash_application::OutsideTx,
	pool: &Pool,
	scope: &TenancyScope,
	table: &'static str,
	row: Uuid,
) -> crate::Result<Vec<Holder>> {
	let mut tx = pool.begin_with(outside, scope).await?;
	let xmax: Option<String> = super::native::query_scalar(
		&Query::select()
			.expr(Expr::cust("xmax::text"))
			.from(Alias::new(table))
			.and_where(Expr::col(Alias::new(key_column(table))).eq(Expr::value(row)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut *tx)
	.await?;
	let Some(xmax) = xmax.filter(|xmax| xmax != "0") else {
		tx.rollback().await?;
		return Ok(Vec::new());
	};
	// XIDs and MultiXact IDs are distinct numeric namespaces. Check both
	// namespaces and report ambiguous (empty) if both match distinct live
	// transactions rather than attributing an unrelated transaction.
	let plain = activity(&mut tx, &xmax, false).await?;
	tx.savepoint("contention_multixact").await?;
	let multi = match activity(&mut tx, &xmax, true).await {
		Ok(members) => {
			tx.release_savepoint("contention_multixact").await?;
			members
		}
		Err(_) => {
			tx.rollback_to_savepoint("contention_multixact").await?;
			Vec::new()
		}
	};
	tx.rollback().await?;
	let found = match (plain.is_empty(), multi.is_empty()) {
		(false, true) => plain,
		(true, false) => multi,
		_ => Vec::new(),
	};
	Ok(found)
}

async fn activity(
	tx: &mut super::native::Transaction,
	xmax: &str,
	multixact: bool,
) -> crate::Result<Vec<Holder>> {
	// Join pg_locks on transactionid so savepoint subtransaction XIDs resolve
	// to their owning backend PID even when backend_xid holds only the top-level XID.
	let xid_predicate = if multixact {
		Expr::cust_with_values(
			"l.transactionid::text IN (SELECT m.xid::text FROM pg_get_multixact_members(?::text::xid) m)",
			[xmax],
		)
	} else {
		Expr::cust_with_values("l.transactionid::text = ?", [xmax])
	};
	let sql = Query::select()
		.distinct()
		// Cross-role samples lack state and xact_start. Keep separate backends
		// distinct even when the same operation acquired both locks.
		.column((Alias::new("l"), Alias::new("pid")))
		.column((Alias::new("a"), Alias::new("application_name")))
		.column((Alias::new("a"), Alias::new("state")))
		.expr_as(
			Expr::cust("EXTRACT(EPOCH FROM clock_timestamp() - a.xact_start)::float8"),
			Alias::new("holder_transaction_age_seconds"),
		)
		.from_as(Alias::new("pg_locks"), Alias::new("l"))
		.inner_join(
			TableRef::table_alias(Alias::new("pg_stat_activity"), Alias::new("a")),
			Expr::col((Alias::new("a"), Alias::new("pid")))
				.equals((Alias::new("l"), Alias::new("pid"))),
		)
		.and_where(Expr::col((Alias::new("l"), Alias::new("locktype"))).eq("transactionid"))
		.and_where(Expr::col((Alias::new("l"), Alias::new("granted"))).eq(true))
		.and_where(xid_predicate)
		.to_string(PostgresQueryBuilder);
	let rows = super::native::query(&sql).fetch_all(&mut **tx).await?;
	rows.iter()
		.map(|row| {
			Ok(Holder {
				application_name: row.try_get("application_name")?,
				state: row.try_get("state")?,
				holder_transaction_age_seconds: row.try_get("holder_transaction_age_seconds")?,
			})
		})
		.collect()
}

/// The holder reports kept so far, oldest first.
#[cfg(test)]
pub(crate) fn recent_holders() -> Vec<HolderReport> {
	recent()
		.lock()
		.unwrap_or_else(std::sync::PoisonError::into_inner)
		.iter()
		.cloned()
		.collect()
}

#[cfg(test)]
mod tests;
