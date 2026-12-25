//! How Script tool invocations end (#1657 d7, d18, ADR 0106). A command that
//! ends stops what it waits for and loses its credentials in one transaction.
use super::revoke_invocation_credentials_in;
use crate::Result;
use crate::apps::execution::repositories::run_stops;
use crate::apps::registry::repositories::script_tools::{
	self, Ending, InvocationRecord, InvocationStatus,
};
use crate::database::lock_order::{self, LockKey, LockMode, LockResource, NonBlocking};
use aidash_domain::tool::script::ScriptReplay;
use chrono::Utc;
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::query::{Alias, Expr, ExprTrait, Order, Query};
use uuid::Uuid;

/// Stops the Agents and Script tools `invocation` waits for.
async fn stop_waited(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	invocation: Uuid,
) -> Result<()> {
	let tasks = script_tools::waited_tasks(tx, tenant, invocation).await?;
	stop_tasks(tx, tenant, tasks).await
}

/// Stops the open Runs of Tasks a script or an app started. An Agent still
/// being generated for one of them does not start.
pub(crate) async fn stop_tasks(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	tasks: Vec<Uuid>,
) -> Result<()> {
	let Some(first) = tasks.first().copied() else {
		return Ok(());
	};
	script_tools::stop_agent_calls(tx, tenant, &tasks, Utc::now()).await?;
	// The caller may hold Task and Run locks, so a busy child is tried again
	// rather than waited for.
	let open = Query::select()
		.column(Alias::new("id"))
		.from(Alias::new("task_executions"))
		.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
		.and_where(Expr::col("task_id").is_in(tasks.iter().copied().map(Expr::value)))
		.and_where(Expr::col("phase").is_not_in(["COMPLETED", "FAILED", "CANCELLED"]))
		.order_by(Alias::new("id"), Order::Asc)
		.to_owned();
	crate::database::contention::row(
		"task_executions",
		first,
		lock_order::scalar_all::<Uuid>(
			tx,
			LockResource::TaskExecutions,
			vec![LockKey::All],
			LockMode::Update,
			Some(NonBlocking::Nowait),
			open,
		),
	)
	.await?;
	run_stops::stop_runs(
		tx,
		tenant,
		// orm-query-exception: another statement embeds it as a subquery
		Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("tasks"))
			.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
			.and_where(Expr::col("id").is_in(tasks.into_iter().map(Expr::value)))
			.to_owned(),
	)
	.await
}

/// Ends one invocation. `None` when it had ended before. Its credentials go
/// either way.
pub(crate) async fn end(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	invocation: Uuid,
	ending: Ending<'_>,
) -> Result<Option<InvocationRecord>> {
	let ended = script_tools::finish_invocation(tx, tenant, invocation, ending, Utc::now()).await?;
	revoke_invocation_credentials_in(tx, tenant, invocation).await?;
	if ended.is_some() {
		stop_waited(tx, tenant, invocation).await?;
	}
	Ok(ended)
}

/// Refuses a call whose command nobody sent. `None` when it had ended or another
/// worker sent it, whose command keeps its credential.
pub(crate) async fn refuse_unsent(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	invocation: Uuid,
	reason: &str,
) -> Result<Option<InvocationRecord>> {
	let refused = script_tools::refuse_unsent(tx, tenant, invocation, reason, Utc::now()).await?;
	if refused.is_some() {
		revoke_invocation_credentials_in(tx, tenant, invocation).await?;
		stop_waited(tx, tenant, invocation).await?;
	}
	Ok(refused)
}

/// What is true of a call whose Run ended while it was open. Nobody saw the end
/// of a script that was sent; one that only reads changed nothing either way.
fn interrupted(record: &InvocationRecord) -> Ending<'static> {
	match (record.dispatched_at, record.replay) {
		(None, _) => Ending::without_output(
			InvocationStatus::Cancelled,
			Some("the Run ended before the script started"),
		),
		(Some(_), ScriptReplay::Unsafe | ScriptReplay::Idempotent) => Ending::without_output(
			InvocationStatus::Uncertain,
			Some("the Run ended while the script ran, so what it changed is not known"),
		),
		(Some(_), ScriptReplay::ReadOnly) => Ending::without_output(
			InvocationStatus::Cancelled,
			Some("the Run ended while the script ran"),
		),
	}
}

/// Ends every call still open in the Runs of a Task that ends. A script that
/// finished has already recorded its own ending.
pub(crate) async fn task_ended(tx: &mut dyn TransactionExecutor, task: Uuid) -> Result<()> {
	for record in script_tools::lock_running(tx, task).await? {
		end(tx, &record.tenant, record.id, interrupted(&record)).await?;
	}
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;
	use rstest::rstest;
	use serde_json::json;

	fn running(dispatched: bool, replay: ScriptReplay) -> InvocationRecord {
		let now = Utc::now();
		InvocationRecord {
			id: Uuid::nil(),
			tenant: "acme".into(),
			node: "default".into(),
			tool_id: "report".into(),
			tool_version: "1.0.0".into(),
			run_id: Some(Uuid::nil()),
			task_id: Some(Uuid::nil()),
			duty_id: None,
			caller_kind: "script_run".into(),
			caller_subject: "alice".into(),
			caller_scope: "run:0".into(),
			parent_invocation_id: None,
			input: json!({}),
			request_digest: String::new(),
			output: None,
			dispatched_at: dispatched.then_some(now),
			image_digest: None,
			idempotency_key: None,
			replay,
			status: InvocationStatus::Running,
			error: None,
			logs: json!([]),
			started_at: now,
			ended_at: None,
		}
	}

	#[rstest]
	#[case::unsafe_not_sent(false, ScriptReplay::Unsafe, InvocationStatus::Cancelled)]
	#[case::unsafe_sent(true, ScriptReplay::Unsafe, InvocationStatus::Uncertain)]
	#[case::idempotent_sent(true, ScriptReplay::Idempotent, InvocationStatus::Uncertain)]
	#[case::read_only_sent(true, ScriptReplay::ReadOnly, InvocationStatus::Cancelled)]
	fn an_interrupted_call_is_uncertain_only_when_it_may_have_changed_something(
		#[case] dispatched: bool,
		#[case] replay: ScriptReplay,
		#[case] expected: InvocationStatus,
	) {
		assert_eq!(interrupted(&running(dispatched, replay)).status, expected);
	}
}
