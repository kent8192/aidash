//! Settle held work in the same transaction as the holder's terminal Task.
use super::*;
use crate::{
	apps::execution::{models::RunInput, services::input_ledger::closing},
	store::Store,
};
use aidash_domain::{
	Task, TaskStatus, deliverable::Completion, federation::execution::node_handoff::ConfirmedInput,
	run_input::TEAM_NOTICE_PREFIX,
};
use reinhardt::{db::backends::TransactionExecutor, query::LockType};

pub(crate) async fn held_work_revision(
	tx: &mut dyn TransactionExecutor,
	run: &Run,
) -> Result<Option<u64>> {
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
		return Ok(None);
	};
	let team: Saved = serde_json::from_value(topology)?;
	if team.runtime.stopped.is_some() {
		return Ok(None);
	}
	Ok(team
		.runtime
		.members
		.iter()
		.find(|(_, member)| member.run == Some(run.id) && member.task == run.task_id)
		.and_then(|(seat, _)| team.runtime.work.held_revision(seat)))
}

pub(crate) enum End {
	Completion,
	HostReturn,
	Orphaned(String),
}

pub(crate) struct LockedCard {
	pub(super) card: Uuid,
	tenant: String,
	pub(super) team: Saved,
}

/// Team tools and stops lock the Card before member Tasks and Runs. A
/// simultaneous cancellation must follow the same order, before any event.
pub(crate) async fn lock_card(
	tx: &mut dyn TransactionExecutor,
	task: Uuid,
) -> Result<Option<LockedCard>> {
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
			.and_where(Expr::col(("tasks", "id")).eq(Expr::value(task)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut *tx)
	.await?
	.flatten();
	let Some(card) = card else {
		return Ok(None);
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
	.fetch_optional(&mut *tx)
	.await?;
	let Some(row) = row else {
		return Ok(None);
	};
	let Some(topology) = row.try_get::<Option<Value>>("topology")? else {
		return Ok(None);
	};
	Ok(Some(LockedCard {
		card,
		tenant: row.try_get("tenant")?,
		team: serde_json::from_value(topology)?,
	}))
}

pub(crate) async fn ended(
	store: &Store,
	tx: &mut native::Transaction,
	locked: Option<LockedCard>,
	task: &Task,
	run: Option<Uuid>,
	completion: Option<&Completion>,
	failure: Option<&str>,
) -> Result<End> {
	let Some(LockedCard {
		card,
		tenant,
		mut team,
	}) = locked
	else {
		return Ok(End::Completion);
	};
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
			ConfirmedInput {
				thread: task.thread_id,
				message: completion.message_id,
				attachments: Vec::new(),
			},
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
	let last = if let Some(c) = completion {
		format!(" Completion Message {}.", c.message_id)
	} else if let Some(run) = run {
		let last: Option<Uuid> = native::query_scalar(
			&Query::select()
				.column(Alias::new("id"))
				.from("messages")
				.and_where(Expr::col("run_id").eq(Expr::value(run)))
				.and_where(Expr::col("thread_id").eq(Expr::value(task.thread_id)))
				.order_by(Alias::new("created_at"), reinhardt::query::Order::Desc)
				.order_by(Alias::new("id"), reinhardt::query::Order::Desc)
				.limit(1)
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(&mut **tx)
		.await?;
		last.map(|id| format!(" Last Message {id}."))
			.unwrap_or_default()
	} else {
		String::new()
	};
	let reason = if completion.is_some_and(|c| !c.failed() && c.text.trim().is_empty()) {
		"ended without work_return and without a final message".to_owned()
	} else {
		format!("{holder} ended while holding work.{last} {detail}")
			.chars()
			.take(aidash_domain::goal::MAX_REASON_CHARACTERS)
			.collect()
	};
	team.runtime.orphaned_by = Some(task.id);
	let stop = format!("{holder} ended while holding work. See Task {}.", task.id);
	stops::stop_locked(tx, store, &tenant, card, conductor, &mut team, &stop).await?;
	// A Node may have been dispatched after the Conductor began waiting.
	// Its Task is then absent from the wait's original list of Tasks.
	if team.runtime.node_tasks.contains_key(&task.id) {
		let receiver = RunInput::locked_run(&mut **tx, conductor).await?;
		if !closing(&receiver)
			&& (!receiver.is_local(store.deployment.as_str())
				|| !goals::task(&mut **tx, receiver.task_id, false)
					.await?
					.status
					.is_terminal())
		{
			let thread = if receiver.is_local(store.deployment.as_str()) {
				receiver.thread_id
			} else {
				card
			};
			work_queues::deliver_notice_in(
				store,
				tx,
				thread,
				conductor,
				&stop,
				format!("{TEAM_NOTICE_PREFIX}orphaned:{}", task.id),
			)
			.await?;
		}
	}
	Ok(End::Orphaned(reason))
}

async fn host_return(
	store: &Store,
	tx: &mut native::Transaction,
	team: &mut Saved,
	card: Uuid,
	conductor: Uuid,
	holder: &str,
	input: ConfirmedInput,
) -> Result<bool> {
	let message = input.message;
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
	// Each routable piece still goes back to its giver even if a different
	// piece has no route. Any piece left behind fails the whole team.
	let mut delivered = !work.unfinished(holder);
	team.runtime.work = work;
	for (index, notice) in notices.into_iter().enumerate() {
		let key = format!("{TEAM_NOTICE_PREFIX}host-return:{message}:{index}");
		let mut sender = team
			.runtime
			.members
			.get(holder)
			.and_then(|member| member.run);
		let mut receiver = Some(conductor);
		if let Some(who) = &notice.recipient {
			if let Some(member) = team.runtime.members.get_mut(who) {
				let task = goals::task(&mut **tx, member.task, false).await?;
				if task.status.is_terminal() {
					delivered = false;
					continue;
				}
				member.returned = false;
				receiver = member.run;
			} else {
				// Only a Node has no local member. Its new child Task belongs to
				// the Conductor, since the holder's Task is ending.
				sender = Some(conductor);
				receiver = None;
			}
		}
		if let Some(receiver) = receiver {
			let receiver = RunInput::locked_run(&mut **tx, receiver).await?;
			if closing(&receiver)
				|| (receiver.is_local(store.deployment.as_str())
					&& goals::task(&mut **tx, receiver.task_id, false)
						.await?
						.status
						.is_terminal())
			{
				delivered = false;
				continue;
			}
			// A system notice carries only this Completion Message reference.
			// Earlier, buffered Participant answers keep normal publication checks.
			if notice.messages.iter().all(|part| part == &reference) {
				let thread = if receiver.is_local(store.deployment.as_str()) {
					receiver.thread_id
				} else {
					card
				};
				for i in 0..notice.messages.len() {
					work_queues::deliver_notice_in(
						store,
						tx,
						thread,
						receiver.id,
						&reference,
						format!("{key}:{i}"),
					)
					.await?;
				}
				continue;
			}
		}
		let Some(sender) = sender else {
			delivered = false;
			continue;
		};
		let savepoint = "host_return";
		tx.savepoint(savepoint).await?;
		let dispatch = Box::pin(dispatch(
			store, tx, team, card, sender, notice, &key, &input,
		))
		.await;
		if dispatch.is_err() {
			tx.rollback_to_savepoint(savepoint).await?;
		}
		tx.release_savepoint(savepoint).await?;
		delivered &= match dispatch {
			Ok(sent) => sent,
			Err(
				Error::Forbidden
				| Error::Unauthorized
				| Error::Refused(_)
				| Error::NotFound(_)
				| Error::Invalid(_),
			) => false,
			Err(error) => return Err(error),
		};
	}
	Ok(delivered)
}

/// Use normal team delivery for pending generation, buffered answers and
/// Node handoffs. Borrow the transaction so delivery commits with its source.
#[allow(clippy::too_many_arguments)]
async fn dispatch(
	store: &Store,
	tx: &mut native::Transaction,
	team: &mut Saved,
	card: Uuid,
	sender: Uuid,
	notice: topology::team::Notice,
	key: &str,
	input: &ConfirmedInput,
) -> Result<bool> {
	let Some(bound) = store.in_process.get() else {
		return Ok(false);
	};
	let run = RunInput::locked_run(&mut **tx, sender).await?;
	let Some(grant) = super::super::grant(store, &run.metadata()).await? else {
		return Ok(false);
	};
	let identity = grant.identity();
	identity.check_binding(&store.pool).await?;
	let snapshot = identity.lock_with_mode(tx, false).await?;
	let mut access = Access::from_transaction(
		tx.lend(),
		&store.pool,
		store.deployment.as_str(),
		Some(crate::apps::federation::remote::services::wire::Wire::of_store(store)),
		&identity,
		snapshot,
	);
	let result: Result<()> = async {
		aidash_application::authorization::execution::bind_worker(
			&mut crate::bootstrap::execution_grant_scope(&mut access),
			&run.metadata(),
			&grant.into(),
			true,
		)
		.await?;
		let root = crate::apps::workspaces::repositories::conducted::latest_root(&mut access, card)
			.await?
			.ok_or(Error::Forbidden)?;
		let handoffs = teams::deliver(
			&mut access,
			&bound.federation(store.clone()),
			team,
			&run,
			&root,
			key,
			vec![notice],
			None,
			std::slice::from_ref(input),
		)
		.await?;
		for handoff in handoffs {
			let dispatch: node_returns::Dispatch = serde_json::from_value(handoff)?;
			team.runtime
				.host_dispatches
				.insert(dispatch.task_id, node_returns::Pending::new(dispatch));
		}
		Ok(())
	}
	.await;
	tx.restore(access.return_transaction());
	result.map(|()| true)
}

pub(crate) async fn failed(
	store: &Store,
	tx: &mut native::Transaction,
	locked: Option<LockedCard>,
	task: &mut Task,
	run: Option<Uuid>,
	reason: Option<&str>,
) -> Result<()> {
	if let End::Orphaned(reason) = ended(store, tx, locked, task, run, None, reason).await? {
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
