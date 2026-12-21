//! `application_name` tells an operator which process and which work holds a
//! session, so `pg_stat_activity` names the holder of a lock (#1823).
//!
//! The process part is set when a connection opens, from the connection URL
//! when it names one and otherwise from the command that started the process,
//! such as `server` or `worker`. The work part is added for one transaction
//! when the transaction opens inside [`work`], as `<process>/<work>`, for
//! example `server/memory:offload_extraction`. A Deployment Scope keeps its
//! own `deployment:<label>` name, which row-level policy functions read.
use reinhardt::query::{Expr, SimpleExpr};
use std::future::Future;
use std::sync::OnceLock;

/// PostgreSQL keeps at most this many bytes of `application_name`.
pub(crate) const MAX_BYTES: usize = 63;

static PROCESS: OnceLock<&'static str> = OnceLock::new();

tokio::task_local! {
	static WORK: &'static str;
}

/// Name this process's connections, before the first pool opens. The first
/// call wins.
pub fn set_process(name: &'static str) {
	let _ = PROCESS.set(name);
}

/// The process part of `application_name` for a connection whose URL names
/// none.
pub(crate) fn process() -> &'static str {
	PROCESS.get().copied().unwrap_or("aidash")
}

/// Run `work_future` with `label` as the work part of `application_name` for
/// each transaction it opens. An inner label replaces an outer one.
pub(crate) async fn work<F: Future>(label: &'static str, work_future: F) -> F::Output {
	debug_assert!(
		label.len() < MAX_BYTES / 2 && label.is_ascii(),
		"a work label is short ASCII"
	);
	WORK.scope(label, work_future).await
}

/// The `set_config` call that adds the current work label to this
/// transaction's `application_name`, or `None` outside [`work`]. The process
/// part is cut, not the work part, when the two exceed [`MAX_BYTES`].
pub(crate) fn transaction_name(operation: Option<&str>) -> Option<SimpleExpr> {
	let label = WORK.try_with(|label| *label).ok()?;
	let keep = MAX_BYTES.saturating_sub(label.len() + 1);
	// Keep the work label intact and use the remaining space for the lock site.
	if let Some(operation) = operation {
		return Some(SimpleExpr::CustomWithExpr(
			"set_config('application_name', left(left(current_setting('application_name'), ?) || '/' || ? || '|' || ?, 63), true)".into(),
			vec![
				Expr::value(keep as i32).into(),
				Expr::value(label).into(),
				Expr::value(operation.to_owned()).into(),
			],
		));
	}
	Some(SimpleExpr::CustomWithExpr(
		"set_config('application_name', left(current_setting('application_name'), ?) || '/' || ?, true)"
			.into(),
		vec![Expr::value(keep as i32).into(), Expr::value(label).into()],
	))
}

#[cfg(test)]
mod tests {
	use super::*;
	use reinhardt::query::{PostgresQueryBuilder, Query, QueryStatementBuilder};

	#[test]
	fn no_label_adds_nothing() {
		assert!(transaction_name(None).is_none());
	}

	#[tokio::test]
	async fn a_label_keeps_its_whole_work_part() {
		let sql = work("memory:offload_extraction", async {
			Query::select()
				.expr(transaction_name(None).expect("label"))
				.to_string(PostgresQueryBuilder)
		})
		.await;
		assert!(sql.contains("'memory:offload_extraction'"), "{sql}");
		// 63 bytes, less the label and its separator.
		assert!(
			sql.contains("current_setting('application_name'), 37)"),
			"{sql}"
		);
	}
}
