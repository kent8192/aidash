//! One slot per outer transaction. The Journal is the durable work list.
//! Wake hints may be lost or duplicated, including by a savepoint rollback.
use super::{
	Access, Error, Federation, Result, Saved, WorkQueueRuntime, dispatch_queue_batch_at, native,
};
use crate::apps::execution::models::subnode_journal::batch;
use aidash_application::tenancy::TenancyScope;
use chrono::{DateTime, Utc};
use reinhardt::query::{
	Expr, IntoIden, PostgresQueryBuilder, Query, QueryStatementBuilder, SimpleExpr,
};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use uuid::Uuid;

// Like the Journal cursor, this follows the physical connection through
// borrowed executors. PostgreSQL restores it on rollback to a savepoint.
const STARTED: &str = "aidash.work_queue_item_started";

pub(super) async fn already_started(access: &mut Access) -> Result<bool> {
	let sql = Query::select()
		.expr(SimpleExpr::FunctionCall(
			"current_setting".into_iden(),
			vec![Expr::value(STARTED).into(), Expr::value(true).into()],
		))
		.to_string(PostgresQueryBuilder);
	let value: Option<String> = native::query_scalar(&sql)
		.scalar_one(&mut **access.tx)
		.await?;
	Ok(value.as_deref() == Some("1"))
}

pub(super) async fn reserve_start(access: &mut Access) -> Result<()> {
	let sql = Query::select()
		.expr(SimpleExpr::FunctionCall(
			"set_config".into_iden(),
			vec![
				Expr::value(STARTED).into(),
				Expr::value("1").into(),
				Expr::value(true).into(),
			],
		))
		.to_string(PostgresQueryBuilder);
	native::query(&sql).fetch_one(&mut **access.tx).await?;
	Ok(())
}

/// A held judgment takes a slot again too. Reuse the same live gates as
/// ordinary dispatch, without advancing the scaling clock.
pub(super) async fn can_start(
	access: &mut Access,
	queue: &WorkQueueRuntime,
	creator: Uuid,
	now: DateTime<Utc>,
) -> Result<bool> {
	if !queue.state.can_start(super::DispatchAdmission {
		budget_refused: false,
		capacity_waiting: queue.capacity_waiting,
		now,
	}) || super::work_queue_signals::capacity_waiting(
		access.tx.native_mut(),
		&access.identity.tenant,
		&super::active_trees(queue),
	)
	.await?
	{
		return Ok(false);
	}
	Ok(matches!(
		super::budgets::gate(&mut **access.tx, creator, now)
			.await?
			.0,
		super::Gate::Open
	))
}

fn runnable(queue: &WorkQueueRuntime) -> usize {
	queue.state.runnable_count_with_corrections(|id| {
		queue.executions.get(id).is_some_and(|exec| {
			exec.phase == super::ItemPhase::WaitingForCorrection && !exec.pending_notices.is_empty()
		})
	})
}

pub(super) fn has_work(queue: &WorkQueueRuntime) -> bool {
	!queue.capacity_waiting && !queue.state.window_full() && runnable(queue) > 0
}

/// Collect the streams touched by one tool or Duty. A Task Plan can
/// register several teams before its owner commits any of them.
pub(crate) struct PendingStarts {
	f: Federation,
	scope: TenancyScope,
	creators: BTreeMap<Uuid, Uuid>,
}

impl PendingStarts {
	pub(super) fn remember(
		access: &mut Access,
		f: &Federation,
		state: &Saved,
		queue: &str,
	) -> Result<()> {
		if !state.runtime.queues.get(queue).is_some_and(has_work) {
			return Ok(());
		}
		let Some(creator) = state.runtime.conductor else {
			return Ok(());
		};
		let root = state.stream.as_ref().ok_or(Error::Forbidden)?.subnode;
		let scope = access.tenancy()?;
		let pending = access.tx.queue_starts.get_or_insert_with(|| {
			Box::new(Self {
				f: f.clone(),
				scope,
				creators: BTreeMap::new(),
			})
		});
		pending.creators.insert(root, creator);
		Ok(())
	}

	/// Never change the outcome of an already committed request. A busy
	/// stream leaves this activation and remains visible to the regular scan.
	pub(crate) fn after_commit(self: Box<Self>) -> futures_util::future::BoxFuture<'static, ()> {
		Box::pin(async move {
			let mut turns: VecDeque<_> = self
				.creators
				.iter()
				.map(|(&root, &creator)| Turn::new(root, creator))
				.collect();
			while let Some(mut turn) = turns.pop_front() {
				match turn.advance(&self.f, &self.scope, None).await {
					Ok(true) => turns.push_back(turn),
					Ok(false) => {}
					Err(error) => {
						tracing::warn!(card = %turn.root, %error, "Work Queue start deferred until the next evaluation")
					}
				}
			}
		})
	}
}

/// Used by settlement after it commits. No scaling, outbox processing or
/// recursive settlement on this path.
pub(super) async fn continue_pending(
	f: &Federation,
	scope: &TenancyScope,
	root_thread_id: Uuid,
	creator_run_id: Uuid,
) -> Result<()> {
	fill(f, scope, root_thread_id, creator_run_id, None).await
}

pub(super) async fn fill(
	f: &Federation,
	scope: &TenancyScope,
	root: Uuid,
	creator: Uuid,
	evaluation: Option<DateTime<Utc>>,
) -> Result<()> {
	let mut turn = Turn::new(root, creator);
	while turn.advance(f, scope, evaluation).await? {}
	Ok(())
}

struct Turn {
	root: Uuid,
	creator: Uuid,
	after: Option<String>,
	remaining: usize,
	/// Queues whose start failed on this wake. Nothing about them is stored, so
	/// the next evaluation tries them again.
	failed: BTreeSet<String>,
}

/// What one start transaction did.
enum Step {
	Idle,
	Started {
		queue: String,
		remaining: usize,
	},
	/// The transaction rolled back, and only this queue caused it.
	Failed {
		queue: String,
		error: Error,
	},
}

impl Turn {
	fn new(root: Uuid, creator: Uuid) -> Self {
		Self {
			root,
			creator,
			after: None,
			remaining: usize::MAX,
			failed: BTreeSet::new(),
		}
	}

	async fn advance(
		&mut self,
		f: &Federation,
		scope: &TenancyScope,
		evaluation: Option<DateTime<Utc>>,
	) -> Result<bool> {
		// Retry only this start on a Journal sequence conflict. A committed
		// prefix, including evaluation, can never enter the retry closure.
		let next = batch::retry!(async { self.start_one(f, scope, evaluation).await }).await?;
		let (queue, remaining) = match next {
			Step::Idle => return Ok(false),
			Step::Started { queue, remaining } => (queue, remaining),
			Step::Failed { queue, error } => {
				tracing::warn!(
					card = %self.root,
					%queue,
					%error,
					"Work Queue start deferred until the next evaluation"
				);
				self.failed.insert(queue);
				return Ok(true);
			}
		};
		self.after = Some(queue);
		// Concurrent new arrivals have their own wakes. Bound this wake to
		// the available work at its first turn, even during sustained intake.
		self.remaining = self.remaining.saturating_sub(1).min(remaining);
		tokio::task::yield_now().await;
		Ok(self.remaining > 0)
	}

	async fn start_one(
		&self,
		f: &Federation,
		scope: &TenancyScope,
		evaluation: Option<DateTime<Utc>>,
	) -> Result<Step> {
		let creator = match f.store.run(scope, self.creator).await {
			Ok(run) => run,
			Err(Error::NotFound(_)) => return Ok(Step::Idle),
			Err(e) => return Err(e),
		};
		let Some(mut access) = super::pass_access(&f.store, &creator, evaluation.is_some()).await?
		else {
			return Ok(Step::Idle);
		};
		let mut culprit = None;
		let work = native::borrowed(async {
			batch::begin(&mut **access.tx).await?;
			if !super::teams::lock_open_root(&mut access, self.root).await? {
				return Ok(Step::Idle);
			}
			let Some(mut state) = super::super::saved(&mut access, self.root).await? else {
				return Ok(Step::Idle);
			};
			if state.runtime.stopped.is_some()
				|| state.state.stopped.is_some()
				|| state.state.orphaned_by.is_some()
				|| state.state.finished()
				|| state.runtime.conductor != Some(self.creator)
			{
				return Ok(Step::Idle);
			}
			let mut queues: Vec<_> = state
				.runtime
				.queues
				.iter()
				.filter(|(name, q)| !self.failed.contains(*name) && has_work(q))
				.map(|(name, _)| name.clone())
				.collect();
			if queues.is_empty() {
				return Ok(Step::Idle);
			}
			let Some(subnode) = state.subnode else {
				return Ok(Step::Idle);
			};
			// A wake carries no authority. Lock the real creator before the Subnode,
			// then reread the Run while both records are still protected.
			let locked =
				super::lock_for_queue(&mut **access.tx, &access.identity.tenant, subnode).await?;
			if locked.creator_run_id != self.creator
				|| locked.state != aidash_domain::subnodes::State::Active
			{
				return Ok(Step::Idle);
			}
			let creator = super::RunInput::read_run(&mut **access.tx, self.creator).await?;
			if crate::apps::execution::services::input_ledger::closing(&creator) {
				return Ok(Step::Idle);
			}
			if let Some(after) = &self.after {
				let offset = queues.partition_point(|name| name <= after);
				queues.rotate_left(offset);
			}
			for queue in queues {
				let key = format!(
					"wq-next:{}:{}:{}",
					self.root, self.creator, state.state.sequence
				);
				let now = evaluation.map_or_else(Utc::now, |at| at.max(Utc::now()));
				let started = match dispatch_queue_batch_at(
					&mut access,
					f,
					&mut state,
					&creator,
					&queue,
					&key,
					now,
				)
				.await
				{
					Ok(started) => started,
					Err(error) => {
						culprit = Some(queue);
						return Err(error);
					}
				};
				if !started.is_empty() {
					let remaining = state
						.runtime
						.queues
						.iter()
						.filter(|(name, q)| {
							!self.failed.contains(*name)
								&& !q.capacity_waiting && !q.state.window_full()
						})
						.map(|(_, q)| runnable(q))
						.sum();
					return Ok(Step::Started { queue, remaining });
				}
			}
			Ok(Step::Idle)
		});
		let result = super::during_pass(evaluation.is_some(), work).await;
		let result = batch::finish(&mut **access.tx, result).await;
		// The error still reaches `finish`, so everything this turn wrote rolls
		// back before a sibling queue gets its own transaction.
		match (access.finish(result).await, culprit) {
			(Err(error), Some(queue)) if !batch::requires_rollback(&error) => {
				Ok(Step::Failed { queue, error })
			}
			(result, _) => result,
		}
	}
}
