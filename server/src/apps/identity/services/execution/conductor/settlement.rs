//! Settle held work in the same transaction as the holder's terminal Task.
use super::*;
use crate::{apps::execution::models::RunInput, store::Store};
use aidash_domain::{Task, TaskStatus, deliverable::Completion, run_input::TEAM_NOTICE_PREFIX};
use reinhardt::{db::backends::TransactionExecutor, query::LockType};

pub(crate) async fn holds_work(tx: &mut dyn TransactionExecutor, run: &Run) -> Result<bool> {
	let topology: Option<Value> = native::query_scalar(
		&Query::select()
			.column(Alias::new("topology"))
			.from("threads")
			.and_where(
				Expr::col("id").in_subquery(
					Query::select()
						.column(Alias::new("card_thread_id"))
						.from("threads")
						.and_where(Expr::col("id").eq(Expr::value(run.thread_id)))
						.to_owned(),
				),
			)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(tx)
	.await?
	.flatten();
	let Some(topology) = topology else {
		return Ok(false);
	};
	let team: Saved = serde_json::from_value(topology)?;
	Ok(team.runtime.stopped.is_none()
		&& team.runtime.members.iter().any(|(seat, member)| {
			member.run == Some(run.id)
				&& member.task == run.task_id
				&& team.runtime.work.unfinished(seat)
		}))
}

pub(crate) enum End {
	Completion,
	HostReturn,
	Orphaned(String),
}

pub(crate) async fn ended(
	store: &Store,
	tx: &mut native::Transaction,
	task: &Task,
	run: Option<Uuid>,
	completion: Option<&Completion>,
	failure: Option<&str>,
) -> Result<End> {
	let card: Option<Uuid> = native::query_scalar(
		&Query::select()
			.expr(reinhardt::query::Func::coalesce(vec![
				Expr::col(("tasks", "node_handoff_card_id")).into(),
				Expr::col(("threads", "card_thread_id")).into(),
			]))
			.from("tasks")
			.inner_join(
				"threads",
				Expr::col(("threads", "id")).equals(("tasks", "thread_id")),
			)
			.and_where(Expr::col(("tasks", "id")).eq(Expr::value(task.id)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut **tx)
	.await?;
	let Some(card) = card else {
		return Ok(End::Completion);
	};
	let row = native::query(
		&Query::select()
			.columns(["tenant", "topology"].map(Alias::new))
			.from("threads")
			.and_where(Expr::col("id").eq(Expr::value(card)))
			.and_where(Expr::col("deleted_at").is_null())
			.lock(LockType::NoKeyUpdate)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut **tx)
	.await?;
	let Some(row) = row else {
		return Ok(End::Completion);
	};
	let Some(topology) = row.try_get::<Option<Value>>("topology")? else {
		return Ok(End::Completion);
	};
	let mut team: Saved = serde_json::from_value(topology)?;
	let Some(conductor) = team.runtime.conductor else {
		return Ok(End::Completion);
	};
	if team.runtime.stopped.is_some() {
		return Ok(End::Completion);
	}
	let holder = if let Some(seat) = team.runtime.node_tasks.get(&task.id) {
		// A successful Node completion returns through the Home's normal answer_node path.
		if !team.runtime.work.holds_node_work(task.id)
			|| completion.is_some_and(|c| !c.failed() && !c.text.trim().is_empty())
		{
			return Ok(End::Completion);
		}
		seat.clone()
	} else if let Some((seat, _)) = team.runtime.members.iter().find(|(seat, member)| {
		member.task == task.id && member.run == run && team.runtime.work.unfinished(seat)
	}) {
		seat.clone()
	} else {
		return Ok(End::Completion);
	};

	team.runtime.last_change_at = Some(chrono::Utc::now());
	if let Some(completion) = completion.filter(|c| !c.failed() && !c.text.trim().is_empty())
		&& host_return(
			store,
			tx,
			&mut team,
			card,
			conductor,
			&holder,
			completion.message_id,
		)
		.await?
	{
		if teams::is_settled(&team) && plan::card_name(&mut **tx, conductor, card).await?.is_some()
		{
			Box::pin(teams::complete_returned_members(
				store,
				tx,
				&mut team,
				Some(task.id),
			))
			.await?;
		}
		teams::persist_in(&mut **tx, card, &team).await?;
		return Ok(End::HostReturn);
	}
	let detail = failure
		.or_else(|| completion.and_then(|c| c.outcome_reason.as_deref()))
		.unwrap_or_else(|| match completion {
			Some(c) if c.harness_failure.is_some() => "harness_failure",
			Some(c) if c.failed() => "goal_impossible",
			Some(_) => "No unique Host Return route.",
			None if task.status == TaskStatus::Cancelled => "cancelled",
			None => "harness_failure",
		});
	let last = completion
		.map(|c| format!(" Completion Message {}.", c.message_id))
		.unwrap_or_default();
	let reason = if completion.is_some_and(|c| !c.failed() && c.text.trim().is_empty()) {
		"ended without work_return and without a final message".to_owned()
	} else {
		format!("{holder} ended while holding work.{last} {detail}")
			.chars()
			.take(aidash_domain::goal::MAX_REASON_CHARACTERS)
			.collect()
	};
	let tenant: String = row.try_get("tenant")?;
	team.runtime.orphaned_by = Some(task.id);
	let stop = format!("{holder} ended while holding work. See Task {}.", task.id);
	stops::stop_locked(tx, store, &tenant, card, conductor, &mut team, &stop).await?;
	Ok(End::Orphaned(reason))
}

async fn host_return(
	store: &Store,
	tx: &mut native::Transaction,
	team: &mut Saved,
	card: Uuid,
	conductor: Uuid,
	holder: &str,
	message: Uuid,
) -> Result<bool> {
	let reference = json!({"returned_by":"host","completion_message_id":message,
		"notice":"Ended without work_return; the host returned its last message."})
	.to_string();
	let Some((work, notices)) = team
		.runtime
		.work
		.host_return(&team.document, holder, &reference)
	else {
		return Ok(false);
	};
	let mut deliveries = Vec::new();
	for notice in notices {
		let (run, thread) = if let Some(who) = &notice.recipient {
			let Some(member) = team.runtime.members.get(who) else {
				return Ok(false);
			};
			let Some(run) = member.run else {
				return Ok(false);
			};
			(
				run,
				goals::task(&mut **tx, member.task, false).await?.thread_id,
			)
		} else {
			(conductor, card)
		};
		let receiver = RunInput::locked_run(&mut **tx, run).await?;
		if receiver.phase().is_terminal()
			|| receiver.control == aidash_domain::RunControl::Cancelled
		{
			return Ok(false);
		}
		deliveries.push((run, thread, notice));
	}
	team.runtime.work = work;
	for (index, (run, thread, notice)) in deliveries.into_iter().enumerate() {
		if let Some(who) = notice.recipient
			&& let Some(member) = team.runtime.members.get_mut(&who)
		{
			member.returned = false;
		}
		work_queues::deliver_notice_in(
			store,
			tx,
			thread,
			run,
			&notice.messages.join("\n\n"),
			format!("{TEAM_NOTICE_PREFIX}host-return:{message}:{index}"),
		)
		.await?;
	}
	Ok(true)
}

pub(crate) async fn failed(
	store: &Store,
	tx: &mut native::Transaction,
	task: &mut Task,
	run: Option<Uuid>,
	reason: Option<&str>,
) -> Result<()> {
	if let End::Orphaned(reason) = ended(store, tx, task, run, None, reason).await? {
		native::query(
			&Query::update()
				.table("tasks")
				.value("outcome_reason", reason.clone())
				.and_where(Expr::col("id").eq(Expr::value(task.id)))
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut **tx)
		.await?;
		task.outcome_reason = Some(reason);
	}
	Ok(())
}
