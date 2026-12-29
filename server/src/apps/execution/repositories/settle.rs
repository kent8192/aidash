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
use crate::database::lock_order::{self, LockKey, LockMode, LockResource, NonBlocking};
use crate::database::native;
use crate::domain::{Run, TaskStatus};
use crate::{Error, Result};
use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
use aidash_domain::card_settlement::{
	FIRST_BACKOFF_MS, GIVE_UP_AFTER as DOMAIN_GIVE_UP_AFTER, SettleRequestEffect,
	SettleRequestEvent, SettleRequestSlot, settle_next, truncate_error,
};
use aidash_domain::deliverable::Completion;
use aidash_domain::run_state::{TerminalCause, TerminalKind};
use aidash_harness::agent::restore_final_turn;
use reinhardt::query::{
	Alias, Expr, ExprTrait, Order, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use std::collections::{BTreeSet, HashMap};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};
use uuid::Uuid;

/// Requests one turn of the Card Writer handles before it lets go, so one
/// busy Card cannot hold a sweep forever.
const TURN_REQUESTS: usize = 64;
const TURN_TIME: Duration = Duration::from_secs(30);
/// Per-queue attempt and success caps across the four logical Card Writer
/// queue slots (4 * 16 == TURN_REQUESTS = 64; ADR 0233 §3).
const PER_KIND_ATTEMPT_CAP: usize = TURN_REQUESTS / QueueKind::ALL.len();
const PER_KIND_SUCCESS_CAP: usize = TURN_REQUESTS / QueueKind::ALL.len();
const WAITING_PAGE_LIMIT: u64 = 100;
/// Failures retrying cannot fix before the Run ends as Settle failed (or a
/// paid judgment routes to explicit Intervention).
const GIVE_UP_AFTER: i32 = DOMAIN_GIVE_UP_AFTER as i32;
const FIRST_BACKOFF: Duration = Duration::from_millis(FIRST_BACKOFF_MS);
const MAX_BACKOFF: Duration = Duration::from_secs(2);
/// A request still waiting this long is logged; it keeps being retried.
const SLOW: Duration = Duration::from_secs(60);
/// How often the sweep looks for requests no one is handling, such as
/// those left by a restart.
pub(crate) const SWEEP_EVERY: Duration = Duration::from_secs(5);

/// Logical queue kinds owned by the Card Writer (ADR 0222, ADR 0227, ADR 0233).
///
/// `Intervention` delivers the notices of `card_intervention_requests` in one
/// batch, then those of failed paid judge requests one at a time.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum QueueKind {
	Settle,
	Effect,
	Intervention,
	Judge,
}

impl QueueKind {
	const ALL: [Self; 4] = [Self::Settle, Self::Effect, Self::Intervention, Self::Judge];

	const fn index(self) -> usize {
		match self {
			Self::Settle => 0,
			Self::Effect => 1,
			Self::Intervention => 2,
			Self::Judge => 3,
		}
	}

	const fn as_str(self) -> &'static str {
		match self {
			Self::Settle => "settle_requests",
			Self::Effect => "card_effects",
			Self::Intervention => "card_intervention_requests",
			Self::Judge => "card_judge_requests",
		}
	}
}

#[derive(Clone, Copy, Debug)]
struct SlowClock {
	first_waiting_at: Instant,
	last_warned_at: Option<Instant>,
}

impl SlowClock {
	fn new(now: Instant) -> Self {
		Self {
			first_waiting_at: now,
			last_warned_at: None,
		}
	}

	fn should_warn(&mut self, now: Instant, threshold: Duration) -> Option<Duration> {
		let elapsed = now.saturating_duration_since(self.first_waiting_at);
		if elapsed < threshold {
			return None;
		}
		if self
			.last_warned_at
			.is_some_and(|last| now.saturating_duration_since(last) < threshold)
		{
			return None;
		}
		self.last_warned_at = Some(now);
		Some(elapsed)
	}
}

#[derive(Default)]
struct SchedulerState {
	next_start_kind: usize,
	slow_clocks: HashMap<(Uuid, QueueKind), SlowClock>,
	/// Requests a turn set aside before it reached the end of their queue.
	set_aside: HashMap<(Uuid, QueueKind), BTreeSet<Uuid>>,
	card_cursor: Option<(String, Uuid)>,
}

impl SchedulerState {
	fn take_start_kind(&mut self) -> usize {
		let current = self.next_start_kind % QueueKind::ALL.len();
		self.next_start_kind = (current + 1) % QueueKind::ALL.len();
		current
	}

	fn record_waiting(&mut self, card: Uuid, kind: QueueKind, now: Instant) -> Option<Duration> {
		self.slow_clocks
			.entry((card, kind))
			.or_insert_with(|| SlowClock::new(now))
			.should_warn(now, SLOW)
	}

	fn clear_waiting(&mut self, card: Uuid, kind: QueueKind) {
		self.slow_clocks.remove(&(card, kind));
	}
}

/// Requests of one kind that a pass over the queue leaves behind, so that those
/// behind them proceed. A turn tries a bounded number of requests, so one that
/// ends before it reached the end of the queue leaves these for the next turn,
/// which goes on behind them. Otherwise a full turn of waiting requests would
/// hide the rest for good.
///
/// Every try either settles a request, which restarts the pass, or adds one to
/// `ids`. A pass therefore ends after at most one turn per queued request, and
/// each request is looked at again then, whatever the others keep returning.
struct SetAside {
	card: Uuid,
	kind: QueueKind,
	ids: BTreeSet<Uuid>,
	/// Whether the turn that reaches the end of the queue goes on at its front:
	/// an earlier turn set some of these aside, or one of them failed and is
	/// tried again within the turn.
	again: bool,
}

impl SetAside {
	fn resume(card: Uuid, kind: QueueKind) -> Self {
		let ids = SCHEDULER
			.lock()
			.unwrap_or_else(|poisoned| poisoned.into_inner())
			.set_aside
			.remove(&(card, kind))
			.unwrap_or_default();
		Self {
			card,
			kind,
			again: !ids.is_empty(),
			ids,
		}
	}

	/// Passes over a request that waits for something another one may bring.
	fn waits(&mut self, id: Uuid) {
		self.ids.insert(id);
	}

	/// Passes over a request that failed, and comes back to it.
	fn failed(&mut self, id: Uuid) {
		self.ids.insert(id);
		self.again = true;
	}

	/// Starts again at the front of the queue.
	fn restart(&mut self) {
		self.ids.clear();
		self.again = false;
	}

	/// Nothing is left behind these requests. Returns whether this turn has to
	/// look at the front too.
	fn reached_end(&mut self) -> bool {
		let again = self.again;
		self.restart();
		again
	}

	fn keep(self) {
		if !self.ids.is_empty() {
			SCHEDULER
				.lock()
				.unwrap_or_else(|poisoned| poisoned.into_inner())
				.set_aside
				.insert((self.card, self.kind), self.ids);
		}
	}
}

static SCHEDULER: LazyLock<Mutex<SchedulerState>> =
	LazyLock::new(|| Mutex::new(SchedulerState::default()));

fn take_start_kind() -> usize {
	SCHEDULER
		.lock()
		.unwrap_or_else(|poisoned| poisoned.into_inner())
		.take_start_kind()
}

fn record_slow_waiting(card: Uuid, kind: QueueKind, now: Instant) -> Option<Duration> {
	SCHEDULER
		.lock()
		.unwrap_or_else(|poisoned| poisoned.into_inner())
		.record_waiting(card, kind, now)
}

fn clear_slow_waiting(card: Uuid, kind: QueueKind) {
	SCHEDULER
		.lock()
		.unwrap_or_else(|poisoned| poisoned.into_inner())
		.clear_waiting(card, kind);
}

#[derive(Clone, Debug)]
struct KindBudget {
	enabled: bool,
	idle: bool,
	attempts: usize,
	successes: usize,
	backoff: Duration,
	next_attempt_at: Option<Instant>,
}

impl KindBudget {
	fn new(enabled: bool) -> Self {
		Self {
			enabled,
			idle: false,
			attempts: 0,
			successes: 0,
			backoff: FIRST_BACKOFF,
			next_attempt_at: None,
		}
	}

	fn eligible(&self, attempt_cap: usize, success_cap: usize) -> bool {
		self.enabled && !self.idle && self.attempts < attempt_cap && self.successes < success_cap
	}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NextAction {
	Run(QueueKind),
	SleepUntil(Instant),
	Done,
}

struct TurnScheduler {
	cursor: usize,
	started: Instant,
	turn_attempts_cap: usize,
	turn_successes_cap: usize,
	per_kind_attempts_cap: usize,
	per_kind_successes_cap: usize,
	turn_time: Duration,
	kinds: [KindBudget; 4],
}

impl TurnScheduler {
	/// `federated` turns also drain the kind that needs a [`Federation`].
	///
	/// [`Federation`]: crate::federation::Federation
	fn new(start_kind: usize, started: Instant, federated: bool) -> Self {
		Self {
			cursor: start_kind % QueueKind::ALL.len(),
			started,
			turn_attempts_cap: TURN_REQUESTS,
			turn_successes_cap: TURN_REQUESTS,
			per_kind_attempts_cap: PER_KIND_ATTEMPT_CAP,
			per_kind_successes_cap: PER_KIND_SUCCESS_CAP,
			turn_time: TURN_TIME,
			kinds: [
				KindBudget::new(true),
				KindBudget::new(true),
				KindBudget::new(true),
				KindBudget::new(federated),
			],
		}
	}

	fn total_attempts(&self) -> usize {
		self.kinds.iter().map(|k| k.attempts).sum()
	}

	fn total_successes(&self) -> usize {
		self.kinds.iter().map(|k| k.successes).sum()
	}

	fn pick_next(&mut self, now: Instant) -> NextAction {
		let deadline = self.started + self.turn_time;
		if now >= deadline
			|| self.total_attempts() >= self.turn_attempts_cap
			|| self.total_successes() >= self.turn_successes_cap
		{
			return NextAction::Done;
		}
		let count = QueueKind::ALL.len();
		for offset in 0..count {
			let idx = (self.cursor + offset) % count;
			let slot = &self.kinds[idx];
			if !slot.eligible(self.per_kind_attempts_cap, self.per_kind_successes_cap) {
				continue;
			}
			if slot.next_attempt_at.is_none_or(|at| at <= now) {
				self.cursor = (idx + 1) % count;
				return NextAction::Run(QueueKind::ALL[idx]);
			}
		}
		let earliest = self
			.kinds
			.iter()
			.filter(|slot| slot.eligible(self.per_kind_attempts_cap, self.per_kind_successes_cap))
			.filter_map(|slot| slot.next_attempt_at)
			.min();
		match earliest {
			Some(at) if at < deadline => NextAction::SleepUntil(at),
			_ => NextAction::Done,
		}
	}

	fn record_idle(&mut self, kind: QueueKind) {
		let slot = &mut self.kinds[kind.index()];
		slot.idle = true;
		slot.next_attempt_at = None;
		slot.backoff = FIRST_BACKOFF;
	}

	fn record_success(&mut self, kind: QueueKind) {
		let slot = &mut self.kinds[kind.index()];
		slot.attempts += 1;
		slot.successes += 1;
		slot.backoff = FIRST_BACKOFF;
		slot.next_attempt_at = None;
	}

	/// Counts a try that only set one request aside; the next may run at once.
	fn record_deferral(&mut self, kind: QueueKind) {
		self.kinds[kind.index()].attempts += 1;
	}

	/// Looks at a kind again after another kind gave it new work.
	fn wake(&mut self, kind: QueueKind) {
		self.kinds[kind.index()].idle = false;
	}

	fn record_failure(&mut self, kind: QueueKind, now: Instant, wait: Duration) {
		let slot = &mut self.kinds[kind.index()];
		slot.attempts += 1;
		slot.next_attempt_at = Some(now + wait);
		slot.backoff = (slot.backoff * 2).min(MAX_BACKOFF);
	}

	fn backoff_for(&self, kind: QueueKind) -> Duration {
		self.kinds[kind.index()].backoff
	}
}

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
	lock_order::locked_ids(
		&mut **tx,
		LockResource::TaskExecutions,
		vec![LockKey::Uuid(run)],
		LockMode::NoKeyUpdate,
		None,
		Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("task_executions"))
			.and_where(Expr::col("id").eq(Expr::value(run)))
			.to_owned(),
		"id",
	)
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
	let inserted = lock_order::execute_fresh_row(
		&mut **tx,
		LockResource::SettleRequests,
		LockKey::Uuid(run),
		None,
		|insert| {
			insert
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
				.from_subquery(source);
		},
	)
	.await?;
	if inserted != 1 {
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
	let updated = lock_order::execute_update_for_mode(
		&mut **tx,
		LockResource::TaskExecutions,
		vec![LockKey::Uuid(run)],
		LockMode::NoKeyUpdate,
		false,
		|update| {
			update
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
				.and_where(Expr::col("phase").is_not_in(["COMPLETED", "FAILED", "CANCELLED"]));
		},
	)
	.await?;
	if updated != 1 {
		return Err(Error::Conflict("worker lease lost".into()));
	}
	// Release the lease row before taking the Run's inbox head leaf lock
	// (task_executions -> run_leases -> run_inbox_heads). Senders take the inbox
	// head before they read whether the Run still takes input, so once this
	// commits they see it closing.
	RunLease::clear(&mut **tx, run).await?;
	RunInbox::lock_ordered(&mut **tx, run).await?;
	Ok(())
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
		.and_where(crate::apps::workspaces::models::child_flags::script_made().not())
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

/// The Card Writer for `card`: fairly drains its queues within `TURN_REQUESTS`
/// and `TURN_TIME`, rotating the starting kind across turns and bounding
/// attempts and successes per kind (ADR 0222, ADR 0233 §3). Returns the Threads
/// whose Tasks ended, for the caller to dispatch their next work.
#[cfg(test)]
pub(crate) async fn drain(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	scope: &TenancyScope,
	card: Uuid,
) -> Vec<Uuid> {
	run_turn(outside, store, None, scope, card, TURN_TIME)
		.await
		.unwrap_or_default()
}

/// Full Card Writer turn across all four queue kinds.
pub(crate) async fn drain_all(
	outside: &mut aidash_application::OutsideTx,
	federation: &crate::federation::Federation,
	scope: &TenancyScope,
	card: Uuid,
) -> Result<Vec<Uuid>> {
	run_turn(
		outside,
		&federation.store,
		Some(federation),
		scope,
		card,
		TURN_TIME,
	)
	.await
}

#[cfg(test)]
pub(crate) async fn drain_all_starting_at_settle(
	outside: &mut aidash_application::OutsideTx,
	federation: &crate::federation::Federation,
	scope: &TenancyScope,
	card: Uuid,
) -> Result<Vec<Uuid>> {
	run_turn_with_start(
		outside,
		&federation.store,
		Some(federation),
		scope,
		card,
		TURN_TIME,
		QueueKind::Settle.index(),
	)
	.await
}

/// Once only backed-off kinds are left, a turn waits for them within its time.
/// A sweep's turn ends there instead: the sweep comes back to the Card, and
/// until then other Cards do not wait behind it.
async fn run_turn(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	federation: Option<&crate::federation::Federation>,
	scope: &TenancyScope,
	card: Uuid,
	turn_time: Duration,
) -> Result<Vec<Uuid>> {
	run_turn_with_start(
		outside,
		store,
		federation,
		scope,
		card,
		turn_time,
		take_start_kind(),
	)
	.await
}

async fn run_turn_with_start(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	federation: Option<&crate::federation::Federation>,
	scope: &TenancyScope,
	card: Uuid,
	turn_time: Duration,
	start_kind: usize,
) -> Result<Vec<Uuid>> {
	let started = Instant::now();
	let mut scheduler = TurnScheduler::new(start_kind, started, federation.is_some());
	scheduler.turn_time = turn_time;
	let mut threads = Vec::new();
	let mut last_transition: Option<&'static str> = None;
	let mut notices_due = true;
	let mut awaiting_slot = SetAside::resume(card, QueueKind::Judge);
	let mut undeliverable = SetAside::resume(card, QueueKind::Intervention);
	loop {
		outside
			.require_disposed("Card Writer turn")
			.map_err(crate::database::limits::refused_after_unconfirmed)?;
		let now = Instant::now();
		let kind = match scheduler.pick_next(now) {
			NextAction::Run(kind) => kind,
			NextAction::SleepUntil(_) if crate::database::sweep::active() => break,
			NextAction::SleepUntil(at) => {
				tokio::time::sleep(at.saturating_duration_since(now)).await;
				continue;
			}
			NextAction::Done => break,
		};
		match kind {
			QueueKind::Settle => {
				let mut selected = None;
				let result = Box::pin(
					crate::apps::execution::models::subnode_journal::batch::transaction_with!(
						outside,
						&store.pool,
						scope,
						async |tx| step(store, tx, card, &mut selected).await,
					),
				)
				.await;
				crate::database::sweep::record("settle_card", card, &result);
				match result {
					Ok(Step::Idle) => {
						outside
							.require_disposed("Card Writer settle")
							.map_err(crate::database::limits::refused_after_unconfirmed)?;
						scheduler.record_idle(kind);
						clear_slow_waiting(card, kind);
					}
					Ok(Step::Done(thread, ended)) => {
						outside
							.require_disposed("Card Writer settle")
							.map_err(crate::database::limits::refused_after_unconfirmed)?;
						if let Some(ended) = ended {
							after_end(store, *ended);
						}
						threads.push(thread);
						scheduler.record_success(kind);
						clear_slow_waiting(card, kind);
						last_transition = Some("settle");
					}
					Err(error) => {
						if !outside.is_usable() {
							return Err(error);
						}
						let transient = retryable(&error);
						match selected {
							Some(attempt) => {
								match failed(
									outside, store, scope, card, attempt, &error, transient,
								)
								.await
								{
									Ok(true) => {
										if let Err(error) =
											Box::pin(give_up(outside, store, scope, card, attempt))
												.await
										{
											if !outside.is_usable() {
												return Err(error);
											}
											tracing::warn!(%card, %error, "ending a Run whose Card would not settle failed");
										}
									}
									Ok(false) => {}
									Err(record) => {
										if !outside.is_usable() {
											return Err(record);
										}
										tracing::warn!(%card, error = %record, "recording a Settle failure failed");
									}
								}
								outside
									.require_disposed("Card Writer settle failure")
									.map_err(crate::database::limits::refused_after_unconfirmed)?;
							}
							None if !transient => {
								tracing::warn!(%card, %error, "could not select a Settle Request");
								scheduler.record_idle(kind);
								continue;
							}
							None => {}
						}
						let fail_now = Instant::now();
						if let Some(elapsed) = record_slow_waiting(card, kind, fail_now) {
							tracing::warn!(
								%card,
								queue = kind.as_str(),
								waited_seconds = elapsed.as_secs(),
								%error,
								"a Settle Request has waited over a minute"
							);
						}
						let wait = jittered(scheduler.backoff_for(kind));
						scheduler.record_failure(kind, fail_now, wait);
					}
				}
			}
			QueueKind::Effect => {
				let (result, attempted) = Box::pin(try_effect(outside, store, scope, card)).await;
				crate::database::sweep::record("settle_card_effect", card, &result);
				match result {
					Ok(false) => {
						outside
							.require_disposed("Card Writer effect")
							.map_err(crate::database::limits::refused_after_unconfirmed)?;
						scheduler.record_idle(kind);
						clear_slow_waiting(card, kind);
					}
					Ok(true) => {
						outside
							.require_disposed("Card Writer effect")
							.map_err(crate::database::limits::refused_after_unconfirmed)?;
						scheduler.record_success(kind);
						clear_slow_waiting(card, kind);
						last_transition = Some("stop_effect");
					}
					Err(error) => {
						if !outside.is_usable() {
							return Err(error);
						}
						let transient = retryable(&error);
						if let Some(effect_id) = attempted {
							if let Err(record) = effect_failed(
								outside, store, scope, card, effect_id, &error, transient,
							)
							.await
							{
								if !outside.is_usable() {
									return Err(record);
								}
								tracing::warn!(%card, %effect_id, error = %record, "recording a stop effect failure failed");
							}
							outside
								.require_disposed("Card Writer effect failure")
								.map_err(crate::database::limits::refused_after_unconfirmed)?;
						}
						if !transient {
							tracing::warn!(%card, ?attempted, %error, "a stop effect failed");
						}
						let fail_now = Instant::now();
						if let Some(elapsed) = record_slow_waiting(card, kind, fail_now) {
							tracing::warn!(
								%card,
								queue = kind.as_str(),
								waited_seconds = elapsed.as_secs(),
								%error,
								"a stop effect has waited over a minute"
							);
						}
						let wait = jittered(scheduler.backoff_for(kind));
						scheduler.record_failure(kind, fail_now, wait);
					}
				}
			}
			QueueKind::Intervention if notices_due => {
				match Box::pin(interventions::turn(outside, store, scope, card)).await {
					outcome @ (Ok(_) | Err(Error::TenantDeleted)) => {
						outside
							.require_disposed("Card Writer intervention notices")
							.map_err(crate::database::limits::refused_after_unconfirmed)?;
						if matches!(outcome, Ok(true)) {
							last_transition = Some("intervention");
						}
						notices_due = false;
						scheduler.record_success(kind);
					}
					Err(error) if !outside.is_usable() => return Err(error),
					Err(error)
						if retryable(&error) && scheduler.backoff_for(kind) < MAX_BACKOFF =>
					{
						let wait = jittered(scheduler.backoff_for(kind));
						scheduler.record_failure(kind, Instant::now(), wait);
					}
					Err(error) => {
						tracing::warn!(%card, %error, "Intervention delivery deferred to sweep");
						notices_due = false;
						scheduler.record_deferral(kind);
					}
				}
			}
			QueueKind::Intervention => {
				let Some(fed) = federation else {
					scheduler.record_idle(kind);
					continue;
				};
				use crate::authorization::execution::conductor::work_queues::judge::{
					InterventionRoute, route_paid_judge_failure_to_intervention,
				};
				let request =
					match next_judge_intervention(outside, store, scope, card, &undeliverable.ids)
						.await
					{
						Ok(Some(request)) => request,
						Ok(None) => {
							let waiting = !undeliverable.ids.is_empty();
							if !undeliverable.reached_end() {
								scheduler.record_idle(kind);
								if !waiting {
									clear_slow_waiting(card, kind);
								}
							}
							continue;
						}
						Err(error) if !outside.is_usable() => return Err(error),
						Err(error) => {
							tracing::warn!(%card, %error, "finding an undelivered Intervention failed");
							let wait = jittered(scheduler.backoff_for(kind));
							scheduler.record_failure(kind, Instant::now(), wait);
							continue;
						}
					};
				let routed = Box::pin(route_paid_judge_failure_to_intervention(
					outside, fed, scope, card, request,
				))
				.await;
				let error = match routed {
					Ok(InterventionRoute::Unreceived) => {
						outside
							.require_disposed("Card Writer intervention")
							.map_err(crate::database::limits::refused_after_unconfirmed)?;
						None
					}
					Ok(_) => {
						outside
							.require_disposed("Card Writer intervention")
							.map_err(crate::database::limits::refused_after_unconfirmed)?;
						scheduler.record_success(kind);
						last_transition = Some("intervention");
						continue;
					}
					Err(error) if !outside.is_usable() => return Err(error),
					Err(error) => Some(error),
				};
				// One undeliverable notice must not hold back the others.
				undeliverable.waits(request);
				scheduler.record_deferral(kind);
				if let Some(error) = &error {
					tracing::warn!(%card, %request, %error, "delivering an Intervention failed");
				}
				if let Some(elapsed) = record_slow_waiting(card, kind, Instant::now()) {
					tracing::warn!(
						%card,
						%request,
						queue = kind.as_str(),
						waited_seconds = elapsed.as_secs(),
						"an Intervention has waited over a minute for a Conductor"
					);
				}
			}
			QueueKind::Judge => {
				let Some(fed) = federation else {
					scheduler.record_idle(kind);
					continue;
				};
				use crate::authorization::execution::conductor::work_queues::judge::{
					JudgeStepOutcome, apply_next_card_judge_request,
				};
				match Box::pin(apply_next_card_judge_request(
					outside,
					fed,
					scope,
					card,
					&awaiting_slot.ids,
				))
				.await
				{
					Ok(JudgeStepOutcome::Idle) => {
						outside
							.require_disposed("Card Writer judge step")
							.map_err(crate::database::limits::refused_after_unconfirmed)?;
						let waiting = !awaiting_slot.ids.is_empty();
						if !awaiting_slot.reached_end() {
							scheduler.record_idle(kind);
							if !waiting {
								clear_slow_waiting(card, kind);
							}
						}
					}
					Ok(JudgeStepOutcome::Applied { thread }) => {
						outside
							.require_disposed("Card Writer judge step")
							.map_err(crate::database::limits::refused_after_unconfirmed)?;
						if let Some(thread) = thread {
							threads.push(thread);
						}
						scheduler.record_success(kind);
						if awaiting_slot.ids.is_empty() {
							clear_slow_waiting(card, kind);
						}
						// The applied judgment may have freed a queue slot.
						awaiting_slot.restart();
						last_transition = Some("judge");
					}
					Ok(JudgeStepOutcome::Deferred { request_id }) => {
						outside
							.require_disposed("Card Writer judge step")
							.map_err(crate::database::limits::refused_after_unconfirmed)?;
						awaiting_slot.waits(request_id);
						scheduler.record_deferral(kind);
						if let Some(elapsed) = record_slow_waiting(card, kind, Instant::now()) {
							tracing::warn!(
								%card,
								queue = kind.as_str(),
								waited_seconds = elapsed.as_secs(),
								"a judge request has waited over a minute"
							);
						}
					}
					Ok(JudgeStepOutcome::Failed {
						request_id,
						delivery,
						is_paid,
						error,
					}) => {
						if !outside.is_usable() {
							return Err(error);
						}
						// It is tried again after the requests behind it, so it
						// keeps neither them nor the ones before it from their turn.
						awaiting_slot.failed(request_id);
						if !outside.is_usable() {
							break;
						}
						let transient = retryable(&error);
						match judge_failed_with(
							store, outside, scope, request_id, delivery, &error, transient,
						)
						.await
						{
							Ok(true) => scheduler.wake(QueueKind::Intervention),
							Ok(false) => {}
							Err(record) => {
								if !outside.is_usable() {
									return Err(record);
								}
								tracing::warn!(
									%card,
									%request_id,
									error = %record,
									"recording a judge request failure failed"
								);
							}
						}
						outside
							.require_disposed("Card Writer judge failure")
							.map_err(crate::database::limits::refused_after_unconfirmed)?;
						if !transient {
							tracing::warn!(%card, %request_id, is_paid, %error, "a judge request failed");
						}
						let fail_now = Instant::now();
						if let Some(elapsed) = record_slow_waiting(card, kind, fail_now) {
							tracing::warn!(
								%card,
								queue = kind.as_str(),
								waited_seconds = elapsed.as_secs(),
								%error,
								"a judge request has waited over a minute"
							);
						}
						let wait = jittered(scheduler.backoff_for(kind));
						scheduler.record_failure(kind, fail_now, wait);
					}
					Err(error) => {
						if !outside.is_usable() {
							return Err(error);
						}
						let fail_now = Instant::now();
						if let Some(elapsed) = record_slow_waiting(card, kind, fail_now) {
							tracing::warn!(
								%card,
								queue = kind.as_str(),
								waited_seconds = elapsed.as_secs(),
								%error,
								"a judge request turn has failed for over a minute"
							);
						}
						let wait = jittered(scheduler.backoff_for(kind));
						scheduler.record_failure(kind, fail_now, wait);
					}
				}
			}
		}
	}
	outside
		.require_disposed("Card Writer turn")
		.map_err(crate::database::limits::refused_after_unconfirmed)?;
	awaiting_slot.keep();
	undeliverable.keep();
	if let Some(trigger) = last_transition {
		check_wait_graph(outside, store, scope, card, trigger).await?;
	}
	Ok(threads)
}

/// Evaluate the non-cyclic `WaitGraph` on significant Card Writer transitions
/// using a fresh non-locking MVCC transaction (ADR 0227 §5).
async fn check_wait_graph(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	scope: &TenancyScope,
	card: Uuid,
	trigger: &str,
) -> Result<()> {
	use crate::apps::execution::models::subnode_journal::batch;
	use crate::authorization::execution::conductor::work_queues::deadlock::detect_card_unowned_waits;
	let result = batch::transaction_with!(outside, &store.pool, scope, async |tx| {
		detect_card_unowned_waits(&mut **tx, card, trigger).await
	},)
	.await;
	outside
		.require_disposed("Card Writer wait graph")
		.map_err(crate::database::limits::refused_after_unconfirmed)?;
	if let Err(error) = result
		&& !matches!(error, Error::TenantDeleted)
	{
		tracing::debug!(%card, trigger, %error, "Card Writer wait-graph check skipped");
	}
	Ok(())
}

/// The oldest failed paid judge request of `card` whose Intervention no
/// Conductor has received, other than those in `skipped`.
async fn next_judge_intervention(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	scope: &TenancyScope,
	card: Uuid,
	skipped: &BTreeSet<Uuid>,
) -> Result<Option<Uuid>> {
	let mut query = Query::select();
	query
		.column(Alias::new("id"))
		.from(Alias::new("card_judge_requests"))
		.and_where(Expr::col("card_id").eq(Expr::value(card)))
		.and_where(
			Expr::col("is_paid")
				.eq(Expr::value(true))
				.or(Expr::col("delivery").gte(Expr::value(3_i64)))
				.or(Expr::cust(
					"CURRENT_TIMESTAMP >= created_at + INTERVAL '15 minutes'",
				)),
		)
		.and_where(Expr::col("failed_at").is_not_null())
		.and_where(Expr::col("intervention_routed_at").is_null())
		.order_by(Alias::new("failed_at"), Order::Asc)
		.order_by(Alias::new("id"), Order::Asc)
		.limit(1);
	if !skipped.is_empty() {
		query.and_where(Expr::col("id").is_not_in(skipped.iter().map(|id| Expr::value(*id))));
	}
	let sql = query.to_string(PostgresQueryBuilder);
	store
		.pool
		.scoped_with(outside, scope, async |tx| {
			native::query_scalar(&sql).scalar_optional(&mut **tx).await
		})
		.await
}

/// Counts a failed try of one `delivery` of a `card_judge_requests` row without
/// ever deleting it. A later delivery of the row is another judgment and keeps
/// its own count. Returns `true` when non-transient failures reached
/// `GIVE_UP_AFTER` and set `failed_at`.
#[cfg(test)]
pub(crate) async fn judge_failed(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	scope: &TenancyScope,
	request_id: Uuid,
	delivery: i64,
	error: &Error,
	transient: bool,
) -> Result<bool> {
	judge_failed_with(
		store, outside, scope, request_id, delivery, error, transient,
	)
	.await
}

async fn judge_failed_with(
	store: &Store,
	outside: &mut aidash_application::OutsideTx,
	scope: &TenancyScope,
	request_id: Uuid,
	delivery: i64,
	error: &Error,
	transient: bool,
) -> Result<bool> {
	store
		.pool
		.scoped_with(outside, scope, async |tx| {
			judge_failed_in(tx, request_id, delivery, error, transient).await
		})
		.await
}

async fn judge_failed_in(
	tx: &mut native::Transaction,
	request_id: Uuid,
	delivery: i64,
	error: &Error,
	transient: bool,
) -> Result<bool> {
	let text: String = error.to_string().chars().take(512).collect();
	let counter = if transient { "attempts" } else { "failures" };
	lock_order::execute_update_for(
		tx.as_mut(),
		LockResource::CardJudgeRequests,
		vec![LockKey::Uuid(request_id)],
		false,
		|update| {
			update
				.value_expr(Alias::new(counter), Expr::cust(format!("{counter} + 1")))
				.value(Alias::new("last_error"), text)
				.and_where(Expr::col("id").eq(Expr::value(request_id)))
				.and_where(Expr::col("delivery").eq(Expr::value(delivery)))
				.and_where(Expr::col("applied_at").is_null())
				.and_where(Expr::col("failed_at").is_null());
			let condition = if transient {
				"CASE WHEN attempts + 1 >= 20 OR CURRENT_TIMESTAMP >= created_at + INTERVAL '15 minutes' THEN CURRENT_TIMESTAMP END".to_owned()
			} else {
				format!(
					"CASE WHEN failures + 1 >= {GIVE_UP_AFTER} OR CURRENT_TIMESTAMP >= created_at + INTERVAL '15 minutes' THEN CURRENT_TIMESTAMP END"
				)
			};
			update.value_expr(Alias::new("failed_at"), Expr::cust(condition));
		},
	)
	.await?;
	let gave_up: Option<bool> = native::query_scalar(
		&Query::select()
			.expr_as(Expr::col("failed_at").is_not_null(), Alias::new("gave_up"))
			.from(Alias::new("card_judge_requests"))
			.and_where(Expr::col("id").eq(Expr::value(request_id)))
			.and_where(Expr::col("delivery").eq(Expr::value(delivery)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **tx)
	.await?;
	Ok(gave_up.unwrap_or(false))
}

/// Applies the oldest queued effect in its own transaction. Also returns which
/// effect it tried, so that a failure is counted on that one.
async fn try_effect(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	scope: &TenancyScope,
	card: Uuid,
) -> (Result<bool>, Option<Uuid>) {
	let mut attempted = None;
	let result = crate::apps::execution::models::subnode_journal::batch::transaction_with!(
		outside,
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

/// The oldest queued effect of `card`, applied under the Card's head lock.
/// Discovers the candidate unlocked, applies business effects in canonical
/// order (threads -> tasks -> task_executions -> subnodes), then locks and
/// re-verifies the request row (ADR 0227 I-3 / ADR 0256). `attempted` names the
/// effect before it is decoded or applied.
async fn effect_step(
	store: &Store,
	tx: &mut native::Transaction,
	card: Uuid,
	attempted: &mut Option<Uuid>,
) -> Result<bool> {
	CardHead::lock_ordered(&mut **tx, card).await?;
	let discovered = native::query(
		&oldest_effect(card)
			.columns([Alias::new("id"), Alias::new("effect")])
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut **tx)
	.await?;
	let Some(discovered) = discovered else {
		return Ok(false);
	};
	let id: Uuid = discovered.try_get("id")?;
	*attempted = Some(id);
	let raw_effect: serde_json::Value = discovered.try_get("effect")?;
	let cancelled_parent = raw_effect.get("parent_cancel");
	let parent = cancelled_parent.is_some();
	let effect: aidash_domain::topology::journal::Effect =
		serde_json::from_value(cancelled_parent.unwrap_or(&raw_effect).clone())?;
	tx.savepoint("card_effect_apply").await?;
	crate::authorization::execution::conductor::journal::effects::apply_stop(
		&mut **tx,
		store,
		std::slice::from_ref(&effect),
		parent,
	)
	.await?;
	let mut lock_query = Query::select();
	lock_query
		.columns([
			Alias::new("id"),
			Alias::new("card_id"),
			Alias::new("effect"),
		])
		.from(Alias::new("card_effects"))
		.and_where(Expr::col("id").eq(Expr::value(id)))
		.and_where(Expr::col("card_id").eq(Expr::value(card)))
		.and_where(Expr::col("failed_at").is_null());
	let locked = lock_order::query_optional(
		tx.as_mut(),
		LockResource::CardEffects,
		vec![LockKey::Uuid(id)],
		LockMode::Update,
		Some(NonBlocking::SkipLocked),
		lock_query,
		None,
	)
	.await?;
	let Some(locked) = locked else {
		tx.rollback_to_savepoint("card_effect_apply").await?;
		tx.release_savepoint("card_effect_apply").await?;
		let remaining = native::query(
			&oldest_effect(card)
				.column(Alias::new("id"))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_optional(&mut **tx)
		.await?;
		return if remaining.is_some() {
			Err(Error::RunLockContended)
		} else {
			Ok(false)
		};
	};
	let confirmed_effect: serde_json::Value = locked.try_get("effect")?;
	if confirmed_effect != raw_effect {
		tx.rollback_to_savepoint("card_effect_apply").await?;
		tx.release_savepoint("card_effect_apply").await?;
		return Err(Error::RunLockContended);
	}
	forget_effect(&mut **tx, id).await?;
	tx.release_savepoint("card_effect_apply").await?;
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
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	scope: &TenancyScope,
	card: Uuid,
	effect_id: Uuid,
	error: &Error,
	transient: bool,
) -> Result<()> {
	store
		.pool
		.scoped_with(outside, scope, async |tx| {
			effect_failed_in(tx, card, effect_id, error, transient).await
		})
		.await
}

async fn effect_failed_in(
	tx: &mut native::Transaction,
	card: Uuid,
	effect_id: Uuid,
	error: &Error,
	transient: bool,
) -> Result<()> {
	let text = truncate_error(&error.to_string());
	let counter = if transient { "attempts" } else { "failures" };
	// A deleted Card has no head to lock, but its effect is still tried, so its
	// failure still counts. The update locks the row itself.
	CardHead::lock_ordered(&mut **tx, card).await?;
	let previously_open: bool = native::query_scalar(
		&Query::select()
			.expr(Expr::col("id").is_not_null())
			.from(Alias::new("card_effects"))
			.and_where(Expr::col("id").eq(Expr::value(effect_id)))
			.and_where(Expr::col("card_id").eq(Expr::value(card)))
			.and_where(Expr::col("failed_at").is_null())
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **tx)
	.await?
	.unwrap_or(false);
	lock_order::execute_update_for(
		tx.as_mut(),
		LockResource::CardEffects,
		vec![LockKey::Uuid(effect_id)],
		false,
		|update| {
			update
				.value_expr(Alias::new(counter), Expr::cust(format!("{counter} + 1")))
				.value(Alias::new("last_error"), text.clone())
				.and_where(Expr::col("id").eq(Expr::value(effect_id)))
				.and_where(Expr::col("card_id").eq(Expr::value(card)))
				.and_where(Expr::col("failed_at").is_null());
			let condition = if transient {
				"CASE WHEN attempts + 1 >= 20 OR CURRENT_TIMESTAMP >= created_at + INTERVAL '15 minutes' THEN CURRENT_TIMESTAMP END".to_owned()
			} else {
				format!(
					"CASE WHEN failures + 1 >= {GIVE_UP_AFTER} OR CURRENT_TIMESTAMP >= created_at + INTERVAL '15 minutes' THEN CURRENT_TIMESTAMP END"
				)
			};
			update.value_expr(Alias::new("failed_at"), Expr::cust(condition));
		},
	)
	.await?;
	if !previously_open {
		return Ok(());
	}
	let row = native::query(
		&Query::select()
			.columns([
				Alias::new("effect"),
				Alias::new("attempts"),
				Alias::new("failures"),
			])
			.expr_as(Expr::col("failed_at").is_not_null(), Alias::new("gave_up"))
			.from(Alias::new("card_effects"))
			.and_where(Expr::col("id").eq(Expr::value(effect_id)))
			.and_where(Expr::col("card_id").eq(Expr::value(card)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut **tx)
	.await?;
	let Some(row) = row else {
		return Ok(());
	};
	let gave_up: bool = row.try_get("gave_up")?;
	if !gave_up {
		return Ok(());
	}
	let raw_effect: serde_json::Value = row.try_get("effect")?;
	let attempts: i32 = row.try_get("attempts")?;
	let failures: i32 = row.try_get("failures")?;
	record_exhausted_effect_obligation_in(
		tx,
		card,
		effect_id,
		&raw_effect,
		attempts,
		failures,
		&text,
	)
	.await
}

/// Persist an actionable Intervention on every open Run targeted by an exhausted
/// `card_effects` row so a stop obligation that hits its retry ceiling or
/// 15-minute deadline is never silently abandoned. Runs strictly after locking
/// `CardEffects` (1810) and only touches `run_interventions` /
/// `CardInterventionRequests` (1820) to preserve ADR 0256 lock ordering.
async fn record_exhausted_effect_obligation_in(
	tx: &mut native::Transaction,
	card: Uuid,
	effect_id: Uuid,
	raw_effect: &serde_json::Value,
	attempts: i32,
	failures: i32,
	last_error: &str,
) -> Result<()> {
	use aidash_domain::intervention::{Kind as InterventionKind, Recovery};
	use aidash_domain::topology::journal::Effect;

	let inner = raw_effect.get("parent_cancel").unwrap_or(raw_effect);
	let effect: Effect = match serde_json::from_value(inner.clone()) {
		Ok(effect) => effect,
		Err(err) => {
			tracing::warn!(%card, %effect_id, error = %err, "exhausted stop effect could not be decoded for intervention");
			return Ok(());
		}
	};
	let runs = match effect {
		Effect::CancelRun { run } => vec![run],
		Effect::CancelItemTask { task }
		| Effect::FailItemTask { task }
		| Effect::CancelParticipantTask { task }
		| Effect::RequestNodeStop { task } => {
			// orm-query-exception: executes on `native::Transaction` for open Run IDs during stop-effect exhaustion
			native::query_scalar(
				&Query::select()
					.column(Alias::new("id"))
					.from(Alias::new("task_executions"))
					.and_where(Expr::col("task_id").eq(Expr::value(task)))
					.and_where(Expr::col("phase").is_not_in(["COMPLETED", "FAILED", "CANCELLED"]))
					.to_string(PostgresQueryBuilder),
			)
			.scalar_all(&mut **tx)
			.await?
		}
	};
	if runs.is_empty() {
		tracing::warn!(
			%card,
			%effect_id,
			?effect,
			attempts,
			failures,
			last_error,
			"exhausted stop effect has no local open Run to attach an Intervention"
		);
		return Ok(());
	}
	let detail = format!(
		"Deferred stop effect {effect_id} ({effect:?}) exhausted after {attempts} transient attempts / {failures} failures: {last_error}"
	);
	for run in runs {
		super::interventions::transition(
			&mut **tx,
			run,
			Recovery::NeedsDecision(InterventionKind::OutageExhausted),
			&detail,
		)
		.await?
		.defer_to_sweep();
	}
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

fn jitter_ms(spread: u64) -> u64 {
	if spread == 0 {
		0
	} else {
		u64::from(Uuid::new_v4().as_u128() as u32) % spread
	}
}

fn jittered(base: Duration) -> Duration {
	let offset = Duration::from_millis(jitter_ms((base.as_millis() as u64) / 2));
	if base == MAX_BACKOFF {
		base - offset
	} else {
		base + offset
	}
}

fn decode_settle_request(row: &native::Row) -> Result<SettleRequest> {
	Ok(SettleRequest {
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
	})
}

/// Unlocked discovery of the oldest request of `card` under `card_heads`.
async fn discover_next(tx: &mut native::Transaction, card: Uuid) -> Result<Option<SettleRequest>> {
	let row = native::query(
		&Query::select()
			.expr(Expr::col(reinhardt::query::ColumnRef::Asterisk))
			.from(Alias::new("settle_requests"))
			.and_where(Expr::col("card_id").eq(Expr::value(card)))
			.and_where(Expr::col("failed_at").is_null())
			.order_by(Alias::new("created_at"), Order::Asc)
			.order_by(Alias::new("run_id"), Order::Asc)
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut **tx)
	.await?;
	row.as_ref().map(decode_settle_request).transpose()
}

/// Locks and re-verifies a previously discovered `settle_requests` row after
/// business rows have been locked in canonical order (ADR 0227 I-3).
async fn lock_and_verify_request(
	tx: &mut native::Transaction,
	card: Uuid,
	discovered: &SettleRequest,
) -> Result<Option<SettleRequest>> {
	let mut query = Query::select();
	query
		.expr(Expr::col(reinhardt::query::ColumnRef::Asterisk))
		.from(Alias::new("settle_requests"))
		.and_where(Expr::col("run_id").eq(Expr::value(discovered.run_id)))
		.and_where(Expr::col("card_id").eq(Expr::value(card)))
		.and_where(Expr::col("failed_at").is_null());
	let row = lock_order::query_optional(
		tx.as_mut(),
		LockResource::SettleRequests,
		vec![LockKey::Uuid(discovered.run_id)],
		LockMode::Update,
		Some(NonBlocking::SkipLocked),
		query,
		None,
	)
	.await?;
	let Some(row) = row else {
		return Ok(None);
	};
	let confirmed = decode_settle_request(&row)?;
	if confirmed.request_id != discovered.request_id
		|| confirmed.task_id != discovered.task_id
		|| confirmed.owner != discovered.owner
		|| confirmed.completion_key != discovered.completion_key
		|| confirmed.control_revision != discovered.control_revision
		|| confirmed.tracked != discovered.tracked
	{
		return Err(Error::RunLockContended);
	}
	Ok(Some(confirmed))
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
	let phase = transition.slot.state.phase().as_str();
	let pending =
		aidash_domain::run_state::encode(&transition.slot.state, &transition.slot.recovery)?;
	let causes = serde_json::to_value(&transition.slot.causes)?;
	let updated = lock_order::execute_update_for_mode(
		&mut **tx,
		LockResource::TaskExecutions,
		vec![LockKey::Uuid(run)],
		LockMode::NoKeyUpdate,
		false,
		|update| {
			update
				.value(Alias::new("phase"), phase)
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
				));
		},
	)
	.await?;
	if updated != 1 {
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

/// What became of a discovered Settle Request once its rows were locked.
enum Claim {
	/// Another writer finished or gave up on it.
	Gone,
	/// Its authority ended, so the Run went back to the ordinary path. Holds
	/// the Task's Thread.
	Withdrawn(Uuid),
	Ready(Box<SettleRequest>, SettleRequestSlot, Uuid),
}

/// Locks the business rows of `discovered` in canonical order (threads -> tasks
/// -> task_executions -> subnodes), then the request itself, and checks that the
/// authority of the completion still stands (ADR 0227 I-3, ADR 0256). When it
/// does not, the request is dropped, and a Run still in its Settle Wait goes
/// back to a worker. Handing a Run back needs no writable Subnode, so only a
/// caller that `settles` asks for one.
async fn claim(
	tx: &mut native::Transaction,
	card: Uuid,
	discovered: &SettleRequest,
	settles: bool,
) -> Result<Claim> {
	// complete_in shares the Card's Thread row. A participant works in another
	// Thread, so take the Card's here, before the Task and the request.
	crate::authorization::execution::conductor::settlement::lock_card(tx, discovered.task_id)
		.await?;
	let task = super::store::finalization::task(&mut **tx, discovered.task_id).await?;
	let (control_str, revision, phase_str, pending, causes_json, waiting): (
		String,
		i64,
		String,
		serde_json::Value,
		serde_json::Value,
		bool,
	) = {
		let mut run_query = Query::select();
		run_query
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
					vec![Expr::value(discovered.request_id.to_string()).into()],
				),
				Alias::new("waiting"),
			)
			.from(Alias::new("task_executions"))
			.and_where(Expr::col("id").eq(Expr::value(discovered.run_id)));
		let row = lock_order::query_one(
			tx.as_mut(),
			LockResource::TaskExecutions,
			vec![LockKey::Uuid(discovered.run_id)],
			LockMode::NoKeyUpdate,
			None,
			run_query,
		)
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
	if settles {
		// Pre-lock the Thread's Subnode row (1730) before settle_requests (1800)
		// so complete_in's require_writable check never runs after 1800.
		super::subnodes::require_writable(&mut **tx, task.thread_id).await?;
	}
	let Some(request) = lock_and_verify_request(tx, card, discovered).await? else {
		return Ok(Claim::Gone);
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
	let settle_slot = SettleRequestSlot::new(
		request.run_id,
		request.request_id,
		request.card_id,
		request.control_revision,
	)
	.with_history(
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
			return Ok(Claim::Withdrawn(task.thread_id));
		}
		SettleRequestEffect::HandBackToWorker { request_id, .. } => {
			// The authority the completion was made under changed while it
			// waited. Restore the pre-settle ResumeState so a worker finishes
			// the Run under the authority it has now.
			forget(tx, request.run_id).await?;
			hand_back(tx, request.run_id, request_id).await?;
			return Ok(Claim::Withdrawn(task.thread_id));
		}
		SettleRequestEffect::ApplyCompletion => {}
		other => {
			return Err(Error::Internal(format!(
				"unexpected settle begin effect: {other:?}"
			)));
		}
	}
	Ok(Claim::Ready(Box::new(request), begin.slot, task.thread_id))
}

async fn step(
	store: &Store,
	tx: &mut native::Transaction,
	card: Uuid,
	selected: &mut Option<Attempt>,
) -> Result<Step> {
	// One writer per Card; discover the oldest request unlocked under the head
	// lock. A deleted Card has no head: its requests still end, as a synchronous
	// completion without a Card would.
	*selected = None;
	CardHead::lock_ordered(&mut **tx, card).await?;
	let Some(discovered) = discover_next(tx, card).await? else {
		return Ok(Step::Idle);
	};
	*selected = Some(Attempt::from(&discovered));
	let (request, begin_slot, thread) = match claim(tx, card, &discovered, true).await? {
		Claim::Ready(request, begin_slot, thread) => (request, begin_slot, thread),
		Claim::Withdrawn(thread) => return Ok(Step::Done(thread, None)),
		Claim::Gone => {
			return if discover_next(tx, card).await?.is_some() {
				Err(Error::RunLockContended)
			} else {
				Ok(Step::Idle)
			};
		}
	};
	let mut run = RunInput::read_run(&mut **tx, request.run_id).await?;
	let before = run.clone();
	restore_final_turn(&mut run)?;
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
	let now = chrono::Utc::now();
	let transition = aidash_domain::run_state::machine::next(
		aidash_domain::run_state::RunSlot::from_run(&run),
		aidash_domain::run_state::RunEvent::CompleteSettle {
			request_id: request.request_id,
			failed,
			terminal_cause,
		},
		now,
	)?;
	let (saved, closed, wakes) = store
		.save_run_transition(tx, &run, RunFence::Settle(request.request_id), transition)
		.await?;
	let _ = settle_next(begin_slot, SettleRequestEvent::Succeeded, now)?;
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
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	scope: &TenancyScope,
	card: Uuid,
	attempt: Attempt,
	error: &Error,
	transient: bool,
) -> Result<bool> {
	store
		.pool
		.scoped_with(outside, scope, async |tx| {
			failed_in(tx, card, attempt, error, transient).await
		})
		.await
}

async fn failed_in(
	tx: &mut native::Transaction,
	card: Uuid,
	attempt: Attempt,
	error: &Error,
	transient: bool,
) -> Result<bool> {
	let text = truncate_error(&error.to_string());
	let counter = if transient { "attempts" } else { "failures" };
	CardHead::lock_ordered(&mut **tx, card).await?;
	let failures: Option<i32> = lock_order::scalar_optional(
		tx.as_mut(),
		LockResource::SettleRequests,
		vec![LockKey::Uuid(attempt.run)],
		LockMode::Update,
		None,
		Query::select()
			.column(Alias::new("failures"))
			.from(Alias::new("settle_requests"))
			.and_where(Expr::col("run_id").eq(Expr::value(attempt.run)))
			.and_where(Expr::col("card_id").eq(Expr::value(card)))
			.and_where(Expr::col("created_at").eq(Expr::value(attempt.created_at)))
			.and_where(Expr::col("failed_at").is_null())
			.to_owned(),
	)
	.await?;
	let Some(failures) = failures else {
		return Ok(false);
	};
	native::query(
		&Query::update()
			.table(Alias::new("settle_requests"))
			.value_expr(Alias::new(counter), Expr::cust(format!("{counter} + 1")))
			.value(Alias::new("last_error"), text)
			.and_where(Expr::col("run_id").eq(Expr::value(attempt.run)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut **tx)
	.await?;
	Ok(!transient && failures >= GIVE_UP_AFTER - 1)
}

/// After [`GIVE_UP_AFTER`] failures retrying cannot fix, the oldest request
/// stops blocking its Card: the Task fails and the Run ends as Settle
/// failed. When even that cannot be written, the Run goes back to a worker,
/// whose synchronous completion meets the error itself. Either way the
/// request stays, marked, for diagnosis, and its Run never defers again.
/// A failed statement spoils its transaction, so the fallback is a second one.
async fn give_up(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	scope: &TenancyScope,
	card: Uuid,
	attempt: Attempt,
) -> Result<()> {
	match abandon_request(outside, store, scope, card, attempt, true).await {
		Ok(ended) => {
			if let Some(ended) = ended {
				after_end(store, ended);
			}
			Ok(())
		}
		Err(error) if !outside.is_usable() => Err(error),
		Err(error) if retryable(&error) => Err(error),
		Err(error) => {
			tracing::warn!(%card, %error, "failing the Task of an unsettled Run failed; handing it back");
			abandon_request(outside, store, scope, card, attempt, false)
				.await
				.map(|_| ())
		}
	}
}

async fn abandon_request(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	scope: &TenancyScope,
	card: Uuid,
	attempt: Attempt,
	fail_task: bool,
) -> Result<Option<Ended>> {
	crate::apps::execution::models::subnode_journal::batch::transaction_with!(
		outside,
		&store.pool,
		scope,
		async |tx| abandon_request_in(store, tx, card, attempt, fail_task).await,
	)
	.await
}

async fn abandon_request_in(
	store: &Store,
	tx: &mut native::Transaction,
	card: Uuid,
	attempt: Attempt,
	fail_task: bool,
) -> Result<Option<Ended>> {
	CardHead::lock_ordered(&mut **tx, card).await?;
	let Some(discovered) = discover_next(tx, card).await? else {
		return Ok(None);
	};
	if Attempt::from(&discovered) != attempt || discovered.failures < GIVE_UP_AFTER {
		return Ok(None);
	}
	let Claim::Ready(request, _, _) = claim(tx, card, &discovered, fail_task).await? else {
		return Ok(None);
	};
	if request.failures < GIVE_UP_AFTER {
		return Ok(None);
	}
	let now = chrono::Utc::now();
	let slot = SettleRequestSlot::new(
		request.run_id,
		request.request_id,
		request.card_id,
		request.control_revision,
	)
	.with_history(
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
	let mut run = RunInput::read_run(&mut **tx, request.run_id).await?;
	let before = run.clone();
	restore_final_turn(&mut run)?;
	let mut completion: Completion = serde_json::from_value(request.completion.0.clone())?;
	completion.harness_failure = Some(reason.clone());
	completion.outcome_reason = Some(reason);
	completion.verdict = None;
	// The Task ends first and settles the attempt, so the cause has to
	// be on the Run before it.
	run.causes.terminal_cause = Some(TerminalCause::new(TerminalKind::SettleFailed));
	let cause = serde_json::json!({"terminal_cause": run.causes.terminal_cause});
	lock_order::execute_update_for_mode(
		tx.as_mut(),
		LockResource::TaskExecutions,
		vec![LockKey::Uuid(run.id)],
		LockMode::NoKeyUpdate,
		false,
		|update| {
			update
				.value_expr(
					Alias::new("causes"),
					Expr::cust_with_values("causes || ?::jsonb", [Expr::value(cause)]),
				)
				.and_where(Expr::col("id").eq(Expr::value(run.id)));
		},
	)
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
	let finalized = settle_next(giving_up.slot, SettleRequestEvent::FailTaskSucceeded, now)?;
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
	let (saved, closed, wakes) = store
		.save_run_transition(tx, &run, RunFence::Settle(request_id), transition)
		.await?;
	wakes.defer_to_sweep();
	Ok(Some(Ended {
		before,
		saved,
		closed,
	}))
}

/// The Tenant and thread of a Card a sweep visits.
type WaitingCard = (String, Uuid);

/// Merge and cap cross-Card sweep candidates strictly ordered by `(tenant, card_id)`
/// so cards past `limit` are visited fairly on subsequent turns instead of
/// starving behind an unordered `LIMIT` (ADR 0233 §3).
fn paginate_waiting_cards(
	candidates: BTreeSet<WaitingCard>,
	limit: usize,
) -> (Vec<WaitingCard>, Option<WaitingCard>) {
	let total = candidates.len();
	let page: Vec<WaitingCard> = candidates.into_iter().take(limit).collect();
	let next_cursor = if total > limit {
		page.last().cloned()
	} else {
		None
	};
	(page, next_cursor)
}

/// The undelivered or unsettled notices of `card_intervention_requests`, also
/// those delivered to a Run that is no longer the Card's Conductor.
fn undelivered_notices() -> reinhardt::query::SelectStatement {
	Query::select()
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
		.to_owned()
}

/// Cards with requests, stop effects, pending judge handoffs or undelivered
/// Interventions waiting, across Tenants.
#[cfg(debug_assertions)]
pub(crate) async fn waiting(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
) -> Result<Vec<(String, Uuid)>> {
	Ok(waiting_after(outside, store, None, WAITING_PAGE_LIMIT)
		.await?
		.0)
}

async fn waiting_after(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	cursor: Option<&(String, Uuid)>,
	limit: u64,
) -> Result<(Vec<(String, Uuid)>, Option<(String, Uuid)>)> {
	let scope = TenancyScope::Deployment(DeploymentScopeReason::SettleSweep);
	let mut tx = store.pool.begin_with(outside, &scope).await?;
	let mut cards = BTreeSet::new();
	let mut any_truncated = false;
	let mut failed_judges = Query::select();
	failed_judges
		.from(Alias::new("card_judge_requests"))
		.and_where(
			Expr::col("is_paid")
				.eq(Expr::value(true))
				.or(Expr::col("delivery").gte(Expr::value(3_i64)))
				.or(Expr::cust(
					"CURRENT_TIMESTAMP >= created_at + INTERVAL '15 minutes'",
				)),
		)
		.and_where(Expr::col("failed_at").is_not_null())
		.and_where(Expr::col("intervention_routed_at").is_null());
	let mut judges = Query::select();
	judges
		.from(Alias::new("card_judge_requests"))
		.and_where(Expr::col("failed_at").is_null())
		.and_where(Expr::col("applied_at").is_null());
	let pending = |table: &str| {
		Query::select()
			.from(Alias::new(table))
			.and_where(Expr::col("failed_at").is_null())
			.to_owned()
	};
	for mut query in [
		pending("settle_requests"),
		pending("card_effects"),
		undelivered_notices(),
		failed_judges,
		judges,
	] {
		query
			.distinct()
			.columns([Alias::new("tenant"), Alias::new("card_id")])
			.order_by(Alias::new("tenant"), Order::Asc)
			.order_by(Alias::new("card_id"), Order::Asc)
			.limit(limit.saturating_add(1));
		if let Some(after) = cursor {
			query.and_where(
				Expr::col(Alias::new("tenant"))
					.gt(Expr::value(after.0.clone()))
					.or(Expr::col(Alias::new("tenant"))
						.eq(Expr::value(after.0.clone()))
						.and(Expr::col(Alias::new("card_id")).gt(Expr::value(after.1)))),
			);
		}
		let rows = native::query(&query.to_string(PostgresQueryBuilder))
			.fetch_all(&mut **tx)
			.await?;
		if rows.len() as u64 > limit {
			any_truncated = true;
		}
		for row in rows {
			cards.insert((row.try_get("tenant")?, row.try_get("card_id")?));
		}
	}
	tx.commit().await?;
	let (page, mut next_cursor) = paginate_waiting_cards(cards, limit as usize);
	if next_cursor.is_none() && any_truncated {
		next_cursor = page.last().cloned();
	}
	Ok((page, next_cursor))
}

async fn deliver(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	scope: &TenancyScope,
	card: Uuid,
) {
	let mut backoff = FIRST_BACKOFF;
	loop {
		match interventions::turn(outside, store, scope, card).await {
			Ok(_) | Err(Error::TenantDeleted) => return,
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
		// A spawned task has no owner of its caller's to lend the root from.
		crate::database::run_owner(crate::database::run_root(async |outside| {
			deliver(outside, &store, &scope, card).await
		}))
		.await;
	});
}

/// Runs the Card Writer for `card` now, off the worker's request, and
/// dispatches the next work of the Threads whose Tasks it ended.
pub(crate) fn start(federation: crate::federation::Federation, scope: TenancyScope, card: Uuid) {
	let Some(turn) = Turn::take(card) else { return };
	tokio::spawn(async move {
		let _turn = turn;
		// A spawned task has no owner of its caller's to lend the root from.
		crate::database::run_owner(crate::database::run_root(async |outside| {
			settle_and_dispatch(outside, &federation, &scope, card).await;
		}))
		.await;
	});
}

async fn settle_and_dispatch(
	outside: &mut aidash_application::OutsideTx,
	federation: &crate::federation::Federation,
	scope: &TenancyScope,
	card: Uuid,
) {
	let mut threads = match drain_all(outside, federation, scope, card).await {
		Ok(threads) => threads,
		Err(error) => {
			tracing::warn!(
				%card,
				%error,
				"Card Writer turn stopped before dispatching next Work Queue batch"
			);
			return;
		}
	};
	if let Err(error) = outside.require_disposed("Card Writer dispatch") {
		tracing::warn!(
			%card,
			%error,
			"Card Writer owner unusable after turn; skipping Work Queue dispatch"
		);
		return;
	}
	threads.sort_unstable();
	threads.dedup();
	for thread in threads {
		if !outside.is_usable() {
			break;
		}
		if let Err(error) =
			crate::authorization::execution::conductor::work_queues::dispatch_pending_for_thread(
				outside, federation, scope, thread,
			)
			.await
		{
			tracing::warn!(%thread, %error, "failed to dispatch next Work Queue batch");
			if !outside.is_usable() {
				break;
			}
		}
	}
}

/// Settles requests no one is handling: those a restart left behind, or
/// whose writer gave up its turn, cycling fairly across Cards. A Card whose
/// requests keep failing gets its next try on a later sweep.
pub(crate) async fn sweep(
	federation: crate::federation::Federation,
	mut stopping: tokio::sync::watch::Receiver<bool>,
) -> Result<()> {
	loop {
		if *stopping.borrow() {
			return Ok(());
		}
		let cursor = SCHEDULER
			.lock()
			.unwrap_or_else(|poisoned| poisoned.into_inner())
			.card_cursor
			.clone();
		match crate::database::run_owner(crate::database::run_root(async |outside| {
			waiting_after(
				outside,
				&federation.store,
				cursor.as_ref(),
				WAITING_PAGE_LIMIT,
			)
			.await
		}))
		.await
		{
			Ok((cards, next_cursor)) => {
				SCHEDULER
					.lock()
					.unwrap_or_else(|poisoned| poisoned.into_inner())
					.card_cursor = next_cursor;
				for (tenant, card) in cards {
					match TenancyScope::tenant(&tenant) {
						Ok(scope) => {
							if let Some(_turn) = Turn::take(card) {
								crate::database::sweep::bounded(crate::database::run_owner(
									crate::database::run_root(async |outside| {
										// The turn is large, and this loop is spawned at startup.
										Box::pin(settle_and_dispatch(
											outside,
											&federation,
											&scope,
											card,
										))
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
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	scope: &TenancyScope,
	card: Uuid,
	turn_time: Duration,
) -> Vec<Uuid> {
	run_turn(outside, store, None, scope, card, turn_time)
		.await
		.unwrap_or_default()
}

#[cfg(test)]
pub(crate) async fn effect_step_for_test(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	scope: &TenancyScope,
	card: Uuid,
) -> (Result<bool>, Option<Uuid>) {
	try_effect(outside, store, scope, card).await
}

#[cfg(test)]
pub(crate) async fn effect_failed_for_test(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	scope: &TenancyScope,
	card: Uuid,
	effect_id: Uuid,
	error: &Error,
	transient: bool,
) -> Result<()> {
	effect_failed(outside, store, scope, card, effect_id, error, transient).await
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn scheduler_bounds_attempts_and_successes_per_kind_and_advances_past_backoff() {
		let start = Instant::now();
		let mut scheduler = TurnScheduler::new(QueueKind::Settle.index(), start, true);
		scheduler.record_idle(QueueKind::Intervention);

		// Settle fails and enters backoff; Effect and Judge keep advancing immediately.
		assert_eq!(
			scheduler.pick_next(start),
			NextAction::Run(QueueKind::Settle)
		);
		scheduler.record_failure(QueueKind::Settle, start, Duration::from_secs(1));
		assert_eq!(
			scheduler.pick_next(start),
			NextAction::Run(QueueKind::Effect)
		);
		scheduler.record_success(QueueKind::Effect);
		assert_eq!(
			scheduler.pick_next(start),
			NextAction::Run(QueueKind::Judge)
		);
		scheduler.record_success(QueueKind::Judge);

		// Settle is still backed off, so Effect and Judge stay eligible until their
		// per-kind success cap (16) is hit without starving or waiting on Settle.
		for _ in 1..PER_KIND_SUCCESS_CAP {
			assert_eq!(
				scheduler.pick_next(start),
				NextAction::Run(QueueKind::Effect)
			);
			scheduler.record_success(QueueKind::Effect);
			assert_eq!(
				scheduler.pick_next(start),
				NextAction::Run(QueueKind::Judge)
			);
			scheduler.record_success(QueueKind::Judge);
		}
		assert_eq!(
			scheduler.kinds[QueueKind::Effect.index()].successes,
			PER_KIND_SUCCESS_CAP
		);
		assert_eq!(
			scheduler.kinds[QueueKind::Judge.index()].successes,
			PER_KIND_SUCCESS_CAP
		);
		// Only backed-off Settle remains eligible, so the scheduler sleeps until its due time.
		assert_eq!(
			scheduler.pick_next(start),
			NextAction::SleepUntil(start + Duration::from_secs(1))
		);

		// Exhaust Settle's attempt cap (16) with failures; turn ends cleanly.
		let mut now = start + Duration::from_secs(1);
		for _ in 1..PER_KIND_ATTEMPT_CAP {
			assert_eq!(scheduler.pick_next(now), NextAction::Run(QueueKind::Settle));
			scheduler.record_failure(QueueKind::Settle, now, Duration::from_millis(10));
			now += Duration::from_millis(10);
		}
		assert_eq!(
			scheduler.kinds[QueueKind::Settle.index()].attempts,
			PER_KIND_ATTEMPT_CAP
		);
		assert_eq!(scheduler.pick_next(now), NextAction::Done);
	}

	#[test]
	fn scheduler_rotates_starting_kind_across_turns() {
		let mut state = SchedulerState::default();
		let order: Vec<usize> = (0..5).map(|_| state.take_start_kind()).collect();
		assert_eq!(order, vec![0, 1, 2, 3, 0]);

		let start = Instant::now();
		let mut turn_from_effect = TurnScheduler::new(1, start, true);
		assert_eq!(
			turn_from_effect.pick_next(start),
			NextAction::Run(QueueKind::Effect)
		);
		assert_eq!(
			turn_from_effect.pick_next(start),
			NextAction::Run(QueueKind::Intervention)
		);
		assert_eq!(
			turn_from_effect.pick_next(start),
			NextAction::Run(QueueKind::Judge)
		);
		assert_eq!(
			turn_from_effect.pick_next(start),
			NextAction::Run(QueueKind::Settle)
		);

		// Without a Federation the kind that needs one takes no turn.
		let mut store_only = TurnScheduler::new(QueueKind::Judge.index(), start, false);
		assert_eq!(
			store_only.pick_next(start),
			NextAction::Run(QueueKind::Settle)
		);
	}

	#[test]
	fn deferrals_count_as_tries_and_new_work_wakes_an_idle_kind() {
		let start = Instant::now();
		let mut scheduler = TurnScheduler::new(QueueKind::Judge.index(), start, true);
		scheduler.record_idle(QueueKind::Settle);
		scheduler.record_idle(QueueKind::Effect);
		scheduler.record_idle(QueueKind::Intervention);
		// Setting requests aside needs no backoff, but the turn stays bounded.
		for _ in 0..PER_KIND_ATTEMPT_CAP {
			assert_eq!(
				scheduler.pick_next(start),
				NextAction::Run(QueueKind::Judge)
			);
			scheduler.record_deferral(QueueKind::Judge);
		}
		assert_eq!(scheduler.pick_next(start), NextAction::Done);
		scheduler.wake(QueueKind::Intervention);
		assert_eq!(
			scheduler.pick_next(start),
			NextAction::Run(QueueKind::Intervention)
		);
	}

	#[test]
	fn a_capped_turn_leaves_its_waiting_requests_to_the_next_one() {
		let card = Uuid::new_v4();
		let first = Uuid::new_v4();
		let mut turn = SetAside::resume(card, QueueKind::Judge);
		assert!(!turn.reached_end(), "nothing was skipped");
		turn.waits(first);
		turn.keep();

		let mut other = SetAside::resume(card, QueueKind::Intervention);
		assert!(other.ids.is_empty(), "each kind has its own requests");
		assert!(!other.reached_end());

		let mut next = SetAside::resume(card, QueueKind::Judge);
		assert_eq!(next.ids, BTreeSet::from([first]));
		assert!(next.reached_end(), "the front was skipped and comes next");
		next.waits(first);
		assert!(!next.reached_end(), "one turn passes the queue once");
		next.keep();
		assert!(SetAside::resume(card, QueueKind::Judge).ids.is_empty());
	}

	/// Sixteen requests wait for a slot and the one behind them keeps failing.
	/// Once a slot is free the front request has to be tried within a bounded
	/// number of turns.
	#[test]
	fn a_failing_request_does_not_keep_the_waiting_ones_aside() {
		let card = Uuid::new_v4();
		let queue: Vec<Uuid> = (0..=PER_KIND_ATTEMPT_CAP).map(|_| Uuid::new_v4()).collect();
		let failing = queue[PER_KIND_ATTEMPT_CAP];
		let mut front_tried = Vec::new();
		// A sweep's turn ends at the first back-off.
		for turn in 0..4 {
			let mut aside = SetAside::resume(card, QueueKind::Judge);
			for _ in 0..PER_KIND_ATTEMPT_CAP {
				let Some(next) = queue.iter().find(|id| !aside.ids.contains(id)) else {
					if aside.reached_end() {
						continue;
					}
					break;
				};
				if *next == queue[0] {
					front_tried.push(turn);
				}
				if *next == failing {
					aside.failed(*next);
					break;
				}
				aside.waits(*next);
			}
			aside.keep();
		}
		assert_eq!(front_tried, [0, 2], "the front is tried every second turn");
	}

	#[test]
	fn a_failed_request_is_tried_again_in_its_turn() {
		let card = Uuid::new_v4();
		let mut turn = SetAside::resume(card, QueueKind::Judge);
		turn.failed(Uuid::new_v4());
		assert!(turn.reached_end(), "it goes on at the front");
		assert!(turn.ids.is_empty());
		assert!(!turn.reached_end());
	}

	#[test]
	fn slow_warning_clock_survives_across_thirty_second_turns() {
		let mut state = SchedulerState::default();
		let card = Uuid::new_v4();
		let t0 = Instant::now();
		assert_eq!(state.record_waiting(card, QueueKind::Judge, t0), None);
		// Second 30s turn continues failing without resetting first_waiting_at.
		let t35 = t0 + Duration::from_secs(35);
		assert_eq!(state.record_waiting(card, QueueKind::Judge, t35), None);
		// Crossing 60s emits the warning once and throttles duplicates for another 60s.
		let t61 = t0 + Duration::from_secs(61);
		assert_eq!(
			state.record_waiting(card, QueueKind::Judge, t61),
			Some(Duration::from_secs(61))
		);
		let t90 = t0 + Duration::from_secs(90);
		assert_eq!(state.record_waiting(card, QueueKind::Judge, t90), None);
		let t122 = t0 + Duration::from_secs(122);
		assert_eq!(
			state.record_waiting(card, QueueKind::Judge, t122),
			Some(Duration::from_secs(122))
		);
		// Clearing on success/idle resets the clock.
		state.clear_waiting(card, QueueKind::Judge);
		assert_eq!(state.record_waiting(card, QueueKind::Judge, t122), None);
	}

	#[test]
	fn paginate_waiting_cards_advances_cursor_and_wraps_around() {
		let mut all = BTreeSet::new();
		for idx in 0..5_u128 {
			all.insert(("acme".to_owned(), Uuid::from_u128(idx + 1)));
		}
		let (page1, cursor1) = paginate_waiting_cards(all.clone(), 2);
		assert_eq!(
			page1,
			vec![
				("acme".to_owned(), Uuid::from_u128(1)),
				("acme".to_owned(), Uuid::from_u128(2)),
			]
		);
		assert_eq!(cursor1, Some(("acme".to_owned(), Uuid::from_u128(2))));

		let remaining: BTreeSet<_> = all
			.into_iter()
			.filter(|entry| Some(entry) > cursor1.as_ref())
			.collect();
		let (page2, cursor2) = paginate_waiting_cards(remaining, 3);
		assert_eq!(page2.len(), 3);
		assert_eq!(cursor2, None);
	}
}
