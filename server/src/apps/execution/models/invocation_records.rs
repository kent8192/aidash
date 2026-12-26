//! Durable tool attempts share their run's worker fence and event transaction.
use super::Invocation;
use crate::Result;
use aidash_domain::invocation::{InvocationEvent, InvocationState};
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::db::orm::{Model, QueryRow, execution::convert_values};
use reinhardt::query::{
	Alias, Cond, Expr, ExprTrait, Order, PostgresQueryBuilder, Query, QueryStatementBuilder,
	SimpleExpr,
};
use serde_json::Value;
use uuid::Uuid;

/// A call of a tool that is not replay-safe whose change may have happened
/// although Aidash never recorded its outcome (ADR 0106).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LostCall {
	pub run: Uuid,
	/// The call's idempotency key, which names it to a person.
	pub key: String,
	pub tool: String,
	pub outcome: LostOutcome,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LostOutcome {
	/// Only a person can say what happened.
	Uncertain,
	/// Closed to replay and reconciliation: a warning goes with the work.
	Unrecorded,
}

/// A finished row that may or may not have had its effect, whatever the reason
/// (ADR 0258): a refusal on a retry keeps the refusal's code.
pub(crate) fn result_uncertain() -> SimpleExpr {
	Expr::cust("result->>'status' = 'uncertain'").into()
}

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
			.value_expr(
				Alias::new("status"),
				Expr::value(InvocationState::Completed.as_str()),
			)
			.value_expr(Alias::new("result"), Expr::value(result.clone()))
			.value(Alias::new("delivery_pending"), false)
			.and_where(Expr::col("idempotency_key").eq(Expr::value(key)))
			.and_where(Expr::col("run_id").eq(Expr::value(run)))
			.and_where(
				Expr::col("status")
					.is_in(InvocationState::completion_sources().map(InvocationState::as_str)),
			)
			.build(PostgresQueryBuilder);
		Ok(tx
			.execute(&sql, convert_values(values))
			.await?
			.rows_affected
			== 1)
	}
	/// Whether an earlier attempt of call `key`, or of one of its MCP rounds, may have
	/// reached its effect. A later refusal then cannot say that nothing ran (ADR 0258).
	/// Read before the attempt journals anything.
	pub(crate) async fn dispatched(
		tx: &mut dyn TransactionExecutor,
		run: Uuid,
		key: &str,
	) -> Result<bool> {
		// An open row proves that nothing was sent only while its delivery is pending and
		// no attempt before that one was dispatched.
		let open = Cond::all()
			.add(Expr::col("status").is_in(["STARTED", "UNCERTAIN"]))
			.add(
				Cond::any()
					.add(Expr::col("delivery_pending").eq(Expr::value(false)))
					.add(Expr::col("uncertain_reason").is_not_null()),
			);
		// A finished round counts too: the server received the call before it asked
		// for input.
		let finished = Cond::all()
			.add(Expr::col("status").eq(Expr::value("COMPLETED")))
			.add(Expr::cust(
				"result->'error'->>'may_have_run' IS DISTINCT FROM 'false'",
			));
		let sql = Query::select()
			.column(Alias::new("idempotency_key"))
			.from(Alias::new(Self::table_name()))
			.and_where(Expr::col("run_id").eq(Expr::value(run)))
			.cond_where(
				Cond::all()
					.add(
						Cond::any()
							.add(Expr::col("idempotency_key").eq(Expr::value(key)))
							.add(Expr::col("idempotency_key").like(format!("{key}:mcp:%"))),
					)
					.add(Cond::any().add(open).add(finished)),
			)
			.limit(1)
			.to_string(PostgresQueryBuilder);
		Ok(crate::database::native::query_scalar::<String>(&sql)
			.scalar_optional(tx)
			.await?
			.is_some())
	}
	/// A `STARTED` call refused by an authority check that paused the Run. Resuming starts it
	/// again, so only a call that proved nothing ran may end this way: a call with an earlier
	/// attempt that was dispatched stays `STARTED`.
	pub(crate) async fn refuse(
		tx: &mut dyn TransactionExecutor,
		run: Uuid,
		key: &str,
		result: &Value,
	) -> Result<bool> {
		let (sql, values) = Query::update()
			.table(Alias::new(Self::table_name()))
			.value_expr(
				Alias::new("status"),
				Expr::value(
					InvocationState::Started
						.next(InvocationEvent::RefuseBeforeDispatch)?
						.as_str(),
				),
			)
			.value_expr(Alias::new("result"), Expr::value(result.clone()))
			.value(Alias::new("delivery_pending"), false)
			.and_where(Expr::col("idempotency_key").eq(Expr::value(key)))
			.and_where(Expr::col("run_id").eq(Expr::value(run)))
			.and_where(Expr::col("status").eq(Expr::value(InvocationState::Started.as_str())))
			.and_where(Expr::col("uncertain_reason").is_null())
			.build(PostgresQueryBuilder);
		Ok(tx
			.execute(&sql, convert_values(values))
			.await?
			.rows_affected
			== 1)
	}
	/// The Run that made tool call `key`.
	pub(crate) async fn run_of(
		tx: &mut dyn TransactionExecutor,
		key: &str,
	) -> Result<Option<Uuid>> {
		crate::database::native::query_scalar(
			&Query::select()
				.column(Alias::new("run_id"))
				.from(Alias::new(Self::table_name()))
				.and_where(Expr::col("idempotency_key").eq(Expr::value(key)))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(tx)
		.await
	}
	/// The Uncertain and Unrecorded Calls of `runs` whose tools are not
	/// replay-safe, oldest first. A `STARTED` call is not one: a parked Run's call
	/// either never left or is a wait of the host's own.
	pub(crate) async fn without_outcome(
		tx: &mut dyn TransactionExecutor,
		runs: &[Uuid],
	) -> Result<Vec<LostCall>> {
		if runs.is_empty() {
			return Ok(Vec::new());
		}
		let (sql, values) = Query::select()
			.columns(["run_id", "idempotency_key", "tool", "status"].map(Alias::new))
			.from(Alias::new(Self::table_name()))
			.and_where(Expr::col("run_id").is_in(runs.iter().copied().map(Expr::value)))
			.cond_where(
				Cond::any()
					.add(Expr::col("status").is_in(["UNCERTAIN", "UNRECORDED"]))
					// The Agent was left to check these; a successor is still warned.
					.add(result_uncertain()),
			)
			.and_where(Expr::col("replay_safe").eq(Expr::value(false)))
			.order_by(Alias::new("created_at"), Order::Asc)
			.order_by(Alias::new("idempotency_key"), Order::Asc)
			.build(PostgresQueryBuilder);
		tx.fetch_all(&sql, convert_values(values))
			.await?
			.into_iter()
			.map(|row| {
				let row = QueryRow::from_backend_row(row).data;
				Ok(LostCall {
					run: serde_json::from_value(row["run_id"].clone())?,
					key: serde_json::from_value(row["idempotency_key"].clone())?,
					tool: serde_json::from_value(row["tool"].clone())?,
					outcome: if row["status"] == "UNCERTAIN" {
						LostOutcome::Uncertain
					} else {
						LostOutcome::Unrecorded
					},
				})
			})
			.collect()
	}
	/// Ends the `STARTED` calls of a Run that will never come back to them as Unrecorded
	/// Calls (#1195): the Run ended, or `moved_on` past them to think again. Only a Run that
	/// re-enters a call turns its row `UNCERTAIN`, so nothing else would ever settle these.
	/// A call that is not replay-safe may have partly happened; the Run's causes list it
	/// beside its wait and its end (#1848). Returns the calls it listed.
	pub(crate) async fn close_unrecorded(
		tx: &mut dyn TransactionExecutor,
		run: Uuid,
		moved_on: bool,
	) -> Result<Vec<aidash_domain::run_state::UnrecordedCall>> {
		let (sql, values) = Query::update()
			.table(Alias::new(Self::table_name()))
			.value_expr(
				Alias::new("status"),
				Expr::value(
					InvocationState::Started
						.next(InvocationEvent::Abandon)?
						.as_str(),
				),
			)
			.value(Alias::new("delivery_pending"), false)
			.value(Alias::new("uncertain_reason"), Option::<String>::None)
			.and_where(Expr::col("run_id").eq(Expr::value(run)))
			.and_where(Expr::col("status").eq(Expr::value(InvocationState::Started.as_str())))
			.returning([
				Alias::new("idempotency_key"),
				Alias::new("tool"),
				Alias::new("replay_safe"),
			])
			.build(PostgresQueryBuilder);
		let rows = tx.fetch_all(&sql, convert_values(values)).await?;
		let mut calls = Vec::new();
		for row in rows {
			let row = QueryRow::from_backend_row(row).data;
			if row["replay_safe"].as_bool() == Some(false) {
				calls.push(aidash_domain::run_state::UnrecordedCall {
					tool: row["tool"].as_str().unwrap_or_default().to_owned(),
					moved_on,
				});
			}
		}
		if calls.is_empty() {
			return Ok(calls);
		}
		let calls_json = serde_json::to_value(&calls)?;
		crate::database::lock_order::execute_update_for_mode(
			tx,
			crate::database::lock_order::LockResource::TaskExecutions,
			vec![crate::database::lock_order::LockKey::Uuid(run)],
			crate::database::lock_order::LockMode::NoKeyUpdate,
			false,
			|update| {
				update
					.value_expr(
						Alias::new("causes"),
						Expr::cust_with_values(
							"jsonb_set(causes, '{unrecorded_calls}', COALESCE(causes->'unrecorded_calls', '[]'::jsonb) || ?::jsonb, true)",
							[Expr::value(calls_json)],
						),
					)
					.and_where(Expr::col("id").eq(Expr::value(run)));
			},
		)
		.await?;
		Ok(calls)
	}
}
