//! Stopping a team stops everything it started (#1408): its member Runs, its
//! Work Queue items and its Nodes. A Card stop and `team_stop` share this step;
//! a cancelled Conductor Run closes the queues of every team it conducts
//! (#1396).
use super::*;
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
	let Some(mut team) = saved(access, thread).await? else {
		return Ok(Vec::new());
	};
	plan::node_stops::enqueue(
		&mut **access.tx,
		&access.identity.tenant,
		thread,
		source.id,
		team.runtime.node_tasks.keys().copied(),
	)
	.await?;
	let items: Vec<_> = team
		.runtime
		.queues
		.values_mut()
		.flat_map(|q| q.state.close(reason))
		.collect();
	if team.state.stopped.is_none() {
		team.change(
			&mut **access.tx,
			topology::journal::Change::Stopped {
				scope: topology::journal::Stop::Subnode,
				reason: reason.into(),
			},
			format!("stop:{}", team.revision),
		)
		.await?;
	}
	let mut runs = Vec::new();
	for member in team.runtime.members.values() {
		match member.run {
			Some(run) => runs.push(run),
			// A seat still awaiting generation has no Run to cancel; ending its
			// Task withdraws the pending request (#1408).
			None => teams::end_replaced_task(access, f, member.task).await?,
		}
	}
	runs.extend(work_queues::live_runs(&mut **access.tx, &items).await?);
	runs.sort_unstable();
	runs.dedup();
	for run in runs {
		let current =
			crate::apps::execution::models::RunInput::locked_run(&mut **access.tx, run).await?;
		if !current.metadata().phase.is_terminal()
			&& current.control != aidash_domain::RunControl::Cancelled
		{
			f.store
				.control_in(&mut access.tx, run, aidash_domain::RunControlAction::Cancel)
				.await?;
		}
	}
	let team = saved(access, thread).await?.ok_or(Error::Forbidden)?;
	unended_runs(&mut **access.tx, &team.runtime).await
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
	let tasks: Vec<Uuid> = team.runtime.members.values().map(|m| m.task).collect();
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
	runtime: &teams::Runtime,
) -> Result<Vec<Uuid>> {
	let tasks: Vec<Uuid> = runtime
		.members
		.values()
		.map(|member| member.task)
		.chain(
			runtime
				.queues
				.values()
				.flat_map(|queue| queue.state.items.values())
				.filter_map(|item| item.child_task_id),
		)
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

/// Whether the team on `thread` still runs: it was applied, not stopped, and
/// has a Run or a queue item that has not ended. A Task Plan cannot start
/// work next to it (#1408).
pub(crate) async fn team_running(access: &mut Access, thread: Uuid) -> Result<bool> {
	let Some(team) = saved(access, thread).await? else {
		return Ok(false);
	};
	if !team.is_team() || team.runtime.stopped.is_some() {
		return Ok(false);
	}
	let open_items = team
		.runtime
		.queues
		.values()
		.flat_map(|queue| queue.state.items.values())
		.any(|item| !item.status.is_terminal());
	Ok(open_items
		|| !unended_runs(&mut **access.tx, &team.runtime)
			.await?
			.is_empty())
}

/// Close the Work Queues of the teams a Conductor Run conducts when that Run
/// is cancelled: its own Thread's team and every Task Plan Card. Returns the
/// child Tasks of the items that were under way, whose Runs the caller
/// cancels (#1396).
pub(crate) async fn close_for_cancelled_run(
	tx: &mut dyn TransactionExecutor,
	run: Uuid,
) -> Result<Vec<Uuid>> {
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
		return Ok(Vec::new());
	};
	let reason = "The Conductor Run was cancelled.";
	let mut tasks = Vec::new();
	let threads = std::iter::once(thread).chain(plan::subnode_threads(&mut *tx, thread).await?);
	for thread in threads.collect::<Vec<_>>() {
		if let Some(mut subnode) = super::journal::read(tx, thread).await?
			&& subnode.state.stopped.is_none()
		{
			plan::node_stops::enqueue(
				tx,
				&subnode.stream.as_ref().ok_or(Error::Forbidden)?.tenant,
				thread,
				run,
				subnode.runtime.node_tasks.keys().copied(),
			)
			.await?;
			tasks.extend(
				subnode
					.runtime
					.queues
					.values_mut()
					.flat_map(|q| q.state.close(reason)),
			);
			subnode
				.change(
					tx,
					topology::journal::Change::Stopped {
						scope: topology::journal::Stop::Parent,
						reason: reason.into(),
					},
					format!("parent-stop:{run}"),
				)
				.await?;
		}
	}
	Ok(tasks)
}
