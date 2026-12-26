//! Stopping a team stops everything it started (#1408): its member Runs, its
//! Work Queue items and its Nodes. A Card stop and `team_stop` share this step;
//! a cancelled Conductor Run closes the queues of every team it conducts
//! (#1396).
use super::*;
use crate::apps::workspaces::repositories::duty_seats;
use reinhardt::db::backends::TransactionExecutor;

/// Stop the team on `thread`. Returns the Runs that have not ended yet.
pub(crate) async fn stop_team(
	access: &mut Access,
	f: &Federation,
	source: &Run,
	thread: Uuid,
	reason: &str,
) -> Result<Vec<Uuid>> {
	teams::require_open_root(access, thread).await?;
	duty_seats::stop(&mut **access.tx, &access.identity.tenant, thread).await?;
	let Some(mut team) = saved(access, thread).await? else {
		return Ok(Vec::new());
	};
	stop_locked(
		access.tx.native_mut(),
		&f.store,
		&access.identity.tenant,
		thread,
		source.id,
		&mut team,
		reason,
		None,
	)
	.await?;
	let team = saved(access, thread)
		.await?
		.ok_or_else(|| Error::Internal("a stopped team has no saved state".into()))?;
	unended_runs(&mut **access.tx, &team).await
}

/// Stop a loaded team with only the store transaction. A held-work settlement
/// names the ended holder's Task as `orphan` (ADR 0216): its Run or Node work
/// has already ended, so only the rest of the team is stopped.
#[allow(clippy::too_many_arguments)]
pub(super) async fn stop_locked(
	tx: &mut crate::database::native::Transaction,
	store: &crate::store::Store,
	tenant: &str,
	thread: Uuid,
	_conductor: Uuid,
	team: &mut Saved,
	reason: &str,
	orphan: Option<Uuid>,
) -> Result<()> {
	duty_seats::stop(&mut **tx, tenant, thread).await?;
	if team.state.stopped.is_none() {
		team.change_in(
			store,
			&mut **tx,
			topology::journal::Change::Stopped {
				scope: orphan.map_or(
					topology::journal::Stop::Subnode,
					topology::journal::Stop::Orphaned,
				),
				reason: reason.into(),
			},
			format!("stop:{}", team.revision),
		)
		.await?;
	}
	work_queues::sync_all_after_stop(team, reason);
	team.persist_in(&mut **tx, thread).await?;
	Ok(())
}

/// The running work a stop of the team on `thread` discards: its open Work
/// Queue items, its members whose Task has not ended, and how long the team has
/// run (#1418).
pub(crate) async fn discarded(access: &mut Access, thread: Uuid) -> Result<Value> {
	let Some(team) = saved(access, thread).await? else {
		return Ok(json!({"running_items":0,"running_members":0,"started_seconds_ago":null}));
	};
	let running_items = team
		.runtime
		.queues
		.values()
		.flat_map(|queue| queue.state.items.values())
		.filter(|item| !item.status.is_terminal())
		.count();
	let tasks: Vec<Uuid> = team
		.runtime
		.members
		.values()
		.chain(team.runtime.draining_members.values())
		.map(|m| m.task)
		.collect();
	let running_members: i64 = if tasks.is_empty() {
		0
	} else {
		native::query_scalar(
			&Query::select()
				.expr(Expr::cust("COUNT(*)"))
				.from(Alias::new("tasks"))
				.and_where(Expr::col("id").is_in(tasks.into_iter().map(Expr::value)))
				.and_where(Expr::col("status").is_not_in([
					"COMPLETED",
					"FAILED",
					"CANCELLED",
					"ABANDONED",
				]))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_one(&mut **access.tx)
		.await?
	};
	let started = team
		.runtime
		.started_at
		.map(|at| (chrono::Utc::now() - at).num_seconds().max(0));
	Ok(json!({
		"running_items":running_items,
		"running_members":running_members,
		"started_seconds_ago":started,
	}))
}

/// The Runs a team started that have not ended: its member Runs and the Runs
/// of its Work Queue items, settled or not. A stopped Card reads `stopped`
/// only once this is empty (#1408).
pub(crate) async fn unended_runs(
	tx: &mut dyn TransactionExecutor,
	team: &Saved,
) -> Result<Vec<Uuid>> {
	let runtime = &team.runtime;
	// A capacity return can replace every current Task while its Runs
	// still drain. Their original Task IDs survive in the stop records.
	let draining = team
		.state
		.unconfirmed_ends()
		.iter()
		.filter(|end| end.kind == topology::journal::EndKind::Run)
		.map(|end| end.task);
	let tasks: Vec<Uuid> = runtime
		.members
		.values()
		.chain(runtime.draining_members.values())
		.map(|member| member.task)
		.chain(work_queues::collect_unended_item_tasks(runtime))
		.chain(draining)
		.chain(team.state.deferred_stops.tasks())
		.collect();
	if tasks.is_empty() {
		return Ok(Vec::new());
	}
	let runs: Vec<Uuid> = native::query_scalar(
		&Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("task_executions"))
			.and_where(Expr::col("task_id").is_in(tasks.into_iter().map(Expr::value)))
			.and_where(Expr::col("phase").is_not_in(["COMPLETED", "FAILED", "CANCELLED"]))
			.order_by(Alias::new("id"), reinhardt::query::Order::Asc)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_all(tx)
	.await?;
	Ok(runs)
}

/// A Task Plan cannot start alongside a running or stopping root team (#1408).
pub(crate) async fn team_running(access: &mut Access, thread: Uuid) -> Result<bool> {
	let Some(team) = saved(access, thread).await? else {
		return Ok(false);
	};
	if team.state.stopped.is_some() {
		return Ok(!team.is_stop_settled());
	}
	if !team.is_team() && team.runtime.node_tasks.is_empty() {
		return Ok(false);
	}
	Ok(!team.state.finished()
		|| !teams::is_settled(&team)
		|| !unended_runs(&mut **access.tx, &team).await?.is_empty())
}

/// Close every team conducted by `run` when that Conductor Run is cancelled,
/// applying `Stop::Parent` effects (Item/Participant Task cancellations, live
/// Run cancellations, and remote Node stops) in the same transaction (#1396).
pub(crate) async fn close_for_cancelled_run(
	tx: &mut dyn TransactionExecutor,
	store: &crate::store::Store,
	run: Uuid,
) -> Result<()> {
	let thread: Option<Uuid> = native::query_scalar(
		&Query::select()
			.column(("tasks", "thread_id"))
			.from("task_executions")
			.inner_join(
				"tasks",
				Expr::col(("tasks", "id")).equals(("task_executions", "task_id")),
			)
			.and_where(Expr::col(("task_executions", "id")).eq(Expr::value(run)))
			.and_where(Expr::col(("tasks", "parent_id")).is_null())
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut *tx)
	.await?;
	let Some(thread) = thread else {
		return Ok(());
	};
	stop_thread_and_planned_subnodes(
		tx,
		store,
		thread,
		"The Conductor Run was cancelled.",
		&format!("parent-stop:{run}"),
	)
	.await
}

/// Keeps the Threads of Cards open while a stop writes them. The caller holds
/// their Card heads, which keep every other writer of a Card out. A settlement
/// that stops part of its own Card already shares that Thread
/// ([`settlement::lock_card_thread`]), and a Conductor that completes its Task
/// holds it in the weakest mode. Any mode keeps an archive and a deletion out,
/// and a held lock cannot be raised (ADR 0256), so it is left as it is.
pub(super) async fn hold_card_threads(
	tx: &mut dyn TransactionExecutor,
	threads: &crate::database::lock_order::SortedIds<Uuid>,
) -> Result<()> {
	use crate::database::lock_order::{LockKey, LockMode, LockResource, NonBlocking};
	let open = crate::database::lock_order::not_held_in(
		&mut *tx,
		LockResource::Threads,
		threads.iter().copied().map(LockKey::Uuid).collect(),
		LockMode::KeyShare,
	)
	.await?;
	if open.is_empty() {
		return Ok(());
	}
	let ids: Vec<Uuid> = threads
		.iter()
		.copied()
		.filter(|thread| open.contains(&LockKey::Uuid(*thread)))
		.collect();
	// orm-query-exception: `lock_order` adds the row locks to this query
	crate::database::lock_order::scalar_all::<Uuid>(
		tx,
		LockResource::Threads,
		open,
		LockMode::NoKeyUpdate,
		Some(NonBlocking::Nowait),
		Query::select()
			.column("id")
			.from("threads")
			.and_where(Expr::col("id").is_in(ids.into_iter().map(Expr::value)))
			.order_by("id", reinhardt::query::Order::Asc)
			.to_owned(),
	)
	.await?;
	Ok(())
}

/// Records `Stop::Parent` in the Journal of `thread` and of every Subnode its
/// Task Plan started, so `decide` cancels their items (started or not), Item
/// Tasks, Participant Tasks and Runs in the same transaction (#1732). A flow
/// stop needs this even when the Conductor Run has already ended, so it cannot
/// depend on a Run being cancelled.
pub(crate) async fn stop_thread_and_planned_subnodes(
	tx: &mut dyn TransactionExecutor,
	store: &crate::store::Store,
	thread: Uuid,
	reason: &str,
	dedup_key: &str,
) -> Result<()> {
	let threads = std::iter::once(thread).chain(plan::subnode_threads(&mut *tx, thread).await?);
	let threads = threads.collect::<Vec<_>>();
	let threads = crate::database::lock_order::SortedIds::new(threads);
	// Card heads come before Thread rows on every path (ADR 0222), so take
	// them first, the Card's own head leading, before the Thread rows below. A stop waits
	// its turn for each Card: the Card Writer takes no Conductor Run row
	// (only inbox heads), so holding the Conductor's Run here cannot close
	// a cycle, and the stop's effects no longer need every member at once.
	crate::apps::execution::models::CardHead::lock_all_ordered(&mut *tx, threads.iter().copied())
		.await?;
	// Do not close one queue and then wait for a sibling's Card while
	// holding the Conductor's Run or a pending Journal change.
	hold_card_threads(tx, &threads).await?;
	for thread in threads.iter().copied() {
		if let Some(mut subnode) = super::journal::read(tx, thread).await?
			&& (subnode.state.stopped.is_none() || !subnode.state.deferred_stops.is_empty())
		{
			// Card head and Thread row are already locked above.
			let live: Option<String> = native::query_scalar(
				&Query::select()
					.column(Alias::new("tenant"))
					.from("threads")
					.and_where(Expr::col("id").eq(Expr::value(thread)))
					.and_where(Expr::col("deleted_at").is_null())
					.to_string(PostgresQueryBuilder),
			)
			.scalar_optional(&mut *tx)
			.await?;
			let tenant = live.ok_or_else(|| Error::NotFound("Card".into()))?;
			duty_seats::stop(&mut *tx, &tenant, thread).await?;
			subnode
				.change_in(
					store,
					tx,
					topology::journal::Change::Stopped {
						scope: topology::journal::Stop::Parent,
						reason: reason.into(),
					},
					dedup_key.to_owned(),
				)
				.await?;
			work_queues::sync_all_after_stop(&mut subnode, reason);
			subnode.persist_in(tx, thread).await?;
		}
	}
	Ok(())
}
