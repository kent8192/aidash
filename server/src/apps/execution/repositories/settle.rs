//! Settle Requests and the Card Writer (#1847, ADR 0222).
//!
//! A worker ending a Run whose Card holds work no longer settles that work
//! in its own transaction, where every busy teammate made it fail. It leaves
//! a Settle Request, lets go of the Run and stops (Settle Wait). The Card
//! Writer then takes one request at a time, in arrival order, under the
//! Card's head lock: it completes the Task, settles the held work and ends
//! the Run in one commit, as ADR 0216 requires.
use super::store::{Publication, RunFence, Store};
use crate::apps::execution::models::{CardHead, RunInbox, RunInput, RunLease, SettleRequest};
use crate::database::native;
use crate::domain::{Run, RunState, TaskStatus, TerminalState};
use crate::{Error, Result};
use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
use aidash_domain::deliverable::Completion;
use aidash_domain::run_state::{TerminalCause, TerminalKind};
use reinhardt::query::{
	Alias, Expr, ExprTrait, LockBehavior, LockType, Order, PostgresQueryBuilder, Query,
	QueryStatementBuilder,
};
use std::time::{Duration, Instant};
use uuid::Uuid;

/// Requests one turn of the Card Writer handles before it lets go, so one
/// busy Card cannot hold a sweep forever.
const TURN_REQUESTS: usize = 64;
const TURN_TIME: Duration = Duration::from_secs(30);
/// Failures retrying cannot fix before the Run ends as Settle failed.
const GIVE_UP_AFTER: i32 = 3;
const FIRST_BACKOFF: Duration = Duration::from_millis(50);
const MAX_BACKOFF: Duration = Duration::from_secs(2);
/// A request still waiting this long is logged; it keeps being retried.
const SLOW: Duration = Duration::from_secs(60);
/// How often the sweep looks for requests no one is handling, such as
/// those left by a restart.
pub(crate) const SWEEP_EVERY: Duration = Duration::from_secs(5);

/// In the worker's completion transaction: when ending `run` must settle
/// held work of its Card, leave a Settle Request and put the Run in Settle
/// Wait. Returns the Card, or `None` when the completion stays synchronous.
///
/// Only checks that need no Card lock run here; the Card Writer runs the
/// whole completion again. A completion carrying a Goal verdict, or for a
/// Task with a Goal, stays synchronous, so a missing verdict still reaches
/// the worker, which can judge and try again.
#[allow(clippy::too_many_arguments)] // The completion's own parameters.
pub(crate) async fn defer(
	tx: &mut native::Transaction,
	task_id: Uuid,
	run: Uuid,
	owner: &str,
	key: &str,
	completion: &Completion,
	publication: Publication,
	abandon: &[Uuid],
) -> Result<Option<Uuid>> {
	if let Some(card) = requested(&mut **tx, run).await? {
		// The worker asked again before it saw the first answer.
		return Ok(Some(card));
	}
	let Some(card) = crate::authorization::execution::conductor::settlement::settling_card(
		&mut **tx, task_id, run,
	)
	.await?
	else {
		return Ok(None);
	};
	let task = super::store::finalization::task(&mut **tx, task_id).await?;
	if task.owner.as_deref() != Some(owner) {
		return Err(Error::Unauthorized);
	}
	let could_not = completion.outcome == Some(aidash_domain::goal::TaskOutcome::CouldNot);
	if task.status != TaskStatus::Running
		|| completion.verdict.is_some()
		|| (task.goal.is_some() && !could_not && !completion.failed())
		|| replayed(&mut **tx, task.thread_id, completion.message_id, key).await?
		|| unresolved(&mut **tx, task_id, abandon).await?
	{
		return Ok(None);
	}
	if let Some(outcome) = completion.outcome {
		aidash_domain::goal::OutcomeDeclaration {
			outcome,
			reason: completion.outcome_reason.clone(),
		}
		.validate()?;
	}
	let source = Query::select()
		.expr(Expr::col("id"))
		.expr(Expr::col("tenant"))
		.expr(Expr::value(card))
		.expr(Expr::value(task_id))
		.expr(Expr::value(owner))
		.expr(Expr::value(key))
		.expr(Expr::value(serde_json::to_value(completion)?))
		.expr(Expr::value(serde_json::to_value(abandon)?))
		.expr(Expr::value(publication.tracked))
		.expr(Expr::col("control_revision"))
		.from(Alias::new("task_executions"))
		.and_where(Expr::col("id").eq(Expr::value(run)))
		.and_where(Expr::col("control").ne("CANCELLED"))
		.to_owned();
	let inserted = native::query(
		&Query::insert()
			.into_table(Alias::new("settle_requests"))
			.columns(
				[
					"run_id",
					"tenant",
					"card_id",
					"task_id",
					"owner",
					"completion_key",
					"completion",
					"abandon",
					"tracked",
					"control_revision",
				]
				.map(Alias::new),
			)
			.from_subquery(source)
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut **tx)
	.await?;
	if inserted.rows_affected() != 1 {
		return Err(Error::Conflict(
			"the Run was cancelled before it ended".into(),
		));
	}
	// Senders take the inbox head before they read whether the Run still
	// takes input, so once this commits they see it closing.
	RunInbox::lock(&mut **tx, run).await?;
	let wait = serde_json::to_value(aidash_domain::run_state::CurrentWait {
		kind: aidash_domain::run_state::WaitKind::Settle,
		detail: "Waiting for its Card to settle the work it held".into(),
	})?;
	let updated = native::query(
		&Query::update()
			.table(Alias::new("task_executions"))
			.value_expr(Alias::new("lease_owner"), Expr::cust("NULL"))
			.value_expr(
				Alias::new("causes"),
				reinhardt::query::SimpleExpr::CustomWithExpr(
					"jsonb_set(causes, '{current_wait}', ?::jsonb)".to_owned(),
					vec![Expr::value(wait).into()],
				),
			)
			.value_expr(Alias::new("revision"), Expr::cust("revision + 1"))
			.value_expr(Alias::new("updated_at"), Expr::current_timestamp())
			.and_where(Expr::col("id").eq(Expr::value(run)))
			.and_where(Expr::col("lease_owner").is_not_null())
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut **tx)
	.await?;
	if updated.rows_affected() != 1 {
		return Err(Error::Conflict("worker lease lost".into()));
	}
	RunLease::clear(&mut **tx, run).await?;
	Ok(Some(card))
}

async fn requested(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	run: Uuid,
) -> Result<Option<Uuid>> {
	native::query_scalar(
		&Query::select()
			.column(Alias::new("card_id"))
			.from(Alias::new("settle_requests"))
			.and_where(Expr::col("run_id").eq(Expr::value(run)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(tx)
	.await
}

/// Whether this completion was already written; the synchronous path
/// answers the replay.
async fn replayed(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	thread: Uuid,
	message: Uuid,
	key: &str,
) -> Result<bool> {
	native::query_scalar(
		&Query::select()
			.expr(Expr::exists(
				Query::select()
					.expr(Expr::val(1))
					.from(Alias::new("messages"))
					.and_where(Expr::col("id").eq(Expr::value(message)))
					.and_where(Expr::col("thread_id").eq(Expr::value(thread)))
					.and_where(Expr::col("idempotency_key").eq(Expr::value(key)))
					.to_owned(),
			))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(tx)
	.await
}

/// Children other than those the completion abandons still open; the
/// synchronous path reports them.
async fn unresolved(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	task: Uuid,
	abandon: &[Uuid],
) -> Result<bool> {
	let mut open = Query::select()
		.expr(Expr::val(1))
		.from(Alias::new("tasks"))
		.and_where(Expr::col("parent_id").eq(Expr::value(task)))
		.and_where(Expr::col("status").is_not_in(["COMPLETED", "ABANDONED"]))
		.to_owned();
	if !abandon.is_empty() {
		open.and_where(Expr::col("id").is_not_in(abandon.iter().map(|id| Expr::value(*id))));
	}
	native::query_scalar(
		&Query::select()
			.expr(Expr::exists(open))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(tx)
	.await
}

/// What one turn of the Card Writer did.
enum Step {
	/// No request is waiting.
	Idle,
	/// A request was settled or dropped; its Task's Thread may have work to
	/// dispatch next.
	Done(Uuid),
}

/// The Card Writer for `card`: settles its waiting requests in arrival
/// order until none is left or its turn ends. Returns the Threads whose
/// Tasks ended, for the caller to dispatch their next work.
pub(crate) async fn drain(store: &Store, scope: &TenancyScope, card: Uuid) -> Vec<Uuid> {
	let started = Instant::now();
	let mut threads = Vec::new();
	let mut backoff = FIRST_BACKOFF;
	let mut waiting_since: Option<Instant> = None;
	while threads.len() < TURN_REQUESTS && started.elapsed() < TURN_TIME {
		let result = crate::apps::execution::models::subnode_journal::batch::transaction!(
			&store.pool,
			scope,
			async |tx| step(store, tx, card).await,
		)
		.await;
		match result {
			Ok(Step::Idle) => break,
			Ok(Step::Done(thread)) => {
				threads.push(thread);
				backoff = FIRST_BACKOFF;
				waiting_since = None;
			}
			Err(error) => {
				let since = *waiting_since.get_or_insert_with(Instant::now);
				let transient = error.is_transient_database();
				if let Err(record) = failed(store, scope, card, &error, transient).await {
					tracing::warn!(%card, error = %record, "recording a Settle failure failed");
				}
				if !transient && let Err(error) = give_up(store, scope, card).await {
					tracing::warn!(%card, %error, "ending a Run whose Card would not settle failed");
				}
				if since.elapsed() >= SLOW {
					tracing::warn!(%card, %error, "a Settle Request has waited over a minute");
				}
				tokio::time::sleep(jittered(backoff)).await;
				backoff = (backoff * 2).min(MAX_BACKOFF);
			}
		}
	}
	threads
}

fn jittered(base: Duration) -> Duration {
	let spread = base.as_millis() as u64 / 2;
	let jitter = if spread == 0 {
		0
	} else {
		u64::from(Uuid::new_v4().as_u128() as u32) % spread
	};
	base + Duration::from_millis(jitter)
}

/// The oldest request of `card` no one is handling, locked for this turn.
async fn next(tx: &mut native::Transaction, card: Uuid) -> Result<Option<SettleRequest>> {
	let row = native::query(
		&Query::select()
			.expr(Expr::col(reinhardt::query::ColumnRef::Asterisk))
			.from(Alias::new("settle_requests"))
			.and_where(Expr::col("card_id").eq(Expr::value(card)))
			.and_where(Expr::col("failed_at").is_null())
			.order_by(Alias::new("created_at"), Order::Asc)
			.order_by(Alias::new("run_id"), Order::Asc)
			.limit(1)
			.lock(LockType::Update)
			.lock_behavior(LockBehavior::SkipLocked)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut **tx)
	.await?;
	let Some(row) = row else {
		return Ok(None);
	};
	Ok(Some(SettleRequest {
		run_id: row.try_get("run_id")?,
		tenant: row.try_get("tenant")?,
		card_id: row.try_get("card_id")?,
		task_id: row.try_get("task_id")?,
		owner: row.try_get("owner")?,
		completion_key: row.try_get("completion_key")?,
		completion: reinhardt::db::orm::Json(row.try_get("completion")?),
		abandon: reinhardt::db::orm::Json(row.try_get("abandon")?),
		tracked: row.try_get("tracked")?,
		control_revision: row.try_get("control_revision")?,
		attempts: row.try_get("attempts")?,
		failures: row.try_get("failures")?,
		last_error: row.try_get("last_error")?,
		failed_at: row.try_get("failed_at")?,
		created_at: row.try_get("created_at")?,
	}))
}

async fn forget(tx: &mut native::Transaction, run: Uuid) -> Result<()> {
	native::query(
		&Query::delete()
			.from_table(Alias::new("settle_requests"))
			.and_where(Expr::col("run_id").eq(Expr::value(run)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut **tx)
	.await?;
	Ok(())
}

async fn step(store: &Store, tx: &mut native::Transaction, card: Uuid) -> Result<Step> {
	// One writer per Card; the request's own lock only keeps a second
	// writer that waited here from taking the same request.
	if !CardHead::lock(&mut **tx, card).await? {
		return Ok(Step::Idle);
	}
	let Some(request) = next(tx, card).await? else {
		return Ok(Step::Idle);
	};
	let mut run = RunInput::read_run(&mut **tx, request.run_id).await?;
	if run.causes.current_wait.as_ref().map(|wait| wait.kind)
		!= Some(aidash_domain::run_state::WaitKind::Settle)
	{
		// The Run left Settle Wait some other way, such as a stop.
		forget(tx, request.run_id).await?;
		return Ok(Step::Done(run.thread_id));
	}
	let (control, revision): (String, i64) = {
		let row = native::query(
			&Query::select()
				.columns([Alias::new("control"), Alias::new("control_revision")])
				.from(Alias::new("task_executions"))
				.and_where(Expr::col("id").eq(Expr::value(run.id)))
				.lock(LockType::NoKeyUpdate)
				.to_string(PostgresQueryBuilder),
		)
		.fetch_one(&mut **tx)
		.await?;
		(row.try_get("control")?, row.try_get("control_revision")?)
	};
	let task = super::store::finalization::task(&mut **tx, request.task_id).await?;
	if control == "CANCELLED" {
		// Cancelled while it waited: it ends cancelled, and its Run ending
		// settles the held work as any cancelled Run's does.
		let cancelled = run.cancelled_delivery();
		end(store, tx, &cancelled, "execution.cancelled").await?;
		forget(tx, request.run_id).await?;
		return Ok(Step::Done(run.thread_id));
	}
	if task.owner.as_deref() != Some(request.owner.as_str()) || revision != request.control_revision
	{
		// The authority the completion was made under is gone; the Run's
		// work is left with no one to finish it.
		run.state = RunState::Failed(TerminalState {});
		run.causes
			.end(TerminalCause::new(TerminalKind::OrphanedWork));
		end(store, tx, &run, "execution.failed").await?;
		forget(tx, request.run_id).await?;
		return Ok(Step::Done(run.thread_id));
	}
	let completion: Completion = serde_json::from_value(request.completion.0.clone())?;
	let abandon: Vec<Uuid> = serde_json::from_value(request.abandon.0.clone())?;
	let (_, message) = store
		.complete_in(
			tx,
			request.task_id,
			&request.owner,
			&request.completion_key,
			&completion,
			Publication {
				run: Some(run.id),
				tracked: request.tracked,
			},
			None,
			&abandon,
		)
		.await?;
	// What the worker does after a completion it made itself.
	let failed = message.failed();
	run.context.final_completion = Some(Box::new(message));
	run.state = if failed {
		RunState::Failed(TerminalState {})
	} else {
		RunState::Completed(TerminalState {})
	};
	run.end_from_completion(None);
	run.context.goal_transcript = None;
	end(
		store,
		tx,
		&run,
		if failed {
			"execution.failed"
		} else {
			"execution.completed"
		},
	)
	.await?;
	forget(tx, request.run_id).await?;
	Ok(Step::Done(run.thread_id))
}

async fn end(store: &Store, tx: &mut native::Transaction, run: &Run, kind: &str) -> Result<()> {
	let (_, closed) = store
		.save_run_fenced(tx, run, RunFence::Settle, kind)
		.await?;
	// Recorded before commit, unlike a worker's save: a rollback only
	// leaves a counted interruption that did not happen, never loses one.
	crate::apps::execution::repositories::inference::record_interruptions(&closed);
	Ok(())
}

/// Counts a failed try of the Card's oldest request.
async fn failed(
	store: &Store,
	scope: &TenancyScope,
	card: Uuid,
	error: &Error,
	transient: bool,
) -> Result<()> {
	let text: String = error.to_string().chars().take(512).collect();
	let counter = if transient { "attempts" } else { "failures" };
	let mut tx = store.pool.begin(scope).await?;
	native::query(
		&Query::update()
			.table(Alias::new("settle_requests"))
			.value_expr(Alias::new(counter), Expr::cust(format!("{counter} + 1")))
			.value(Alias::new("last_error"), text)
			.and_where(
				Expr::col("run_id").in_subquery(
					Query::select()
						.column(Alias::new("run_id"))
						.from(Alias::new("settle_requests"))
						.and_where(Expr::col("card_id").eq(Expr::value(card)))
						.and_where(Expr::col("failed_at").is_null())
						.order_by(Alias::new("created_at"), Order::Asc)
						.order_by(Alias::new("run_id"), Order::Asc)
						.limit(1)
						.to_owned(),
				),
			)
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await?;
	tx.commit().await?;
	Ok(())
}

/// After [`GIVE_UP_AFTER`] failures retrying cannot fix, the oldest request
/// stops blocking its Card: the Task fails and the Run ends as Settle
/// failed. The request stays, marked, for diagnosis. When even the failed
/// completion cannot be written, only the Run ends; a failed statement
/// spoils its transaction, so that is a second one.
async fn give_up(store: &Store, scope: &TenancyScope, card: Uuid) -> Result<()> {
	match abandon_request(store, scope, card, true).await {
		Ok(()) => Ok(()),
		Err(error) => {
			tracing::warn!(%card, %error, "failing the Task of an unsettled Run failed");
			abandon_request(store, scope, card, false).await
		}
	}
}

async fn abandon_request(
	store: &Store,
	scope: &TenancyScope,
	card: Uuid,
	fail_task: bool,
) -> Result<()> {
	crate::apps::execution::models::subnode_journal::batch::transaction!(
		&store.pool,
		scope,
		async |tx| {
			if !CardHead::lock(&mut **tx, card).await? {
				return Ok(());
			}
			let Some(request) = next(tx, card).await? else {
				return Ok(());
			};
			if request.failures < GIVE_UP_AFTER {
				return Ok(());
			}
			let reason = format!(
				"settle_failed: {}",
				request.last_error.as_deref().unwrap_or("unknown")
			);
			let mut run = RunInput::read_run(&mut **tx, request.run_id).await?;
			if fail_task {
				let mut completion: Completion =
					serde_json::from_value(request.completion.0.clone())?;
				completion.harness_failure = Some(reason.clone());
				completion.outcome_reason = Some(reason);
				completion.verdict = None;
				let (_, message) = store
					.complete_in(
						tx,
						request.task_id,
						&request.owner,
						&format!("{}:settle-failed", request.completion_key),
						&completion,
						Publication {
							run: Some(request.run_id),
							tracked: request.tracked,
						},
						None,
						&[],
					)
					.await?;
				run.context.final_completion = Some(Box::new(message));
			}
			run.state = RunState::Failed(TerminalState {});
			run.causes
				.end(TerminalCause::new(TerminalKind::SettleFailed));
			run.context.goal_transcript = None;
			end(store, tx, &run, "execution.failed").await?;
			native::query(
				&Query::update()
					.table(Alias::new("settle_requests"))
					.value_expr(Alias::new("failed_at"), Expr::current_timestamp())
					.and_where(Expr::col("run_id").eq(Expr::value(request.run_id)))
					.to_string(PostgresQueryBuilder),
			)
			.execute(&mut **tx)
			.await?;
			Ok(())
		},
	)
	.await
}

/// Cards with requests waiting, across Tenants, for the sweep.
pub(crate) async fn waiting(store: &Store) -> Result<Vec<(String, Uuid)>> {
	let scope = TenancyScope::Deployment(DeploymentScopeReason::ActivationClaim);
	let mut tx = store.pool.begin(&scope).await?;
	let rows = native::query(
		&Query::select()
			.distinct()
			.columns([Alias::new("tenant"), Alias::new("card_id")])
			.from(Alias::new("settle_requests"))
			.and_where(Expr::col("failed_at").is_null())
			.limit(100)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(&mut *tx)
	.await?;
	tx.commit().await?;
	rows.into_iter()
		.map(|row| Ok((row.try_get("tenant")?, row.try_get("card_id")?)))
		.collect()
}

/// Runs the Card Writer for `card` now, off the worker's request, and
/// dispatches the next work of the Threads whose Tasks it ended.
pub(crate) fn start(federation: crate::federation::Federation, scope: TenancyScope, card: Uuid) {
	tokio::spawn(async move {
		settle_and_dispatch(&federation, &scope, card).await;
	});
}

async fn settle_and_dispatch(
	federation: &crate::federation::Federation,
	scope: &TenancyScope,
	card: Uuid,
) {
	let mut threads = drain(&federation.store, scope, card).await;
	threads.sort_unstable();
	threads.dedup();
	for thread in threads {
		if let Err(error) =
			crate::authorization::execution::conductor::work_queues::dispatch_pending_for_thread(
				federation, scope, thread,
			)
			.await
		{
			tracing::warn!(%thread, %error, "failed to dispatch next Work Queue batch");
		}
	}
}

/// Settles requests no one is handling: those a restart left behind, or
/// whose writer gave up its turn.
pub(crate) async fn sweep(
	federation: crate::federation::Federation,
	mut stopping: tokio::sync::watch::Receiver<bool>,
) -> Result<()> {
	loop {
		if *stopping.borrow() {
			return Ok(());
		}
		match waiting(&federation.store).await {
			Ok(cards) => {
				for (tenant, card) in cards {
					match TenancyScope::tenant(&tenant) {
						Ok(scope) => settle_and_dispatch(&federation, &scope, card).await,
						Err(error) => {
							tracing::warn!(%card, %error, "Settle Request has an invalid Tenant")
						}
					}
				}
			}
			Err(error) => tracing::warn!(%error, "listing Settle Requests failed"),
		}
		tokio::select! { _ = stopping.changed() => {}, _ = tokio::time::sleep(SWEEP_EVERY) => {} }
	}
}
