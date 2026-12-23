//! Keep proposed rows private to this operation until its final database
//! writes. PostgreSQL restores the cursor on savepoint rollback. Other
//! transactions, including publisher read checks, have no active cursor.
use super::*;
use reinhardt::query::{IntoIden, SimpleExpr};
use std::cell::RefCell;
use std::future::Future;

// A savepoint can restore any earlier head, including one from before a
// flush. Keep that chain intact until the owning attempt ends. A zero head
// is empty and the other heads are one-based indices into this attempt.
struct Proposal {
	previous: usize,
	row: JournalEvent,
}

tokio::task_local! {
	static ROWS: RefCell<Vec<Proposal>>;
}

fn proposals(
	mut head: usize,
	include: impl Fn(&JournalEvent) -> bool,
) -> Result<Vec<JournalEvent>> {
	ROWS.with(|rows| {
		let rows = rows.borrow();
		let mut selected = Vec::new();
		while head != 0 {
			let proposal = rows
				.get(head - 1)
				.ok_or_else(|| Error::Internal("Invalid Subnode append cursor".into()))?;
			if include(&proposal.row) {
				selected.push(proposal.row.clone());
			}
			head = proposal.previous;
		}
		selected.reverse();
		Ok(selected)
	})
}
const CURSOR: &str = "aidash.subnode_append_cursor";
use aidash_application::subnode_journal::SEQUENCE_CONFLICT;

pub(crate) fn conflict() -> Error {
	Error::ToolRetry {
		message: SEQUENCE_CONFLICT.into(),
		count: 1,
		retry_after: None,
	}
}
pub(crate) fn conflicted(error: &Error) -> bool {
	matches!(error,Error::ToolRetry{message,..} if message==SEQUENCE_CONFLICT)
}

/// Nested delivery may defer a business refusal. Neither a Journal race
/// nor a transient database abort can be converted to a partial success.
/// Only a sequence conflict is retried by the Journal loop.
pub(crate) fn requires_rollback(error: &Error) -> bool {
	conflicted(error)
		|| error.is_transient_database()
		|| matches!(
			error,
			Error::StaleInference
				| Error::TransactionPending
				| Error::PolicyBusy { .. }
				| Error::RunLockContended
		)
}

pub(crate) async fn scope<T>(future: impl Future<Output = T>) -> T {
	ROWS.scope(RefCell::default(), future).await
}
/// Retry the operation that owns the transaction; each attempt gets a fresh batch.
/// `retry!(outside; work)` also stops once `outside` may not open another
/// transaction, because the last one ended without confirming its rollback.
macro_rules! retry {
	(@while $usable:expr; $work:expr) => {
		async {
			let mut attempt = 0;
			loop {
				attempt += 1;
				let result =
					$crate::apps::execution::models::subnode_journal::batch::scope($work).await;
				let usable: bool = $usable;
				if attempt == aidash_application::subnode_journal::MAX_ATTEMPTS
					|| !usable
					|| !result.as_ref().is_err_and(
						$crate::apps::execution::models::subnode_journal::batch::conflicted,
					) {
					break result;
				}
			}
		}
	};
	($work:expr) => {
		$crate::apps::execution::models::subnode_journal::batch::retry!(@while true; $work)
	};
	($outside:expr; $work:expr) => {
		$crate::apps::execution::models::subnode_journal::batch::retry!(
			@while $outside.is_usable(); $work
		)
	};
}
pub(crate) use retry;

macro_rules! transaction_with {
	($outside:expr, $pool:expr, $tenant:expr, async |$tx:ident| $body:expr $(,)?) => {
		$crate::apps::execution::models::subnode_journal::batch::retry!($outside; async {
			use $crate::apps::execution::models::subnode_journal::batch;
			$pool
				.scoped_with($outside, $tenant, async |$tx| {
					batch::begin(&mut **$tx).await?;
					let result: $crate::Result<_> =
						$crate::database::native::borrowed(async { $body }).await;
					batch::finish(&mut **$tx, result).await
				})
				.await
		})
	};
}
pub(crate) use transaction_with;

/// [`transaction_with!`] for the background owners that no task capability
/// reaches yet: the Card Writer and the Card sweep. Sealing [`Pool::begin`]
/// (#2202) removes it.
///
/// [`Pool::begin`]: crate::database::native::Pool::begin
macro_rules! transaction {
	($pool:expr, $tenant:expr, async |$tx:ident| $body:expr $(,)?) => {
		$crate::apps::execution::models::subnode_journal::batch::retry!(async {
			use $crate::apps::execution::models::subnode_journal::batch;
			let mut owner = $pool.begin($tenant).await?;
			batch::begin(&mut *owner).await?;
			let $tx = &mut owner;
			let result: $crate::Result<_> =
				$crate::database::native::borrowed(async { $body }).await;
			let value = match batch::finish(&mut *owner, result).await {
				Ok(value) => value,
				Err(cause) => {
					if let Err(error) = owner.rollback().await {
						tracing::warn!(%error, "rolling back a journal attempt failed");
					}
					return Err(cause);
				}
			};
			owner.commit().await?;
			Ok(value)
		})
	};
}
pub(crate) use transaction;

pub(crate) async fn finish<T>(tx: &mut dyn TransactionExecutor, result: Result<T>) -> Result<T> {
	let value = result?;
	flush(tx).await?;
	Ok(value)
}
pub(crate) async fn begin(tx: &mut dyn TransactionExecutor) -> Result<()> {
	set_cursor(tx, 0).await
}
async fn set_cursor(tx: &mut dyn TransactionExecutor, count: usize) -> Result<()> {
	let (sql, values) = Query::select()
		.expr(SimpleExpr::FunctionCall(
			"set_config".into_iden(),
			vec![
				Expr::value(CURSOR).into(),
				Expr::value(count.to_string()).into(),
				Expr::value(true).into(),
			],
		))
		.build(PostgresQueryBuilder);
	tx.fetch_one(&sql, convert_values(values)).await?;
	Ok(())
}
async fn cursor(tx: &mut dyn TransactionExecutor) -> Result<Option<usize>> {
	if ROWS.try_with(|_| ()).is_err() {
		return Ok(None);
	}
	let sql = Query::select()
		.expr(SimpleExpr::FunctionCall(
			"current_setting".into_iden(),
			vec![Expr::value(CURSOR).into(), Expr::value(true).into()],
		))
		.to_string(PostgresQueryBuilder);
	let value: Option<String> = crate::database::native::query_scalar(&sql)
		.scalar_one(tx)
		.await?;
	value
		.filter(|v| !v.is_empty())
		.map(|v| {
			v.parse()
				.map_err(|_| Error::Internal("Invalid Subnode append cursor".into()))
		})
		.transpose()
}
pub(crate) async fn pending(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	subnodes: &BTreeSet<Uuid>,
) -> Result<Vec<JournalEvent>> {
	let Some(count) = cursor(tx).await? else {
		return Ok(Vec::new());
	};
	proposals(count, |row| {
		row.tenant == tenant && subnodes.contains(&row.subnode)
	})
}
pub(super) async fn stage(tx: &mut dyn TransactionExecutor, row: &JournalEvent) -> Result<bool> {
	let Some(count) = cursor(tx).await? else {
		return Ok(false);
	};
	let head = ROWS.with(|rows| {
		let mut rows = rows.borrow_mut();
		if count > rows.len() {
			return Err(Error::Internal("Invalid Subnode append cursor".into()));
		}
		rows.push(Proposal {
			previous: count,
			row: row.clone(),
		});
		Ok(rows.len())
	})?;
	set_cursor(tx, head).await?;
	Ok(true)
}

pub(crate) async fn flush(tx: &mut dyn TransactionExecutor) -> Result<()> {
	let Some(count) = cursor(tx).await? else {
		return Ok(());
	};
	let rows = proposals(count, |_| true)?;
	let mut streams = BTreeMap::<Uuid, Vec<JournalEvent>>::new();
	for row in rows {
		streams.entry(row.subnode).or_default().push(row);
	}
	for (id, rows) in streams {
		let first = &rows[0];
		let stream = Stream {
			tenant: first.tenant.clone(),
			node: first.node.clone(),
			card: first.card,
			subnode: id,
		};
		let history = stream.decode(stream.committed(tx).await?)?;
		let before = journal::fold(&history)
			.map_err(|why| Error::Internal(format!("Invalid Subnode Journal: {why:?}")))?;
		if i64::try_from(before.sequence + 1).ok() != Some(first.sequence) {
			return Err(conflict());
		}
		let mut after = before.clone();
		for row in rows {
			let event: Event = serde_json::from_value(row.event.0.clone())?;
			after = after
				.appended(&event)
				.map_err(|why| Error::Internal(format!("Invalid pending event: {why:?}")))?;
			insert(tx, &row).await?;
		}
		stream.project(tx, &before, &after).await?;
	}
	set_cursor(tx, 0).await
}
pub(super) async fn insert(tx: &mut dyn TransactionExecutor, row: &JournalEvent) -> Result<()> {
	#[cfg(test)]
	let started = std::time::Instant::now();
	let result = JournalEvent::objects()
		.insert_with_executor(tx, row)
		.await
		.map_err(framework);
	#[cfg(test)]
	let _ = super::tests::LONGEST_INSERT.try_with(|max| max.set(max.get().max(started.elapsed())));
	result.map_err(unique_conflict)?;
	crate::telemetry::journal_append(row.card, row.subnode, row.sequence);
	Ok(())
}

/// A concurrent receipt insert can win before the deferred event insert.
pub(in crate::apps::execution::models) fn receipt_error(error: Error) -> Error {
	if ROWS.try_with(|_| ()).is_ok() {
		unique_conflict(error)
	} else {
		error
	}
}

fn unique_conflict(error: Error) -> Error {
	if let Error::Framework(e) = &error
		&& e.database_error()
			.is_some_and(|e| e.code() == Some("23505"))
	{
		return conflict();
	}
	error
}
