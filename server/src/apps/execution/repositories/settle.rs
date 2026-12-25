//! Settle Requests and the Card Writer (#1847, ADR 0222).
//!
//! A worker ending a Run whose Card holds work no longer settles that work
//! in its own transaction, where every busy teammate made it fail. It leaves
//! a Settle Request, lets go of the Run and stops (Settle Wait). The Card
//! Writer then takes one request at a time, in arrival order, under the
//! Card's head lock: it completes the Task, settles the held work and ends
//! the Run in one commit, as ADR 0216 requires.
pub(crate) mod interventions;
use super::store::{Publication, RunFence, Store};
use crate::apps::execution::models::{CardHead, RunInbox, RunInput, RunLease, SettleRequest};
use crate::database::native;
use crate::domain::{Run, TaskStatus};
use crate::{Error, Result};
use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
use aidash_domain::card_settlement::{
	CardDispatchScheduler, DispatchKind, FIRST_BACKOFF_MS, GIVE_UP_AFTER as DOMAIN_GIVE_UP_AFTER,
	MAX_BACKOFF_MS, SettleRequestEffect, SettleRequestEvent, SettleRequestSlot,
	dispatch::DispatchAction, settle_next, truncate_error,
};
use aidash_domain::deliverable::Completion;
use aidash_domain::run_state::{TerminalCause, TerminalKind};
use reinhardt::query::{
	Alias, Expr, ExprTrait, LockBehavior, LockType, Order, PostgresQueryBuilder, Query,
	QueryStatementBuilder,
};
use std::time::{Duration, Instant};
use uuid::Uuid;

/// Failures retrying cannot fix before the Run ends as Settle failed.
const GIVE_UP_AFTER: i32 = DOMAIN_GIVE_UP_AFTER as i32;
const FIRST_BACKOFF: Duration = Duration::from_millis(FIRST_BACKOFF_MS);
/// How often the sweep looks for requests no one is handling, such as
/// those left by a restart.
pub(crate) const SWEEP_EVERY: Duration = Duration::from_secs(5);

/// In the worker's completion transaction: when ending `run` must settle
/// held work of its Card, leave a Settle Request and put the Run in Settle
/// Wait. Returns the Card, or `None` when the completion stays synchronous.
///
/// Only checks that need no Card lock run here, on unlocked reads; the Card
/// Writer runs the whole completion again under its locks. A completion for
/// a Task with a Goal, or carrying a verdict, stays synchronous.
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
	match requested(&mut **tx, run).await? {
		// The worker asked again before it saw the first answer.
		Some((card, false)) => return Ok(Some(card)),
		// The Card Writer gave up and handed the end back: the worker
		// completes synchronously and sees the error itself.
		Some((_, true)) => return Ok(None),
		None => {}
	}
	let Some(card) = crate::authorization::execution::conductor::settlement::settling_card(
		&mut **tx, task_id, run,
	)
	.await?
	else {
		return Ok(None);
	};
	// Unlocked: no Task lock before the Card head (Card head -> Task ->
	// Run). The Card Writer checks everything again under its locks.
	let task: crate::domain::Task = crate::database::query_as(
		&Query::select()
			.expr(Expr::col(reinhardt::query::ColumnRef::Asterisk))
			.from(Alias::new("tasks"))
			.and_where(Expr::col("id").eq(Expr::value(task_id)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(&mut **tx)
	.await?;
	if task.owner.as_deref() != Some(owner) {
		return Err(Error::Unauthorized);
	}
	// A Task with a Goal goes through the judged path, which records the
	// final Model Turn only after its completion returns; it stays
	// synchronous, and so does any completion carrying a verdict.
	if task.status != TaskStatus::Running
		|| completion.verdict.is_some()
		|| task.goal.is_some()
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
	let request_id = Uuid::new_v4();
	let source = Query::select()
		.expr(Expr::col("id"))
		.expr(Expr::value(request_id))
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
					"request_id",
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
	let current = RunInput::read_run(&mut **tx, run).await?;
	let transition = aidash_domain::run_state::machine::next(
		aidash_domain::run_state::RunSlot::from_run(&current),
		aidash_domain::run_state::RunEvent::EnterSettle {
			request_id,
			task_id,
			card_id: card,
		},
		chrono::Utc::now(),
	)?;
	let pending =
		aidash_domain::run_state::encode(&transition.slot.state, &transition.slot.recovery)?;
	let causes = serde_json::to_value(&transition.slot.causes)?;
	let updated = native::query(
		&Query::update()
			.table(Alias::new("task_executions"))
			.value(Alias::new("phase"), transition.slot.state.phase().as_str())
			.value(Alias::new("pending"), pending)
			.value_expr(Alias::new("lease_owner"), Expr::cust("NULL"))
			.value(Alias::new("causes"), causes)
			.value_expr(Alias::new("revision"), Expr::cust("revision + 1"))
			.value_expr(Alias::new("updated_at"), Expr::current_timestamp())
			.and_where(Expr::col("id").eq(Expr::value(run)))
			.and_where(Expr::col("lease_owner").is_not_null())
			.and_where(Expr::col("phase").is_not_in(["COMPLETED", "FAILED", "CANCELLED"]))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut **tx)
	.await?;
	if updated.rows_affected() != 1 {
		return Err(Error::Conflict("worker lease lost".into()));
	}
	// Senders take the inbox head before they read whether the Run still
	// takes input, so once this commits they see it closing. Taken after
	// the Run row: the head is a leaf lock.
	RunInbox::lock(&mut **tx, run).await?;
	RunLease::clear(&mut **tx, run).await?;
	Ok(Some(card))
}

/// The Card of `run`'s request, and whether the Card Writer gave up on it.
async fn requested(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	run: Uuid,
) -> Result<Option<(Uuid, bool)>> {
	let row = native::query(
		&Query::select()
			.column(Alias::new("card_id"))
			.expr_as(Expr::col("failed_at").is_not_null(), Alias::new("gave_up"))
			.from(Alias::new("settle_requests"))
			.and_where(Expr::col("run_id").eq(Expr::value(run)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(tx)
	.await?;
	row.map(|row| Ok((row.try_get("card_id")?, row.try_get("gave_up")?)))
		.transpose()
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
	/// A request was settled or handed back; its Task's Thread may have
	/// work to dispatch next.
	Done(Uuid, Option<Box<Ended>>),
}

/// A Run the Card Writer ended, for the work a worker's save does after
/// its commit.
struct Ended {
	before: Run,
	saved: Run,
	closed: Vec<aidash_domain::provider::progress::ProgressOutcome>,
}

/// Whether a failed try may succeed by itself. Contention, a pending
/// transaction and a busy sweep or policy clear on their own; anything else
/// counts toward giving up.
pub(crate) fn retryable(error: &Error) -> bool {
	error.is_transient_database()
		|| crate::apps::execution::models::subnode_journal::batch::conflicted(error)
		|| matches!(
			error,
			Error::TransactionPending
				| Error::SweepBusy(_)
				| Error::PolicyBusy { .. }
				| Error::RunLockContended
		)
}

/// The Card Writer for `card`: gives fair round-robin turns across Settle
/// Requests (FIFO per ADR 0222), team-stop effects (emission order), and
/// Intervention requests (per-Run causal order and dedup) so an undeliverable
/// notice or retry storm in one class never starves the others (ADR 0226 §1 & §5).
/// Evaluates the non-cyclic `WaitGraph` after significant transitions (ADR 0227 §5).
pub(crate) async fn drain(store: &Store, scope: &TenancyScope, card: Uuid) -> Vec<Uuid> {
	let started = Instant::now();
	let mut scheduler = CardDispatchScheduler::default();
	let mut threads = Vec::new();
	let mut last_transition: Option<&'static str> = None;
	loop {
		let elapsed_ms = started.elapsed().as_millis() as u64;
		match scheduler.next_action(elapsed_ms) {
			DispatchAction::Done => break,
			DispatchAction::Wait { wait_ms } => {
				tokio::time::sleep(Duration::from_millis(wait_ms)).await;
			}
			DispatchAction::Run(DispatchKind::Intervention) => {
				match interventions::turn(store, scope, card).await {
					Ok(true) => {
						scheduler.mark_progressed(DispatchKind::Intervention);
						last_transition = Some("intervention");
					}
					Ok(false) | Err(Error::TenantDeleted) => {
						scheduler.mark_idle(DispatchKind::Intervention);
					}
					Err(error) if retryable(&error) => {
						let jitter = jitter_ms(MAX_BACKOFF_MS / 2);
						scheduler.mark_failed(DispatchKind::Intervention, elapsed_ms, jitter, true);
						tracing::debug!(%card, %error, "Intervention delivery backed off");
					}
					Err(error) => {
						tracing::warn!(%card, %error, "Intervention delivery deferred to sweep");
						scheduler.yield_to_sweep(DispatchKind::Intervention);
					}
				}
			}
			DispatchAction::Run(DispatchKind::Settle) => {
				let result = crate::apps::execution::models::subnode_journal::batch::transaction!(
					&store.pool,
					scope,
					async |tx| step(store, tx, card).await,
				)
				.await;
				match result {
					Ok(Step::Idle) => scheduler.mark_idle(DispatchKind::Settle),
					Ok(Step::Done(thread, ended)) => {
						if let Some(ended) = ended {
							after_end(store, *ended);
						}
						threads.push(thread);
						scheduler.mark_progressed(DispatchKind::Settle);
						last_transition = Some("settle");
					}
					Err(error) => {
						let transient = retryable(&error);
						if let Err(record) = failed(store, scope, card, &error, transient).await {
							tracing::warn!(%card, error = %record, "recording a Settle failure failed");
						}
						if !transient && let Err(error) = give_up(store, scope, card).await {
							tracing::warn!(%card, %error, "ending a Run whose Card would not settle failed");
						}
						let (_, slow) = scheduler.mark_failed(
							DispatchKind::Settle,
							elapsed_ms,
							jitter_ms(MAX_BACKOFF_MS / 2),
							false,
						);
						if slow {
							tracing::warn!(%card, %error, "a Settle Request has waited over a minute");
						}
					}
				}
			}
			DispatchAction::Run(DispatchKind::StopEffect) => {
				let result = crate::apps::execution::models::subnode_journal::batch::transaction!(
					&store.pool,
					scope,
					async |tx| effect_step(store, tx, card).await,
				)
				.await;
				match result {
					Ok(false) => scheduler.mark_idle(DispatchKind::StopEffect),
					Ok(true) => {
						scheduler.mark_progressed(DispatchKind::StopEffect);
						last_transition = Some("stop_effect");
					}
					Err(error) => {
						let transient = retryable(&error);
						if let Err(record) =
							effect_failed(store, scope, card, &error, transient).await
						{
							tracing::warn!(%card, error = %record, "recording a stop effect failure failed");
						}
						if !transient {
							tracing::warn!(%card, %error, "a stop effect failed");
						}
						scheduler.mark_failed(
							DispatchKind::StopEffect,
							elapsed_ms,
							jitter_ms(MAX_BACKOFF_MS / 2),
							false,
						);
					}
				}
			}
		}
	}
	if let Some(trigger) = last_transition {
		check_wait_graph(store, scope, card, trigger).await;
	}
	threads
}

/// Evaluate the non-cyclic `WaitGraph` on significant Card Writer transitions
/// using a fresh non-locking MVCC transaction (ADR 0227 §5).
async fn check_wait_graph(store: &Store, scope: &TenancyScope, card: Uuid, trigger: &str) {
	let result: Result<()> = async {
		let mut tx = store.pool.begin(scope).await?;
		crate::authorization::execution::conductor::work_queues::deadlock::detect_card_unowned_waits(
			&mut *tx, card, trigger,
		)
		.await?;
		tx.commit().await
	}
	.await;
	if let Err(error) = result
		&& !matches!(error, Error::TenantDeleted)
	{
		tracing::debug!(%card, trigger, %error, "Card Writer wait-graph check skipped");
	}
}

/// The oldest queued effect of `card`, applied under the Card's head lock.
/// Returns whether there was one.
async fn effect_step(store: &Store, tx: &mut native::Transaction, card: Uuid) -> Result<bool> {
	CardHead::lock(&mut **tx, card).await?;
	let row = native::query(
		&oldest_effect(card)
			.columns([Alias::new("id"), Alias::new("effect")])
			.lock(LockType::Update)
			.lock_behavior(LockBehavior::SkipLocked)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut **tx)
	.await?;
	let Some(row) = row else {
		return Ok(false);
	};
	let id: Uuid = row.try_get("id")?;
	let payload: serde_json::Value = row.try_get("effect")?;
	let parent = payload.get("parent_cancel").is_some();
	let effect: aidash_domain::topology::journal::Effect =
		serde_json::from_value(payload.get("parent_cancel").cloned().unwrap_or(payload))?;
	crate::authorization::execution::conductor::journal::effects::apply_stop(
		&mut **tx,
		store,
		std::slice::from_ref(&effect),
		parent,
	)
	.await?;
	forget_effect(&mut **tx, id).await?;
	Ok(true)
}

fn oldest_effect(card: Uuid) -> reinhardt::query::SelectStatement {
	Query::select()
		.from(Alias::new("card_effects"))
		.and_where(Expr::col("card_id").eq(Expr::value(card)))
		.and_where(Expr::col("failed_at").is_null())
		.order_by(Alias::new("created_at"), Order::Asc)
		.order_by(Alias::new("position"), Order::Asc)
		.order_by(Alias::new("id"), Order::Asc)
		.limit(1)
		.to_owned()
}

/// Drops a queued stop effect once it is applied.
pub(crate) async fn forget_effect(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	id: Uuid,
) -> Result<()> {
	native::query(
		&Query::delete()
			.from_table(Alias::new("card_effects"))
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(tx)
	.await?;
	Ok(())
}

/// Counts a failed try of the Card's oldest effect. After [`GIVE_UP_AFTER`]
/// failures retrying cannot fix, it stops blocking the Card and stays for
/// diagnosis.
async fn effect_failed(
	store: &Store,
	scope: &TenancyScope,
	card: Uuid,
	error: &Error,
	transient: bool,
) -> Result<()> {
	let text = truncate_error(&error.to_string());
	let counter = if transient { "attempts" } else { "failures" };
	let mut update = Query::update();
	update
		.table(Alias::new("card_effects"))
		.value_expr(Alias::new(counter), Expr::cust(format!("{counter} + 1")))
		.value(Alias::new("last_error"), text)
		.and_where(
			Expr::col("id").in_subquery(oldest_effect(card).column(Alias::new("id")).to_owned()),
		);
	if !transient {
		update.value_expr(
			Alias::new("failed_at"),
			Expr::cust(format!(
				"CASE WHEN failures + 1 >= {GIVE_UP_AFTER} THEN CURRENT_TIMESTAMP END"
			)),
		);
	}
	let mut tx = store.pool.begin(scope).await?;
	native::query(&update.to_string(PostgresQueryBuilder))
		.execute(&mut *tx)
		.await?;
	tx.commit().await?;
	Ok(())
}

/// What `Store::save_run` does after its commit, for a Run the Card Writer
/// ended.
fn after_end(store: &Store, ended: Ended) {
	if let Some(wait) = ended.before.recovery.placement.as_ref()
		&& ended.saved.recovery.placement.is_none()
	{
		super::placement::recovered(wait);
	}
	crate::apps::execution::repositories::inference::record_interruptions(&ended.closed);
	crate::apps::knowledge::repositories::engine_jobs::closing::scheduled_after_terminal(
		store,
		&ended.saved,
	);
}

fn jitter_ms(spread: u64) -> u64 {
	if spread == 0 {
		0
	} else {
		u64::from(Uuid::new_v4().as_u128() as u32) % spread
	}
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
		request_id: row.try_get("request_id")?,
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

/// Gives a Run in Settle Wait back to the ordinary path: restores its
/// pre-settle `ResumeState` and clears Settle Wait (ADR 0227 §1). A worker
/// then finishes it as it would have without the Card Writer.
async fn hand_back(tx: &mut native::Transaction, run: Uuid, request_id: Uuid) -> Result<()> {
	let current = RunInput::read_run(&mut **tx, run).await?;
	let transition = aidash_domain::run_state::machine::next(
		aidash_domain::run_state::RunSlot::from_run(&current),
		aidash_domain::run_state::RunEvent::HandBackSettle { request_id },
		chrono::Utc::now(),
	)?;
	let pending =
		aidash_domain::run_state::encode(&transition.slot.state, &transition.slot.recovery)?;
	let causes = serde_json::to_value(&transition.slot.causes)?;
	let updated = native::query(
		&Query::update()
			.table(Alias::new("task_executions"))
			.value(Alias::new("phase"), transition.slot.state.phase().as_str())
			.value(Alias::new("pending"), pending)
			.value(Alias::new("causes"), causes)
			.value_expr(Alias::new("revision"), Expr::cust("revision + 1"))
			.value_expr(Alias::new("updated_at"), Expr::current_timestamp())
			.and_where(Expr::col("id").eq(Expr::value(run)))
			.and_where(Expr::col("lease_owner").is_null())
			.and_where(reinhardt::query::SimpleExpr::CustomWithExpr(
				"(phase = 'WAITING' AND pending->'data'->>'reason' = 'settle' AND pending->'data'->>'request_id' = ?)"
					.to_owned(),
				vec![Expr::value(request_id.to_string()).into()],
			))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut **tx)
	.await?;
	if updated.rows_affected() != 1 {
		return Err(Error::Conflict(
			"Run left Settle Wait before handback".into(),
		));
	}
	Ok(())
}

async fn step(store: &Store, tx: &mut native::Transaction, card: Uuid) -> Result<Step> {
	// One writer per Card; the request's own lock only keeps a second
	// writer that waited here from taking the same request. A deleted Card
	// has no head: its requests still end, as a synchronous completion
	// without a Card would.
	CardHead::lock(&mut **tx, card).await?;
	let Some(request) = next(tx, card).await? else {
		return Ok(Step::Idle);
	};
	// Card head -> Task -> Run.
	let task = super::store::finalization::task(&mut **tx, request.task_id).await?;
	let (control_str, revision, phase_str, pending, causes_json, waiting): (
		String,
		i64,
		String,
		serde_json::Value,
		serde_json::Value,
		bool,
	) = {
		let row = native::query(
			&Query::select()
				.columns([
					Alias::new("control"),
					Alias::new("control_revision"),
					Alias::new("phase"),
					Alias::new("pending"),
					Alias::new("causes"),
				])
				.expr_as(
					reinhardt::query::SimpleExpr::CustomWithExpr(
						"(lease_owner IS NULL AND phase = 'WAITING' \
						 AND pending->'data'->>'reason' = 'settle' \
						 AND pending->'data'->>'request_id' = ?)"
							.to_owned(),
						vec![Expr::value(request.request_id.to_string()).into()],
					),
					Alias::new("waiting"),
				)
				.from(Alias::new("task_executions"))
				.and_where(Expr::col("id").eq(Expr::value(request.run_id)))
				.lock(LockType::NoKeyUpdate)
				.to_string(PostgresQueryBuilder),
		)
		.fetch_one(&mut **tx)
		.await?;
		(
			row.try_get("control")?,
			row.try_get("control_revision")?,
			row.try_get("phase")?,
			row.try_get("pending")?,
			row.try_get("causes")?,
			row.try_get("waiting")?,
		)
	};
	let now = chrono::Utc::now();
	let run_control: aidash_domain::RunControl =
		serde_json::from_value(serde_json::Value::String(control_str))?;
	let causes: aidash_domain::run_state::RunCauses =
		serde_json::from_value(causes_json).unwrap_or_default();
	let settlement = if waiting {
		let phase: aidash_domain::RunPhase =
			serde_json::from_value(serde_json::Value::String(phase_str))?;
		let (state, _) = aidash_domain::run_state::decode(phase, pending)?;
		aidash_domain::run_state::contracts::derive_settlement(&state, causes.ended_by())
	} else {
		aidash_domain::run_state::SettlementContract::None
	};
	let settle_slot = SettleRequestSlot::from_persisted(
		request.run_id,
		request.request_id,
		request.card_id,
		request.control_revision,
		request.attempts.max(0) as u32,
		request.failures.max(0) as u32,
		request.last_error.clone(),
		request.failed_at,
	);
	let begin = settle_next(
		settle_slot,
		SettleRequestEvent::BeginApply {
			settlement,
			run_control,
			run_control_revision: revision,
			task_owner_matches: task.owner.as_deref() == Some(request.owner.as_str()),
		},
		now,
	)?;
	match begin.effect {
		SettleRequestEffect::ForgetRequest => {
			// The Run left Settle Wait some other way, such as a stop.
			forget(tx, request.run_id).await?;
			return Ok(Step::Done(task.thread_id, None));
		}
		SettleRequestEffect::HandBackToWorker { request_id, .. } => {
			// The authority the completion was made under changed while it
			// waited. Restore the pre-settle ResumeState so a worker finishes
			// the Run under the authority it has now.
			forget(tx, request.run_id).await?;
			hand_back(tx, request.run_id, request_id).await?;
			return Ok(Step::Done(task.thread_id, None));
		}
		SettleRequestEffect::ApplyCompletion => {}
		other => {
			return Err(Error::Internal(format!(
				"unexpected settle begin effect: {other:?}"
			)));
		}
	}
	let mut run = RunInput::read_run(&mut **tx, request.run_id).await?;
	let before = run.clone();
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
	let terminal_cause = TerminalCause::of_completion(&message)
		.or_else(|| failed.then(|| TerminalCause::new(TerminalKind::HarnessFailure)));
	run.context.final_completion = Some(Box::new(message));
	run.context.goal_transcript = None;
	let transition = aidash_domain::run_state::machine::next(
		aidash_domain::run_state::RunSlot::from_run(&run),
		aidash_domain::run_state::RunEvent::CompleteSettle {
			request_id: request.request_id,
			failed,
			terminal_cause,
		},
		now,
	)?;
	let (saved, closed) = store
		.save_run_transition(tx, &run, RunFence::Settle(request.request_id), transition)
		.await?;
	let _ = settle_next(begin.slot, SettleRequestEvent::Succeeded, now)?;
	forget(tx, request.run_id).await?;
	Ok(Step::Done(
		task.thread_id,
		Some(Box::new(Ended {
			before,
			saved,
			closed,
		})),
	))
}

/// Counts a failed try of the Card's oldest request.
async fn failed(
	store: &Store,
	scope: &TenancyScope,
	card: Uuid,
	error: &Error,
	transient: bool,
) -> Result<()> {
	let text = truncate_error(&error.to_string());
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
/// failed. When even that cannot be written, the Run goes back to a worker,
/// whose synchronous completion meets the error itself. Either way the
/// request stays, marked, for diagnosis, and its Run never defers again.
/// A failed statement spoils its transaction, so the fallback is a second one.
async fn give_up(store: &Store, scope: &TenancyScope, card: Uuid) -> Result<()> {
	match abandon_request(store, scope, card, true).await {
		Ok(ended) => {
			if let Some(ended) = ended {
				after_end(store, ended);
			}
			Ok(())
		}
		Err(error) => {
			tracing::warn!(%card, %error, "failing the Task of an unsettled Run failed; handing it back");
			abandon_request(store, scope, card, false).await.map(|_| ())
		}
	}
}

async fn abandon_request(
	store: &Store,
	scope: &TenancyScope,
	card: Uuid,
	fail_task: bool,
) -> Result<Option<Ended>> {
	crate::apps::execution::models::subnode_journal::batch::transaction!(
		&store.pool,
		scope,
		async |tx| {
			CardHead::lock(&mut **tx, card).await?;
			let Some(request) = next(tx, card).await? else {
				return Ok(None);
			};
			if request.failures < GIVE_UP_AFTER {
				return Ok(None);
			}
			let now = chrono::Utc::now();
			let slot = SettleRequestSlot::from_persisted(
				request.run_id,
				request.request_id,
				request.card_id,
				request.control_revision,
				request.attempts.max(0) as u32,
				(request.failures - 1).max(0) as u32,
				request.last_error.clone(),
				request.failed_at,
			);
			let giving_up = settle_next(
				slot,
				SettleRequestEvent::Failed {
					error: request
						.last_error
						.clone()
						.unwrap_or_else(|| "unknown".into()),
					transient: false,
				},
				now,
			)?;
			let SettleRequestEffect::AttemptFailTask { reason, .. } = giving_up.effect else {
				return Ok(None);
			};
			native::query(
				&Query::update()
					.table(Alias::new("settle_requests"))
					.value_expr(Alias::new("failed_at"), Expr::current_timestamp())
					.and_where(Expr::col("run_id").eq(Expr::value(request.run_id)))
					.to_string(PostgresQueryBuilder),
			)
			.execute(&mut **tx)
			.await?;
			if !fail_task {
				let handed = settle_next(
					giving_up.slot,
					SettleRequestEvent::FailTaskFailed {
						error: request
							.last_error
							.clone()
							.unwrap_or_else(|| "unknown".into()),
					},
					now,
				)?;
				let SettleRequestEffect::HandBackToWorker { request_id, .. } = handed.effect else {
					return Err(Error::Internal("expected HandBackToWorker effect".into()));
				};
				hand_back(tx, request.run_id, request_id).await?;
				return Ok(None);
			}
			super::store::finalization::task(&mut **tx, request.task_id).await?;
			let mut run = RunInput::read_run(&mut **tx, request.run_id).await?;
			let before = run.clone();
			let mut completion: Completion = serde_json::from_value(request.completion.0.clone())?;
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
			run.context.goal_transcript = None;
			let finalized =
				settle_next(giving_up.slot, SettleRequestEvent::FailTaskSucceeded, now)?;
			let SettleRequestEffect::CompleteSettleFailed {
				request_id,
				terminal_cause,
			} = finalized.effect
			else {
				return Err(Error::Internal(
					"expected CompleteSettleFailed effect".into(),
				));
			};
			let transition = aidash_domain::run_state::machine::next(
				aidash_domain::run_state::RunSlot::from_run(&run),
				aidash_domain::run_state::RunEvent::CompleteSettle {
					request_id,
					failed: true,
					terminal_cause: Some(terminal_cause),
				},
				now,
			)?;
			let (saved, closed) = store
				.save_run_transition(tx, &run, RunFence::Settle(request_id), transition)
				.await?;
			Ok(Some(Ended {
				before,
				saved,
				closed,
			}))
		},
	)
	.await
}

/// Cards with requests or stop effects waiting, across Tenants, for the
/// sweep.
pub(crate) async fn waiting(store: &Store) -> Result<Vec<(String, Uuid)>> {
	let scope = TenancyScope::Deployment(DeploymentScopeReason::SettleSweep);
	let mut tx = store.pool.begin(&scope).await?;
	let mut cards = std::collections::BTreeSet::new();
	for table in ["settle_requests", "card_effects"] {
		let rows = native::query(
			&Query::select()
				.distinct()
				.columns([Alias::new("tenant"), Alias::new("card_id")])
				.from(Alias::new(table))
				.and_where(Expr::col("failed_at").is_null())
				.limit(100)
				.to_string(PostgresQueryBuilder),
		)
		.fetch_all(&mut *tx)
		.await?;
		for row in rows {
			cards.insert((row.try_get("tenant")?, row.try_get("card_id")?));
		}
	}
	for row in native::query(
		&Query::select()
			.distinct()
			.columns(["tenant", "card_id"].map(Alias::new))
			.from("card_intervention_requests")
			.and_where(Expr::col("obsolete").eq(false))
			.and_where(Expr::col("card_id").is_not_null())
			.and_where(
				Expr::col("change_kind")
					.eq("open")
					.and(
						Expr::col("delivered_to")
							.is_null()
							.or(Expr::col("delivered_to").ne(Expr::subquery(
								interventions::recipient_run(
									Expr::col(("card_intervention_requests", "card_id")).into(),
								),
							)))
							.or(Expr::exists(
								Query::select()
									.expr(Expr::value(1))
									.from("threads")
									.and_where(
										Expr::col("id")
											.equals(("card_intervention_requests", "card_id")),
									)
									.and_where(
										Expr::col("closed_at")
											.is_not_null()
											.or(Expr::col("deleted_at").is_not_null()),
									)
									.to_owned(),
							)),
					)
					.or(Expr::col("change_kind").ne("open").and(Expr::exists(
						Query::select()
							.expr(Expr::value(1))
							.from_as("card_intervention_requests", Alias::new("earlier"))
							.and_where(
								Expr::col(("earlier", "run_id"))
									.equals(("card_intervention_requests", "run_id")),
							)
							.and_where(
								Expr::col(("earlier", "card_id"))
									.equals(("card_intervention_requests", "card_id")),
							)
							.and_where(
								Expr::col(("earlier", "generation"))
									.lte(Expr::col(("card_intervention_requests", "generation"))),
							)
							.and_where(Expr::col(("earlier", "change_kind")).eq("open"))
							.and_where(Expr::col(("earlier", "obsolete")).eq(false))
							.to_owned(),
					))),
			)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(&mut *tx)
	.await?
	{
		cards.insert((row.try_get("tenant")?, row.try_get("card_id")?));
	}
	tx.commit().await?;
	Ok(cards.into_iter().collect())
}

async fn deliver(store: &Store, scope: &TenancyScope, card: Uuid) {
	let mut backoff_ms = FIRST_BACKOFF_MS;
	loop {
		match interventions::turn(store, scope, card).await {
			Ok(_) | Err(Error::TenantDeleted) => return,
			Err(err) if retryable(&err) && backoff_ms < MAX_BACKOFF_MS => {
				let wait = backoff_ms + jitter_ms(backoff_ms / 2);
				tokio::time::sleep(Duration::from_millis(wait)).await;
				backoff_ms = (backoff_ms * 2).min(MAX_BACKOFF_MS);
			}
			Err(err) => {
				tracing::warn!(%card,error=%err,"Intervention delivery deferred to sweep");
				return;
			}
		}
	}
}

static ACTIVE: std::sync::LazyLock<std::sync::Mutex<std::collections::HashSet<Uuid>>> =
	std::sync::LazyLock::new(Default::default);
struct Turn(Uuid);
impl Turn {
	fn take(card: Uuid) -> Option<Self> {
		ACTIVE
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner)
			.insert(card)
			.then(|| Self(card))
	}
}
impl Drop for Turn {
	fn drop(&mut self) {
		ACTIVE
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner)
			.remove(&self.0);
	}
}

pub(super) fn wake_interventions(store: &Store, scope: TenancyScope, card: Uuid) {
	let Some(turn) = Turn::take(card) else { return };
	let store = store.clone();
	tokio::spawn(async move {
		let _turn = turn;
		tokio::time::sleep(FIRST_BACKOFF).await;
		deliver(&store, &scope, card).await;
	});
}

/// Runs the Card Writer for `card` now, off the worker's request, and
/// dispatches the next work of the Threads whose Tasks it ended.
pub(crate) fn start(federation: crate::federation::Federation, scope: TenancyScope, card: Uuid) {
	let Some(turn) = Turn::take(card) else { return };
	tokio::spawn(async move {
		let _turn = turn;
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
						Ok(scope) => {
							if let Some(_turn) = Turn::take(card) {
								settle_and_dispatch(&federation, &scope, card).await
							}
						}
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
