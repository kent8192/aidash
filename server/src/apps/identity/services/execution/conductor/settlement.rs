//! Settle held work in the same transaction as the holder's terminal Task
//! (ADR 0216). A finished holder's Completion Message goes on as a Host Return
//! when every destination is unambiguous; otherwise its work is Orphaned Work
//! and the team fails.
use super::*;
use crate::{
	apps::execution::{models::RunInput, services::input_ledger::closing},
	store::Store,
};
use aidash_domain::{
	Task, TaskStatus,
	deliverable::Completion,
	federation::execution::node_handoff::{ConfirmedAttachment, ConfirmedInput},
	run_input::TEAM_NOTICE_PREFIX,
	topology::journal::{Change as JournalChange, Route as JournalRoute},
};
use reinhardt::{db::backends::TransactionExecutor, query::LockType};

async fn card_of(tx: &mut dyn TransactionExecutor, thread: Uuid) -> Result<Option<Uuid>> {
	native::query_scalar::<Option<Uuid>>(
		&Query::select()
			.column(Alias::new("card_thread_id"))
			.from("threads")
			.and_where(Expr::col("id").eq(Expr::value(thread)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(tx)
	.await
	.map(Option::flatten)
}

/// The revision of the work a Participant's Run holds, while it holds any.
pub(crate) async fn held_work_revision(
	tx: &mut dyn TransactionExecutor,
	run: &Run,
) -> Result<Option<u64>> {
	let Some(card) = card_of(&mut *tx, run.thread_id).await? else {
		return Ok(None);
	};
	let Some(team) = super::journal::read(tx, card).await? else {
		return Ok(None);
	};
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
	let tenant: Option<String> = native::query_scalar(
		&Query::select()
			.column(Alias::new("tenant"))
			.from("threads")
			.and_where(Expr::col("id").eq(Expr::value(card)))
			.and_where(Expr::col("deleted_at").is_null())
			.lock(LockType::NoKeyUpdate)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut *tx)
	.await?;
	let Some(tenant) = tenant else {
		return Ok(None);
	};
	let Some(team) = super::journal::read(tx, card).await? else {
		return Ok(None);
	};
	Ok(Some(LockedCard { card, tenant, team }))
}

/// Settle the work `task` held when it ended. A successful completion with
/// final text tries a Host Return; anything left held fails the team.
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
	// Queue item Participants settle inside their item (ADR 0209); only
	// members and Node seats of the team itself are found here.
	let holder = if let Some(seat) = team.runtime.node_tasks.get(&task.id) {
		// A successful Node completion returns through the Home's answer_node path.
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

	if let Some(completion) = completion.filter(|c| !c.failed() && !c.text.trim().is_empty()) {
		// A Node cannot read an unpinned attachment, so the files on the
		// Completion Message travel with it (#1521 decision 9). The Message
		// is written after settlement, so read the files it will own.
		let input = ConfirmedInput {
			thread: task.thread_id,
			message: completion.message_id,
			attachments: completion_attachments(&mut **tx, task.thread_id, &completion.attachments)
				.await?,
		};
		if host_return(store, tx, &mut team, &tenant, task, &holder, input).await? {
			team.persist_in(&mut **tx, card).await?;
			Box::pin(teams::complete_returned_members_of_thread(store, tx, card)).await?;
			return Ok(End::HostReturn);
		}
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
		format!("Completion Message {}.", c.message_id)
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
		last.map(|id| format!("Last Message {id}."))
			.unwrap_or_default()
	} else {
		String::new()
	};
	let reason = if completion.is_some_and(|c| !c.failed() && c.text.trim().is_empty()) {
		"ended without work_return and without a final message".to_owned()
	} else {
		// The ids come first, so a long detail cannot cut them off.
		format!("{holder} ended while holding work. {last} {detail}")
			.chars()
			.take(aidash_domain::goal::MAX_REASON_CHARACTERS)
			.collect()
	};
	let stop = format!("{holder} ended while holding work. See Task {}.", task.id);
	stops::stop_locked(
		tx,
		store,
		&tenant,
		card,
		conductor,
		&mut team,
		&stop,
		Some(task.id),
	)
	.await?;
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
			work_queues::deliver_notice_in(
				store,
				&mut **tx,
				conductor,
				&stop,
				format!("{TEAM_NOTICE_PREFIX}orphaned:{}", task.id),
				None,
				team.cause(),
			)
			.await?;
		}
	}
	Ok(End::Orphaned(reason))
}

/// Journal the Host Return and deliver its notices through the same path as
/// a settled Work Queue item. Returns whether no piece stayed with `holder`.
#[allow(clippy::too_many_arguments)]
async fn host_return(
	store: &Store,
	tx: &mut native::Transaction,
	team: &mut Saved,
	tenant: &str,
	task: &Task,
	holder: &str,
	input: ConfirmedInput,
) -> Result<bool> {
	let message = input.message;
	let reference = json!({"returned_by":"host","completion_message_id":message,
		"notice":"Ended without work_return; the host returned its last message."})
	.to_string();
	let max_rounds = crate::apps::identity::repositories::execution_settings::topology_max_rounds(
		&mut **tx, tenant,
	)
	.await?;
	let (event, notices) = team
		.append(
			&mut **tx,
			JournalChange::Routed(JournalRoute::HostReturned {
				from: holder.into(),
				text: reference,
				input,
				max_rounds: u64::from(max_rounds),
			}),
			format!("host-return:{message}"),
			Some(task.id),
			chrono::Utc::now(),
		)
		.await?;
	if matches!(event.change, JournalChange::Refused(_)) {
		return Ok(false);
	}
	// Each routable piece still reaches its receiver even if another piece
	// has no route. Any piece left behind fails the whole team.
	let delivered = !team.runtime.work.unfinished(holder);
	let producer =
		crate::apps::identity::models::AuthorizationExecution::source_run_for_task(
			&mut **tx, task.id,
		)
		.await?;
	for (index, notice) in notices.into_iter().enumerate() {
		teams::deliver_queue_notice(
			store,
			tx,
			team,
			notice,
			format!("{TEAM_NOTICE_PREFIX}host-return:{message}:{index}"),
			producer,
		)
		.await?;
	}
	Ok(delivered)
}

/// The files a Completion Message will own, in its own order.
async fn completion_attachments(
	tx: &mut dyn TransactionExecutor,
	thread: Uuid,
	ids: &[Uuid],
) -> Result<Vec<ConfirmedAttachment>> {
	if ids.is_empty() {
		return Ok(Vec::new());
	}
	let rows = native::query(
		&Query::select()
			.columns(["id", "sha256"].map(Alias::new))
			.from("channel_attachments")
			.and_where(Expr::col("thread_id").eq(Expr::value(thread)))
			.and_where(Expr::col("id").is_in(ids.iter().copied().map(Expr::value)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(tx)
	.await?;
	let mut found = BTreeMap::new();
	for row in &rows {
		let id: Uuid = row.try_get("id")?;
		let sha256: String = row.try_get("sha256")?;
		found.insert(id, sha256);
	}
	ids.iter()
		.map(|id| {
			let sha256 = found.get(id).cloned().ok_or_else(|| {
				Error::Invalid("Completion Message attachments are unavailable".into())
			})?;
			Ok(ConfirmedAttachment { id: *id, sha256 })
		})
		.collect()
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
