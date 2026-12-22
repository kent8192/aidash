//! Settle Requests and the Card Writer (#1847, ADR 0222).
//!
//! A worker ending a Run whose Card holds work no longer settles that work
//! in its own transaction, where every busy teammate made it fail. It leaves
//! a Settle Request, lets go of the Run and stops (Settle Wait). The Card
//! Writer then takes one request at a time, in arrival order, under the
//! Card's head lock: it completes the Task, settles the held work and ends
//! the Run in one commit, as ADR 0216 requires.
mod interventions;
use super::store::{Publication, RunFence, Store};
use crate::apps::execution::models::{CardHead, RunInbox, RunInput, RunLease, SettleRequest};
use crate::database::native;
use crate::domain::{Run, TaskStatus};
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
/// busy Card cannot hold a sweep forever. Stop effects keep their own reserved
/// slice of the 30 s turn so a contended Settle Request cannot starve them.
const TURN_REQUESTS: usize = 64;
const REQUEST_TURN_TIME: Duration = Duration::from_secs(20);
const EFFECT_TURN_TIME: Duration = Duration::from_secs(10);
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
	enter(
		tx,
		card,
		task_id,
		run,
		owner,
		key,
		completion,
		publication,
		abandon,
	)
	.await?;
	Ok(Some(card))
}

/// Leaves the Settle Request of `run` for the Card Writer of `card` and puts
/// the Run in Settle Wait, releasing the worker's lease.
#[allow(clippy::too_many_arguments)] // The completion's own parameters.
pub(super) async fn enter(
	tx: &mut native::Transaction,
	card: Uuid,
	task_id: Uuid,
	run: Uuid,
	owner: &str,
	key: &str,
	completion: &Completion,
	publication: Publication,
	abandon: &[Uuid],
) -> Result<()> {
	// A gateway Pause or a person's stop can commit between the read below and
	// the write after it. Locking the Run first keeps what they wrote, such as
	// `egress_budget_paused`, and keeps the recorded control revision true.
	native::query(
		&Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("task_executions"))
			.and_where(Expr::col("id").eq(Expr::value(run)))
			.lock(LockType::NoKeyUpdate)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut **tx)
	.await?;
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
		.and_where(Expr::col("control").eq("ACTIVE"))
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
	let mut transition = aidash_domain::run_state::machine::next(
		aidash_domain::run_state::RunSlot::from_run(&current),
		aidash_domain::run_state::RunEvent::EnterSettle {
			request_id,
			task_id,
			card_id: card,
		},
		chrono::Utc::now(),
	)?;
	// The Card Writer ends the Task before the Run, and the Task's settlement
	// reads the cause from the Run. A hand-back clears it again.
	if let Some(cause) = TerminalCause::of_completion(completion) {
		transition.slot.causes.terminal_cause = Some(cause);
	}
	let pending =
		aidash_domain::run_state::encode(&transition.slot.state, &transition.slot.recovery)?;
	let causes = serde_json::to_value(&transition.slot.causes)?;
	let updated = native::query(
		&Query::update()
			.table(Alias::new("task_executions"))
			.value(
				Alias::new("phase"),
				aidash_domain::RunPhase::Waiting.as_str(),
			)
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
	RunLease::clear(&mut **tx, run).await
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

/// The Card Writer for `card`: settles its waiting requests in arrival
/// order until none is left or its turn ends, then drains queued stop effects
/// within their own reserved slice of the turn. Returns the Threads whose
/// Tasks ended, for the caller to dispatch their next work.
pub(crate) async fn drain(store: &Store, scope: &TenancyScope, card: Uuid) -> Vec<Uuid> {
	// Each class has its own turn budget. A retry storm in one class
	// cannot spend the other two classes' turns.
	deliver(store, scope, card).await;
	drain_with_budgets(store, scope, card, REQUEST_TURN_TIME, EFFECT_TURN_TIME).await
}

async fn drain_with_budgets(
	store: &Store,
	scope: &TenancyScope,
	card: Uuid,
	request_budget: Duration,
	effect_budget: Duration,
) -> Vec<Uuid> {
	let started = Instant::now();
	let mut threads = Vec::new();
	let mut backoff = FIRST_BACKOFF;
	let mut warned = None;
	let mut effects_applied = 0;
	while threads.len() < TURN_REQUESTS && started.elapsed() < request_budget {
		let mut selected = None;
		let result = crate::apps::execution::models::subnode_journal::batch::transaction!(
			&store.pool,
			scope,
			async |tx| step(store, tx, card, &mut selected).await,
		)
		.await;
		crate::database::sweep::record("settle_card", card, &result);
		match result {
			Ok(Step::Idle) => break,
			Ok(Step::Done(thread, ended)) => {
				if let Some(ended) = ended {
					after_end(store, *ended);
				}
				threads.push(thread);
				backoff = FIRST_BACKOFF;
				warned = None;
			}
			Err(error) => {
				let transient = retryable(&error);
				if let Some(attempt) = selected {
					if warned != Some(attempt)
						&& chrono::Utc::now()
							.signed_duration_since(attempt.created_at)
							.to_std()
							.is_ok_and(|age| age >= SLOW)
					{
						tracing::warn!(%card, run = %attempt.run, %error, "a Settle Request has waited over a minute");
						warned = Some(attempt);
					}
					match failed(store, scope, card, attempt, &error, transient).await {
						Ok(true) => {
							if let Err(error) = give_up(store, scope, card, attempt).await {
								tracing::warn!(%card, %error, "ending a Run whose Card would not settle failed");
							}
						}
						Ok(false) => {}
						Err(record) => {
							tracing::warn!(%card, error = %record, "recording a Settle failure failed")
						}
					}
				} else if !transient {
					tracing::warn!(%card, %error, "could not select a Settle Request");
					break;
				}
				if crate::database::sweep::active() && transient {
					break;
				}
				// Interleave one ready stop effect while the Settle Request
				// backs off so settlement contention does not delay cancellation.
				if effects_applied < TURN_REQUESTS
					&& try_one_effect(store, scope, card).await == EffectProgress::Applied
				{
					effects_applied += 1;
				}
				let remaining = request_budget.saturating_sub(started.elapsed());
				if remaining.is_zero() {
					break;
				}
				tokio::time::sleep(jittered(backoff).min(remaining)).await;
				backoff = (backoff * 2).min(MAX_BACKOFF);
			}
		}
	}
	drain_effects(store, scope, card, effect_budget, effects_applied).await;
	threads
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum EffectProgress {
	Idle,
	Applied,
	Failed { transient: bool },
}

async fn try_one_effect(store: &Store, scope: &TenancyScope, card: Uuid) -> EffectProgress {
	let mut attempted = None;
	let result = crate::apps::execution::models::subnode_journal::batch::transaction!(
		&store.pool,
		scope,
		async |tx| {
			attempted = None;
			effect_step(store, tx, card, &mut attempted).await
		},
	)
	.await;
	crate::database::sweep::record("settle_card_effect", card, &result);
	match result {
		Ok(false) => EffectProgress::Idle,
		Ok(true) => EffectProgress::Applied,
		Err(error) => {
			let transient = retryable(&error);
			if let Some(effect_id) = attempted
				&& let Err(record) =
					effect_failed(store, scope, card, effect_id, &error, transient).await
			{
				tracing::warn!(%card, %effect_id, error = %record, "recording a stop effect failure failed");
			}
			if !transient {
				tracing::warn!(%card, ?attempted, %error, "a stop effect failed");
			}
			EffectProgress::Failed { transient }
		}
	}
}

/// Applies `card`'s queued stop effects, one per transaction, in the order
/// their stop emitted them (#1847, ADR 0222), within its own reserved turn
/// budget. A busy member makes the writer back off and try again: it waits
/// its turn instead of refusing.
async fn drain_effects(
	store: &Store,
	scope: &TenancyScope,
	card: Uuid,
	budget: Duration,
	mut applied: usize,
) {
	let started = Instant::now();
	let mut backoff = FIRST_BACKOFF;
	while applied < TURN_REQUESTS && started.elapsed() < budget {
		match try_one_effect(store, scope, card).await {
			EffectProgress::Idle => break,
			EffectProgress::Applied => {
				applied += 1;
				backoff = FIRST_BACKOFF;
			}
			EffectProgress::Failed { transient } => {
				if crate::database::sweep::active() && transient {
					break;
				}
				let remaining = budget.saturating_sub(started.elapsed());
				if remaining.is_zero() {
					break;
				}
				tokio::time::sleep(jittered(backoff).min(remaining)).await;
				backoff = (backoff * 2).min(MAX_BACKOFF);
			}
		}
	}
}

/// The oldest queued effect of `card`, applied under the Card's head lock.
/// Records the attempted effect ID in `attempted` before decoding or applying
/// so failure accounting after rollback targets that exact row. Returns
/// whether there was one.
async fn effect_step(
	store: &Store,
	tx: &mut native::Transaction,
	card: Uuid,
	attempted: &mut Option<Uuid>,
) -> Result<bool> {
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
	*attempted = Some(id);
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

/// Counts a failed try against the exact queued effect `effect_id` under the
/// Card Writer fence. If a competing writer already applied and deleted
/// `effect_id` before accounting ran, this is a no-op and never charges a
/// later healthy effect. After [`GIVE_UP_AFTER`] failures retrying cannot fix,
/// the row stops blocking the Card and stays for diagnosis.
async fn effect_failed(
	store: &Store,
	scope: &TenancyScope,
	card: Uuid,
	effect_id: Uuid,
	error: &Error,
	transient: bool,
) -> Result<()> {
	let text: String = error.to_string().chars().take(512).collect();
	let counter = if transient { "attempts" } else { "failures" };
	let mut update = Query::update();
	update
		.table(Alias::new("card_effects"))
		.value_expr(Alias::new(counter), Expr::cust(format!("{counter} + 1")))
		.value(Alias::new("last_error"), text)
		.and_where(Expr::col("id").eq(Expr::value(effect_id)))
		.and_where(Expr::col("card_id").eq(Expr::value(card)))
		.and_where(Expr::col("failed_at").is_null());
	if !transient {
		update.value_expr(
			Alias::new("failed_at"),
			Expr::cust(format!(
				"CASE WHEN failures + 1 >= {GIVE_UP_AFTER} THEN CURRENT_TIMESTAMP END"
			)),
		);
	}
	let mut tx = store.pool.begin(scope).await?;
	// A deleted Card has no head to lock, but its effect is still tried, so its
	// failure still counts. The update locks the row itself.
	CardHead::lock(&mut *tx, card).await?;
	native::query(&update.to_string(PostgresQueryBuilder))
		.execute(&mut *tx)
		.await?;
	tx.commit().await?;
	Ok(())
}

/// What `Store::save_run` does after its commit, for a Run the Card Writer
/// ended.
fn after_end(store: &Store, ended: Ended) {
	// The Task may have left a Fold, which the workers take from here.
	super::task_pods::wake_checkpoint_work();
	super::task_pods::fold::wake();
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

fn jittered(base: Duration) -> Duration {
	let spread = base.as_millis() as u64 / 2;
	let jitter = if spread == 0 {
		0
	} else {
		u64::from(Uuid::new_v4().as_u128() as u32) % spread
	};
	let offset = Duration::from_millis(jitter);
	if base == MAX_BACKOFF {
		base - offset
	} else {
		base + offset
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

/// The exact request one try took, so its failure is never charged to
/// another request that became the Card's oldest meanwhile.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Attempt {
	run: Uuid,
	created_at: chrono::DateTime<chrono::Utc>,
}

impl From<&SettleRequest> for Attempt {
	fn from(request: &SettleRequest) -> Self {
		Self {
			run: request.run_id,
			created_at: request.created_at,
		}
	}
}

/// Locks the Task and the Run of `request` and tells whether it may still end
/// them. When it may not, the request is dropped, and a Run still in its
/// Settle Wait goes back to a worker.
async fn authorized(tx: &mut native::Transaction, request: &SettleRequest) -> Result<(Uuid, bool)> {
	// Card head -> Task -> Run.
	let task = super::store::finalization::task(&mut **tx, request.task_id).await?;
	let (control, revision, waiting): (String, i64, bool) = {
		let row = native::query(
			&Query::select()
				.columns([Alias::new("control"), Alias::new("control_revision")])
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
			row.try_get("waiting")?,
		)
	};
	if !waiting {
		// The Run left Settle Wait some other way, such as a stop.
		forget(tx, request.run_id).await?;
		return Ok((task.thread_id, false));
	}
	if control != "ACTIVE"
		|| task.owner.as_deref() != Some(request.owner.as_str())
		|| revision != request.control_revision
	{
		// The authority the completion was made under changed while it
		// waited. Restore the pre-settle ResumeState so a worker finishes
		// the Run under the authority it has now.
		forget(tx, request.run_id).await?;
		hand_back(tx, request.run_id, request.request_id).await?;
		return Ok((task.thread_id, false));
	}
	Ok((task.thread_id, true))
}

/// Puts the model's last reply in the history of a Run the Card Writer ends. The
/// worker left before it could save it. A missing reply does not keep the Card's
/// work unsettled, but it is never silent.
fn record_reply(run: &mut Run) -> Result<()> {
	use aidash_harness::agent::{FinalTurn, record_final_turn};
	match record_final_turn(run)? {
		FinalTurn::Recorded | FinalTurn::NoModel => {}
		FinalTurn::Missing => {
			tracing::warn!(run_id = %run.id, "a Run in Settle Wait keeps no final reply; its history ends without one");
		}
	}
	Ok(())
}

async fn step(
	store: &Store,
	tx: &mut native::Transaction,
	card: Uuid,
	selected: &mut Option<Attempt>,
) -> Result<Step> {
	// One writer per Card; the request's own lock only keeps a second
	// writer that waited here from taking the same request. A deleted Card
	// has no head: its requests still end, as a synchronous completion
	// without a Card would.
	*selected = None;
	CardHead::lock(&mut **tx, card).await?;
	let Some(request) = next(tx, card).await? else {
		return Ok(Step::Idle);
	};
	*selected = Some(Attempt::from(&request));
	let (thread, allowed) = authorized(tx, &request).await?;
	if !allowed {
		return Ok(Step::Done(thread, None));
	}
	let mut run = RunInput::read_run(&mut **tx, request.run_id).await?;
	let before = run.clone();
	record_reply(&mut run)?;
	let completion: Completion = serde_json::from_value(request.completion.0.clone())?;
	if run.context.is_external_agent_seat()
		&& !completion.failed()
		&& crate::authorization::execution::conductor::settlement::seat_was_asked_again(
			&mut **tx, card, run.id,
		)
		.await?
	{
		// The worker answers the new Ask on its own turn, then ends the Run.
		forget(tx, request.run_id).await?;
		hand_back(tx, request.run_id, request.request_id).await?;
		return Ok(Step::Done(thread, None));
	}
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
		chrono::Utc::now(),
	)?;
	let (saved, closed, wakes) = store
		.save_run_transition(tx, &run, RunFence::Settle(request.request_id), transition)
		.await?;
	// Card Writer is already running on this Card; any resolution notice is
	// picked up on the Card Writer's next intervention turn.
	wakes.defer_to_sweep();
	forget(tx, request.run_id).await?;
	Ok(Step::Done(
		thread,
		Some(Box::new(Ended {
			before,
			saved,
			closed,
		})),
	))
}

/// Counts a failed try of the request `attempt` names. Returns whether it is
/// time to give up on it.
/// A different writer may have finished this request since our rollback.
async fn failed(
	store: &Store,
	scope: &TenancyScope,
	card: Uuid,
	attempt: Attempt,
	error: &Error,
	transient: bool,
) -> Result<bool> {
	let mut tx = store.pool.begin(scope).await?;
	CardHead::lock(&mut *tx, card).await?;
	let Some(request) = next(&mut tx, card)
		.await?
		.filter(|r| Attempt::from(r) == attempt)
	else {
		tx.rollback().await?;
		return Ok(false);
	};
	let text: String = error.to_string().chars().take(512).collect();
	let counter = if transient { "attempts" } else { "failures" };
	native::query(
		&Query::update()
			.table(Alias::new("settle_requests"))
			.value_expr(Alias::new(counter), Expr::cust(format!("{counter} + 1")))
			.value(Alias::new("last_error"), text)
			.and_where(Expr::col("run_id").eq(Expr::value(attempt.run)))
			.and_where(Expr::col("failed_at").is_null())
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await?;
	tx.commit().await?;
	Ok(!transient && request.failures >= GIVE_UP_AFTER - 1)
}

/// After [`GIVE_UP_AFTER`] failures retrying cannot fix, the oldest request
/// stops blocking its Card: the Task fails and the Run ends as Settle
/// failed. When even that cannot be written, the Run goes back to a worker,
/// whose synchronous completion meets the error itself. Either way the
/// request stays, marked, for diagnosis, and its Run never defers again.
/// A failed statement spoils its transaction, so the fallback is a second one.
async fn give_up(store: &Store, scope: &TenancyScope, card: Uuid, attempt: Attempt) -> Result<()> {
	match abandon_request(store, scope, card, attempt, true).await {
		Ok(ended) => {
			if let Some(ended) = ended {
				after_end(store, ended);
			}
			Ok(())
		}
		Err(error) if retryable(&error) => Err(error),
		Err(error) => {
			tracing::warn!(%card, %error, "failing the Task of an unsettled Run failed; handing it back");
			abandon_request(store, scope, card, attempt, false)
				.await
				.map(|_| ())
		}
	}
}

async fn abandon_request(
	store: &Store,
	scope: &TenancyScope,
	card: Uuid,
	attempt: Attempt,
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
			if Attempt::from(&request) != attempt
				|| request.failures < GIVE_UP_AFTER
				|| !authorized(tx, &request).await?.1
			{
				return Ok(None);
			}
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
				hand_back(tx, request.run_id, request.request_id).await?;
				return Ok(None);
			}
			let reason = format!(
				"settle_failed: {}",
				request.last_error.as_deref().unwrap_or("unknown")
			);
			let mut run = RunInput::read_run(&mut **tx, request.run_id).await?;
			let before = run.clone();
			record_reply(&mut run)?;
			let mut completion: Completion = serde_json::from_value(request.completion.0.clone())?;
			completion.harness_failure = Some(reason.clone());
			completion.outcome_reason = Some(reason);
			completion.verdict = None;
			// The Task ends first and settles the attempt, so the cause has to
			// be on the Run before it.
			run.causes.terminal_cause = Some(TerminalCause::new(TerminalKind::SettleFailed));
			native::query(
				&Query::update()
					.table(Alias::new("task_executions"))
					.value_expr(
						Alias::new("causes"),
						Expr::cust_with_values(
							"causes || ?::jsonb",
							[Expr::value(serde_json::json!({
								"terminal_cause": run.causes.terminal_cause,
							}))],
						),
					)
					.and_where(Expr::col("id").eq(Expr::value(run.id)))
					.to_string(PostgresQueryBuilder),
			)
			.execute(&mut **tx)
			.await?;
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
			run.causes.current_wait = None;
			run.context.goal_transcript = None;
			let transition = aidash_domain::run_state::machine::next(
				aidash_domain::run_state::RunSlot::from_run(&run),
				aidash_domain::run_state::RunEvent::CompleteSettle {
					request_id: request.request_id,
					failed: true,
					terminal_cause: Some(TerminalCause::new(TerminalKind::SettleFailed)),
				},
				chrono::Utc::now(),
			)?;
			let (saved, closed, wakes) = store
				.save_run_transition(tx, &run, RunFence::Settle(request.request_id), transition)
				.await?;
			wakes.defer_to_sweep();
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
	let mut backoff = FIRST_BACKOFF;
	loop {
		match interventions::turn(store, scope, card).await {
			Ok(()) | Err(Error::TenantDeleted) => return,
			Err(err) if retryable(&err) && backoff < MAX_BACKOFF => {
				tokio::time::sleep(jittered(backoff)).await;
				backoff *= 2;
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
		crate::database::provider_io::run_root(async |outside| {
			settle_and_dispatch(outside, &federation, &scope, card).await;
		})
		.await;
	});
}

async fn settle_and_dispatch(
	outside: &mut aidash_application::OutsideTx,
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
				outside, federation, scope, thread,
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
								crate::database::sweep::bounded(crate::database::run_owner(
									crate::database::run_root(async |outside| {
										settle_and_dispatch(outside, &federation, &scope, card)
											.await;
									}),
								))
								.await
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

#[cfg(test)]
#[path = "../tests/settle_writer.rs"]
mod settle_writer;

#[cfg(test)]
pub(crate) async fn drain_for_test(
	store: &Store,
	scope: &TenancyScope,
	card: Uuid,
	request_budget: Duration,
	effect_budget: Duration,
) -> Vec<Uuid> {
	drain_with_budgets(store, scope, card, request_budget, effect_budget).await
}

#[cfg(test)]
pub(crate) async fn effect_step_for_test(
	store: &Store,
	scope: &TenancyScope,
	card: Uuid,
) -> (Result<bool>, Option<Uuid>) {
	let mut attempted = None;
	let result = crate::apps::execution::models::subnode_journal::batch::transaction!(
		&store.pool,
		scope,
		async |tx| {
			attempted = None;
			effect_step(store, tx, card, &mut attempted).await
		},
	)
	.await;
	(result, attempted)
}

#[cfg(test)]
pub(crate) async fn effect_failed_for_test(
	store: &Store,
	scope: &TenancyScope,
	card: Uuid,
	effect_id: Uuid,
	error: &Error,
	transient: bool,
) -> Result<()> {
	effect_failed(store, scope, card, effect_id, error, transient).await
}
