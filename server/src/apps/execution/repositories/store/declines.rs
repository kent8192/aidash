//! A person answers the tool call an Authority Pause stopped, so the Run goes on without it
//! (#763). Both the local route and a receiver's peer route end here.
use super::Store;
use crate::apps::execution::models::event_records;
use crate::database::lock_order::{self, LockKey, LockMode, LockResource};
use crate::{Error, Result};
use aidash_domain::invocation::{InvocationEvent, InvocationState};
use aidash_domain::{
	RawRun, RunControl, RunControlAction, RunInspection,
	agent_result::{AgentReply, AgentResult},
	run_state::{DeclinedCall, PausedCall, RunState, StandingDecline, decode},
};
use reinhardt::query::{
	Alias, Expr, ExprTrait as _, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
	SimpleExpr,
};
use serde_json::json;
use uuid::Uuid;

/// What a decline answered, so the caller can tell its own audience.
pub(crate) struct Declined {
	pub(crate) run: RunInspection,
	pub(crate) call: PausedCall,
}

fn not_paused_on_call() -> Error {
	Error::Conflict("the run is not paused on that call".into())
}

impl Store {
	/// Record a call that is known not to have run as completed with the fixed error.
	async fn complete_declined_in(
		&self,
		tx: &mut crate::database::native::Transaction,
		raw: &RawRun,
		state: &RunState,
		paused: &PausedCall,
	) -> Result<()> {
		let id = raw.metadata.id;
		let key = paused.key.as_str();
		// Only a call that certainly did not run: no row, or a row a refusal left `REFUSED`.
		let mut status_query = Query::select();
		status_query
			.column(Alias::new("status"))
			.from(Alias::new("invocations"))
			.and_where(Expr::col(Alias::new("run_id")).eq(Expr::value(id)))
			.and_where(Expr::col(Alias::new("idempotency_key")).eq(Expr::value(key)));
		let status: Option<InvocationState> = lock_order::scalar_optional(
			tx.as_mut(),
			LockResource::Invocations,
			vec![LockKey::Text(format!("{id}:{key}"))],
			LockMode::Update,
			None,
			status_query,
		)
		.await?;
		let result = AgentReply::new(
			AgentResult::rejected(&paused.kind),
			std::time::Duration::ZERO,
		)
		.stored()?;
		let thread = raw
			.metadata
			.is_local(self.deployment.as_str())
			.then_some(raw.metadata.thread_id);
		match status {
			Some(InvocationState::Refused) => {
				crate::database::native::query(
					&Query::update()
						.table(Alias::new("invocations"))
						.value(
							Alias::new("status"),
							InvocationState::Refused
								.next(InvocationEvent::Decline)?
								.as_str(),
						)
						.value_expr(Alias::new("result"), Expr::value(result.clone()))
						.value(Alias::new("delivery_pending"), false)
						.and_where(Expr::col(Alias::new("run_id")).eq(Expr::value(id)))
						.and_where(Expr::col(Alias::new("idempotency_key")).eq(Expr::value(key)))
						.and_where(
							Expr::col(Alias::new("status"))
								.eq(Expr::value(InvocationState::Refused.as_str())),
						)
						.to_string(PostgresQueryBuilder),
				)
				.execute(&mut *tx)
				.await?;
			}
			None => {
				let RunState::ToolCall(progress) = &state else {
					return Err(not_paused_on_call());
				};
				let (tool, input) = match &paused.tool_call {
					Some(call) if call.name == paused.tool => (&call.name, &call.arguments),
					Some(_) => return Err(not_paused_on_call()),
					None => {
						// Older pauses did not retain the input. Never journal a different tool.
						let call = progress
							.response
							.tool_calls
							.get(paused.index)
							.filter(|call| call.name == paused.tool)
							.ok_or_else(not_paused_on_call)?;
						(&call.name, &call.arguments)
					}
				};
				// Written straight to `COMPLETED`: nothing started, so no `tool.started`.
				crate::database::native::query(
					&Query::insert()
						.into_table(Alias::new("invocations"))
						.columns([
							Alias::new("idempotency_key"),
							Alias::new("run_id"),
							Alias::new("tool"),
							Alias::new("input"),
							Alias::new("status"),
							Alias::new("result"),
							Alias::new("replay_safe"),
							Alias::new("tenant"),
						])
						.from_subquery(
							Query::select()
								.expr(SimpleExpr::CustomWithExpr(
									"(?)".to_owned(),
									vec![Expr::value(key.to_owned()).into()],
								))
								.expr(SimpleExpr::CustomWithExpr(
									"(?)".to_owned(),
									vec![Expr::value(id).into()],
								))
								.expr(SimpleExpr::CustomWithExpr(
									"(?)".to_owned(),
									vec![Expr::value(tool.clone()).into()],
								))
								.expr(SimpleExpr::CustomWithExpr(
									"(?)".to_owned(),
									vec![Expr::value(input.clone()).into()],
								))
								.expr(Expr::value(InvocationState::Completed.as_str()))
								.expr(SimpleExpr::CustomWithExpr(
									"(?)".to_owned(),
									vec![Expr::value(result.clone()).into()],
								))
								.expr(SimpleExpr::CustomWithExpr(
									"(?)".to_owned(),
									vec![Expr::value(paused.replay_safe).into()],
								))
								.expr(crate::database::scope::tenant_of(
									"task_executions",
									"id",
									id,
								))
								.to_owned(),
						)
						.to_owned()
						.to_string(PostgresQueryBuilder),
				)
				.execute(&mut *tx)
				.await?;
			}
			// `STARTED`, `UNCERTAIN` and `COMPLETED`: the call may have run.
			Some(_) => return Err(not_paused_on_call()),
		}
		// So the Run's page and stream show the call as answered.
		event_records::append_run(
			&mut **tx,
			id,
			thread,
			"tool.completed",
			json!({"run_id":id,"idempotency_key":key,"result":result}),
		)
		.await?;
		Ok(())
	}

	/// Decline the call `key` the Run is paused on. `by` names who, for the Run's own event: the
	/// subject on this Node, or `home` when the Run's Home declined it.
	pub(crate) async fn decline_call_in(
		&self,
		tx: &mut crate::database::native::Transaction,
		id: Uuid,
		key: &str,
		by: &str,
		rest_of_run: bool,
	) -> Result<Declined> {
		let mut run_query = Query::select();
		run_query
			.column(reinhardt::query::ColumnRef::Asterisk)
			.from(Alias::new("task_executions"))
			.and_where(Expr::col(Alias::new("id")).eq(Expr::value(id)));
		let raw: RawRun = lock_order::query_optional(
			tx.as_mut(),
			LockResource::TaskExecutions,
			vec![LockKey::Uuid(id)],
			LockMode::Update,
			None,
			run_query,
			None,
		)
		.await?
		.map(|row| crate::database::Record::decode(&row))
		.transpose()?
		.ok_or_else(|| Error::NotFound("run not found".into()))?;
		if raw.metadata.control != RunControl::Paused || raw.metadata.phase.is_terminal() {
			return Err(not_paused_on_call());
		}
		let (state, recovery) = decode(raw.metadata.phase, raw.pending.clone())?;
		let paused = recovery
			.paused_call
			.clone()
			.filter(|paused| paused.key == key)
			.ok_or_else(not_paused_on_call)?;
		let thread = raw
			.metadata
			.is_local(self.deployment.as_str())
			.then_some(raw.metadata.thread_id);
		self.complete_declined_in(tx, &raw, &state, &paused).await?;
		// Resume through the ordinary control path, which forgets `paused_call`; then keep the
		// decision until the worker has answered the call.
		let inspection = self.control_in(tx, id, RunControlAction::Resume).await?;
		// Only the decisions are written: whatever resuming changed in `pending` stays.
		let mut standing_declines = recovery.standing_declines;
		let standing = StandingDecline {
			tool: paused.tool.clone(),
			kind: paused.kind,
			by: by.to_owned(),
		};
		if rest_of_run
			&& !standing_declines
				.iter()
				.any(|item| item.tool == standing.tool && item.kind == standing.kind)
		{
			standing_declines.push(standing);
		}
		let mut declined_calls = recovery.declined_calls;
		declined_calls.retain(|declined| declined.key != key);
		declined_calls.push(DeclinedCall {
			key: key.to_owned(),
			kind: paused.kind,
		});
		let mut pending: serde_json::Value = crate::database::native::query_scalar(
			&Query::select()
				.column(Alias::new("pending"))
				.from(Alias::new("task_executions"))
				.and_where(Expr::col(Alias::new("id")).eq(Expr::value(id)))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_one(&mut *tx)
		.await?;
		let fields = pending
			.get_mut("recovery")
			.and_then(serde_json::Value::as_object_mut)
			.ok_or_else(not_paused_on_call)?;
		fields.insert(
			"declined_calls".into(),
			serde_json::to_value(&declined_calls)?,
		);
		fields.insert(
			"standing_declines".into(),
			serde_json::to_value(&standing_declines)?,
		);
		lock_order::execute_update_for_mode(
			tx.as_mut(),
			LockResource::TaskExecutions,
			vec![LockKey::Uuid(id)],
			LockMode::NoKeyUpdate,
			false,
			|update| {
				update
					.value_expr(Alias::new("pending"), Expr::value(pending))
					.and_where(Expr::col(Alias::new("id")).eq(Expr::value(id)));
			},
		)
		.await?;
		// Never the action, never the Home's person.
		event_records::append_run(
			&mut **tx,
			id,
			thread,
			"execution.call_declined",
			json!({
				"run_id": id,
				"task_id": raw.metadata.task_id,
				"tool": paused.tool,
				"kind": paused.kind,
				"call": key,
				"by": by,
				"rest_of_run": rest_of_run,
			}),
		)
		.await?;
		// #763 item 18: one log line, as for a refusal (#754 item 11).
		tracing::info!(run_id = %id, tool = %paused.tool, kind = ?paused.kind, call = key, "paused call declined");
		Ok(Declined {
			run: inspection,
			call: paused,
		})
	}
	/// Apply a standing decision inside the worker lease transaction. The Run stays active;
	/// a new worker delivers the result after this lease is released.
	pub(super) async fn standing_decline_in(
		&self,
		tx: &mut crate::database::native::Transaction,
		id: Uuid,
		worker: Uuid,
		paused: &PausedCall,
	) -> Result<bool> {
		let mut run_query = Query::select();
		run_query
			.column(reinhardt::query::ColumnRef::Asterisk)
			.from(Alias::new("task_executions"))
			.and_where(Expr::col(Alias::new("id")).eq(Expr::value(id)));
		let raw_row = lock_order::query_one(
			tx.as_mut(),
			LockResource::TaskExecutions,
			vec![LockKey::Uuid(id)],
			LockMode::Update,
			None,
			run_query,
		)
		.await?;
		let raw: RawRun = crate::database::Record::decode(&raw_row)?;
		if raw.metadata.control != RunControl::Active {
			return Ok(false);
		}
		let (state, mut recovery) = decode(raw.metadata.phase, raw.pending.clone())?;
		let Some(standing) = recovery
			.standing_declines
			.iter()
			.find(|item| item.tool == paused.tool && item.kind == paused.kind)
		else {
			return Ok(false);
		};
		let by = standing.by.clone();
		self.complete_declined_in(tx, &raw, &state, paused).await?;
		recovery
			.declined_calls
			.retain(|item| item.key != paused.key);
		recovery.declined_calls.push(DeclinedCall {
			key: paused.key.clone(),
			kind: paused.kind,
		});
		let pending = aidash_domain::run_state::encode(&state, &recovery)?;
		let changed = lock_order::execute_update_for_mode(
			tx.as_mut(),
			LockResource::TaskExecutions,
			vec![LockKey::Uuid(id)],
			LockMode::NoKeyUpdate,
			false,
			|update| {
				update
					.value_expr(Alias::new("pending"), Expr::value(pending))
					.value(Alias::new("lease_owner"), Option::<Uuid>::None)
					.value_expr(
						Alias::new("revision"),
						Expr::col(Alias::new("revision")).add(Expr::value(1)),
					)
					.value_expr(Alias::new("updated_at"), Expr::current_timestamp())
					.and_where(Expr::col(Alias::new("id")).eq(Expr::value(id)))
					.and_where(Expr::col(Alias::new("lease_owner")).eq(Expr::value(worker)))
					.and_where(crate::apps::execution::models::RunLease::live(
						"task_executions",
					));
			},
		)
		.await?;
		if changed == 0 {
			return Err(Error::Conflict("worker lease lost".into()));
		}
		crate::apps::execution::models::RunLease::release(tx.as_mut(), id, worker).await?;
		let thread = raw
			.metadata
			.is_local(self.deployment.as_str())
			.then_some(raw.metadata.thread_id);
		event_records::append_run(
			&mut **tx,
			id,
			thread,
			"execution.call_declined",
			json!({
				"run_id": id,
				"task_id": raw.metadata.task_id,
				"call": paused.key,
				"tool": paused.tool,
				"kind": paused.kind,
				"by": by,
				"standing_decline": true,
			}),
		)
		.await?;
		Ok(true)
	}
}
