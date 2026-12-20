//! Durable tool attempts share their run's worker fence and event transaction.
use super::Invocation;
use crate::Result;
use aidash_domain::settlement::UnrecordedCallRecord;
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::db::orm::{Model, QueryRow, execution::convert_values};
use reinhardt::query::{
	Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use serde_json::Value;
use uuid::Uuid;

const INVOCATION_ID_NAMESPACE: Uuid = Uuid::from_u128(0x2075_0003_0000_7000_8000_0000_0000_0003);

/// Derive the stable immutable `invocation_id` for an invocation's primary key.
pub(crate) fn invocation_id_for_key(key: &str) -> Uuid {
	Uuid::new_v5(&INVOCATION_ID_NAMESPACE, key.as_bytes())
}

impl Invocation {
	pub(crate) async fn complete(
		tx: &mut dyn TransactionExecutor,
		run: Uuid,
		key: &str,
		result: &Value,
		agent_refusal: bool,
	) -> Result<bool> {
		let (sql, values) = Query::update()
			.table(Alias::new(Self::table_name()))
			.value(Alias::new("agent_refusal"), agent_refusal)
			.value_expr(Alias::new("status"), Expr::value("COMPLETED"))
			.value_expr(Alias::new("result"), Expr::value(result.clone()))
			.value(Alias::new("delivery_pending"), false)
			.and_where(Expr::col("idempotency_key").eq(Expr::value(key)))
			.and_where(Expr::col("run_id").eq(Expr::value(run)))
			.and_where(Expr::col("status").ne(reinhardt::query::Expr::value("COMPLETED")))
			.build(PostgresQueryBuilder);
		Ok(tx
			.execute(&sql, convert_values(values))
			.await?
			.rows_affected
			== 1)
	}
	/// A `STARTED` call refused by an authority check that paused the Run. Resuming starts it
	/// again, so only a call that proved nothing ran may end this way.
	pub(crate) async fn refuse(
		tx: &mut dyn TransactionExecutor,
		run: Uuid,
		key: &str,
		result: &Value,
	) -> Result<bool> {
		let (sql, values) = Query::update()
			.table(Alias::new(Self::table_name()))
			.value_expr(Alias::new("status"), Expr::value("REFUSED"))
			.value_expr(Alias::new("result"), Expr::value(result.clone()))
			.value(Alias::new("delivery_pending"), false)
			.and_where(Expr::col("idempotency_key").eq(Expr::value(key)))
			.and_where(Expr::col("run_id").eq(Expr::value(run)))
			.and_where(Expr::col("status").eq(Expr::value("STARTED")))
			.build(PostgresQueryBuilder);
		Ok(tx
			.execute(&sql, convert_values(values))
			.await?
			.rows_affected
			== 1)
	}
	/// Ends the `STARTED` calls of a Run that will never come back to them as Unrecorded
	/// Calls (#1195): the Run ended, or `moved_on` past them to think again. Only a Run that
	/// re-enters a call turns its row `UNCERTAIN`, so nothing else would ever settle these.
	/// A call that is not replay-safe may have partly happened; the Run's error says so.
	/// Returns the error the Run now carries when it changed.
	#[allow(dead_code)]
	pub(crate) async fn close_unrecorded(
		tx: &mut dyn TransactionExecutor,
		run: Uuid,
		moved_on: bool,
	) -> Result<Option<String>> {
		Self::close_unrecorded_records(tx, run, moved_on)
			.await
			.map(|(error, _)| error)
	}

	/// Ends the `STARTED` calls of a Run as `UNRECORDED` and returns both the
	/// updated Run error text (if any non-replay-safe call closed) and the typed
	/// [`UnrecordedCallRecord`] entries to embed in `Task Settlement` (#1195, ADR 0238).
	///
	/// Only non-replay-safe calls (`replay_safe == false`) emit `UnrecordedCallRecord`
	/// entries requiring human acknowledgement before resume.
	pub(crate) async fn close_unrecorded_records(
		tx: &mut dyn TransactionExecutor,
		run: Uuid,
		moved_on: bool,
	) -> Result<(Option<String>, Vec<UnrecordedCallRecord>)> {
		let (sql, values) = Query::update()
			.table(Alias::new(Self::table_name()))
			.value_expr(Alias::new("status"), Expr::value("UNRECORDED"))
			.value(Alias::new("delivery_pending"), false)
			.value(Alias::new("uncertain_reason"), Option::<String>::None)
			.and_where(Expr::col("run_id").eq(Expr::value(run)))
			.and_where(Expr::col("status").eq(Expr::value("STARTED")))
			.returning([
				Alias::new("idempotency_key"),
				Alias::new("tool"),
				Alias::new("replay_safe"),
			])
			.build(PostgresQueryBuilder);
		let rows = tx.fetch_all(&sql, convert_values(values)).await?;
		let mut notes = Vec::new();
		let mut records = Vec::new();
		for row in rows {
			let row = QueryRow::from_backend_row(row).data;
			if row["replay_safe"].as_bool() == Some(false) {
				let key = row["idempotency_key"].as_str().unwrap_or_default();
				let tool = row["tool"].as_str().unwrap_or_default();
				notes.push(unrecorded_note(tool, moved_on));
				records.push(UnrecordedCallRecord {
					invocation_id: invocation_id_for_key(key),
					tool: tool.to_owned(),
					moved_on,
				});
			}
		}
		if notes.is_empty() {
			return Ok((None, records));
		}
		let note = notes.join(" ");
		let (sql, values) = Query::update()
			.table(Alias::new("task_executions"))
			.value_expr(
				Alias::new("error"),
				Expr::cust_with_values(
					"CASE WHEN COALESCE(error, '') = '' THEN ? ELSE error || ' ' || ? END",
					[Expr::value(note.clone()), Expr::value(note)],
				),
			)
			.and_where(Expr::col("id").eq(Expr::value(run)))
			.returning([Alias::new("error")])
			.build(PostgresQueryBuilder);
		let row = tx.fetch_one(&sql, convert_values(values)).await?;
		let error = QueryRow::from_backend_row(row).data["error"]
			.as_str()
			.map(str::to_owned);
		Ok((error, records))
	}
}

/// What the Run's error says about an Unrecorded Call of a tool that is not replay-safe.
fn unrecorded_note(tool: &str, moved_on: bool) -> String {
	let when = if moved_on { "moved on" } else { "stopped" };
	format!(
		"Tool {tool} did not record its outcome before the Run {when} and may have partly happened."
	)
}
