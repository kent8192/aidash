//! Settle held work in the same transaction as the holder's terminal Task
//! (ADR 0216). A finished holder's Completion Message goes on as a Host Return
//! when every destination is unambiguous; otherwise its work is Orphaned Work
//! and the team fails.
use super::*;
use crate::database::lock_order::LockMode;
use crate::{
	apps::execution::{models::RunInput, services::input_ledger::closing},
	store::Store,
};
use aidash_domain::agent_result::TeamNotice;
use aidash_domain::coordination::call::CallRefusal;
use aidash_domain::{
	Task, TaskStatus,
	deliverable::Completion,
	federation::execution::node_handoff::{ConfirmedAttachment, ConfirmedInput},
	run_input::TEAM_NOTICE_PREFIX,
	topology::journal::{Change as JournalChange, Route as JournalRoute},
};
use reinhardt::db::backends::TransactionExecutor;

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

/// Whether an External Agent seat still holds an Ask by ID. It answers each one by
/// its ID before it ends, so one that is left arrived meanwhile. Its closing text
/// belongs to other work and must not answer this Ask (ADR 0252 §3).
fn holds_keyed_ask(team: &Saved, seat: &str) -> bool {
	team.runtime
		.members
		.get(seat)
		.is_some_and(|member| member.external_agent.is_some())
		&& team
			.runtime
			.work
			.held_requests(seat)
			.iter()
			.any(|request| request.request_id.is_some())
}

/// [`holds_keyed_ask`] for the seat `run` works in, under the Card's head lock.
pub(crate) async fn seat_was_asked_again(
	tx: &mut dyn TransactionExecutor,
	card: Uuid,
	run: Uuid,
) -> Result<bool> {
	let Some(team) = super::journal::read(tx, card).await? else {
		return Ok(false);
	};
	Ok(team
		.runtime
		.members
		.iter()
		.any(|(seat, member)| member.run == Some(run) && holds_keyed_ask(&team, seat)))
}

#[derive(Debug)]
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

async fn lock_card_in_mode(
	tx: &mut native::Transaction,
	task: Uuid,
	mode: LockMode,
) -> Result<Option<LockedCard>> {
	let Some((card, thread_id, queue_item_root)) =
		native::query_as::<(Option<Uuid>, Uuid, Option<Uuid>)>(
			&Query::select()
				.expr_as(
					reinhardt::query::Func::coalesce(vec![
						Expr::col(("tasks", "node_handoff_card_id")).into(),
						Expr::col(("threads", "card_thread_id")).into(),
					]),
					Alias::new("card"),
				)
				.column(("tasks", "thread_id"))
				.column(("tasks", "work_queue_item_task_id"))
				.from("tasks")
				.inner_join(
					"threads",
					Expr::col(("threads", "id")).equals(("tasks", "thread_id")),
				)
				.and_where(Expr::col(("tasks", "id")).eq(Expr::value(task)))
				.to_string(PostgresQueryBuilder),
		)
		.columns(&["card", "thread_id", "work_queue_item_task_id"])
		.fetch_optional(&mut **tx)
		.await?
	else {
		return Ok(None);
	};
	// An Item Task running in the Card's own Thread has no `card_thread_id`,
	// so match `work_queues::settle_in_tx_inner` and lock the Card before
	// `finalization::task` takes `KeyShare` on that Thread row.
	let card = card.or_else(|| (queue_item_root == Some(task)).then_some(thread_id));
	let Some(card) = card else {
		return Ok(None);
	};
	let Some(tenant) = lock_card_thread_in_mode(tx, card, mode).await? else {
		return Ok(None);
	};
	let Some(team) = super::journal::read(&mut **tx, card).await? else {
		return Ok(None);
	};
	Ok(Some(LockedCard { card, tenant, team }))
}

/// Team tools and stops lock the Card before member Tasks and Runs. A
/// simultaneous cancellation must follow the same order, before any event.
pub(crate) async fn lock_card(
	tx: &mut native::Transaction,
	task: Uuid,
) -> Result<Option<LockedCard>> {
	lock_card_in_mode(tx, task, LockMode::Share).await
}

/// A successful Node completion routes its result under lock_open_root in
/// this same transaction. Take that mode first, before locking the Task,
/// because a later upgrade from SHARE is forbidden (ADR 0256).
pub(crate) async fn lock_card_for_node_return(
	tx: &mut native::Transaction,
	task: Uuid,
) -> Result<Option<LockedCard>> {
	lock_card_in_mode(tx, task, LockMode::NoKeyUpdate).await
}

/// Waits for the right to write the Card's team state (ADR 0222), then
/// shares the Card's Thread row so the Card cannot close meanwhile. Task
/// writes share it too (guard_conducted_task_write, execution 0315).
/// Settlement can be reached with another Run already held; a cycle through
/// that Run ends as a deadlock error, which the transaction owner retries.
///
/// What settles can go on to a member at once, and that checks the member's
/// authority. The policy is therefore held before the Card (ADR 0256).
pub(crate) async fn lock_card_thread(
	tx: &mut native::Transaction,
	card: Uuid,
) -> Result<Option<String>> {
	lock_card_thread_in_mode(tx, card, LockMode::Share).await
}

async fn lock_card_thread_in_mode(
	tx: &mut native::Transaction,
	card: Uuid,
	mode: LockMode,
) -> Result<Option<String>> {
	let Some(tenant) = crate::apps::workspaces::models::Thread::tenant_in(&mut **tx, card).await?
	else {
		return Ok(None);
	};
	crate::authorization::Authorization::hold(tx, &tenant).await?;
	if !crate::apps::execution::models::CardHead::lock_ordered(&mut **tx, card).await? {
		return Ok(None);
	}
	// A command of another Node already holds the member's Task. It takes the
	// Card without waiting, like the head above, and the Node is told to retry.
	crate::database::contention::row(
		"threads",
		card,
		crate::database::lock_order::late::scalar_optional(
			&mut **tx,
			crate::database::lock_order::LockResource::Threads,
			vec![crate::database::lock_order::LockKey::Uuid(card)],
			mode,
			Query::select()
				.column(Alias::new("tenant"))
				.from("threads")
				.and_where(Expr::col("id").eq(Expr::value(card)))
				.and_where(Expr::col("deleted_at").is_null())
				.to_owned(),
		),
	)
	.await
}

/// The Card whose team holds work `task`, run by `run`, so that ending the
/// Run must settle it: the Node work or the unfinished member seat that
/// [`ended`] looks for. Such an end goes to the Card Writer (ADR 0222).
///
/// Reads the team without the Card's lock. The answer only routes the end:
/// the Card Writer and the synchronous path both settle under the lock, so a
/// change in between is still settled correctly.
pub(crate) async fn settling_card(
	tx: &mut dyn TransactionExecutor,
	task: Uuid,
	run: Uuid,
) -> Result<Option<Uuid>> {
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
	let Some(team) = super::journal::read(tx, card).await? else {
		return Ok(None);
	};
	let runtime = &team.runtime;
	if runtime.conductor.is_none() || runtime.stopped.is_some() {
		return Ok(None);
	}
	let holds = if runtime.node_tasks.contains_key(&task) {
		runtime.work.holds_node_work(task) && !team.state.has_unconfirmed_node_stop(task)
	} else {
		runtime.members.iter().any(|(seat, member)| {
			member.task == task && member.run == Some(run) && runtime.work.unfinished(seat)
		})
	};
	Ok(holds.then_some(card))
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
	// Stop::Orphaned removes the Node binding before the wake below.
	let node_holder = team.runtime.node_tasks.get(&task.id);
	let holder = if let Some(seat) = node_holder {
		// Requested stops belong to reconciliation. A successful Node
		// completion returns through the Home's answer_node path.
		if team.state.has_unconfirmed_node_stop(task.id)
			|| !team.runtime.work.holds_node_work(task.id)
			|| completion.is_some_and(|c| !c.failed() && !c.text.trim().is_empty())
		{
			return Ok(End::Completion);
		}
		seat.clone()
	} else if let Some((seat, _)) = team.runtime.members.iter().find(|(seat, member)| {
		member.task == task.id && member.run == run && team.runtime.work.unfinished(seat)
	}) {
		// A Task completion can precede RunEnded. Consult the outstanding
		// Ask itself in either order. A failed holder still orphans its work.
		if failure.is_none()
			&& completion.is_none_or(|c| !c.failed())
			&& !matches!(
				task.status,
				TaskStatus::Cancelled | TaskStatus::Failed | TaskStatus::Abandoned
			) && !team.state.work.waiting_for(seat).is_empty()
		{
			return Ok(End::Completion);
		}
		seat.clone()
	} else {
		return Ok(End::Completion);
	};

	let wake_for_node = node_holder.is_some();
	if completion.is_some_and(|c| !c.failed()) && holds_keyed_ask(&team, &holder) {
		return Err(Error::Conflict(
			"another Ask arrived while the External Agent seat ended".into(),
		));
	}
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
	if wake_for_node {
		let receiver = RunInput::read_run(&mut **tx, conductor).await?;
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
				&[TeamNotice::TaskOrphaned {
					task: task.id,
					holder: holder.to_string(),
				}
				.into()],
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
	let max_rounds = crate::apps::identity::repositories::execution_settings::topology_max_rounds(
		&mut **tx, tenant,
	)
	.await?;
	let (event, notices) = team
		.append(
			&mut **tx,
			JournalChange::Routed(JournalRoute::HostReturned {
				from: holder.into(),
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
	let producer = crate::apps::identity::models::AuthorizationExecution::source_run_for_task(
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
				Error::ToolRefused(CallRefusal::CompletionAttachmentsUnavailable.refused())
			})?;
			Ok(ConfirmedAttachment { id: *id, sha256 })
		})
		.collect()
}

pub(crate) async fn could_not(
	tx: &mut dyn TransactionExecutor,
	task: &mut Task,
	detail: Option<String>,
) -> Result<()> {
	let outcome = aidash_domain::goal::TaskOutcome::CouldNot;
	crate::database::lock_order::execute_update_for_mode(
		tx,
		crate::database::lock_order::LockResource::Tasks,
		vec![crate::database::lock_order::LockKey::Uuid(task.id)],
		crate::database::lock_order::LockMode::NoKeyUpdate,
		true,
		|update| {
			update
				.value("outcome", outcome.as_str())
				.value("outcome_reason", detail.clone())
				.and_where(Expr::col("id").eq(Expr::value(task.id)));
		},
	)
	.await?;
	task.outcome = Some(outcome);
	task.outcome_reason = detail;
	Ok(())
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
		crate::database::lock_order::execute_update_for_mode(
			&mut **tx,
			crate::database::lock_order::LockResource::Tasks,
			vec![crate::database::lock_order::LockKey::Uuid(task.id)],
			crate::database::lock_order::LockMode::NoKeyUpdate,
			true,
			|update| {
				update
					.value("outcome_reason", reason.clone())
					.and_where(Expr::col("id").eq(Expr::value(task.id)));
			},
		)
		.await?;
		task.outcome_reason = Some(reason);
	}
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::apps::execution::test_database::{DatabaseFixture, database};
	use crate::database::fixture::PoolFixture as _;
	use aidash_domain::{
		RunControl,
		nodes::DeploymentId,
		registry::EntityRef,
		subnodes::{Allowance, SubnodeId},
		tenancy::TenantName,
		topology::{
			self,
			journal::{AppliedTopology, ParticipantBinding},
		},
	};
	use serde_json::json;
	use std::collections::BTreeMap;

	fn two_worker_doc() -> aidash_domain::topology::Topology {
		let raw = json!({
			"participants": [
				{"id": "lead", "agent": "worker@1.0.0", "why": "Leads"},
				{"id": "holder", "agent": "worker@1.0.0", "why": "Holds piece"},
				{"id": "peer", "agent": "worker@1.0.0", "why": "Sibling peer"}
			],
			"threads": [
				{
					"id": "lead-holder",
					"participants": ["lead", "holder"],
					"writers": ["lead", "holder"],
					"ask": [["lead", "holder"]],
					"pass": [],
					"why": "Lead asks the holder"
				},
				{
					"id": "holder-peer",
					"participants": ["holder", "peer"],
					"writers": ["holder", "peer"],
					"ask": [["holder", "peer"]],
					"pass": [],
					"why": "Holder asks the peer"
				},
				{
					"id": "lead-peer",
					"participants": ["lead", "peer"],
					"writers": ["lead", "peer"],
					"ask": [["lead", "peer"]],
					"pass": [],
					"why": "Lead asks the peer"
				}
			],
			"entry_points": ["lead"],
			"exit_points": ["lead"],
			"why_entry_exit": "Lead owns"
		});
		topology::parse(&raw.to_string(), &topology::ALL_PARTICIPANTS).unwrap()
	}

	fn test_entry(kind: &str, id: &str, config: serde_json::Value) -> crate::registry::Entry {
		serde_json::from_value(json!({
			"id": id,
			"version": "1.0.0",
			"kind": kind,
			"name": {"en": id, "ja": id},
			"description": {"en": "test fixture"},
			"capabilities": ["web.search"],
			"languages": ["en"],
			"config": config
		}))
		.unwrap()
	}

	async fn seed_agent(store: &Store) -> crate::registry::Entry {
		let acme = TenantName::new("acme").unwrap();
		let registry =
			crate::registry::Registry::new(store.pool.clone(), &store.deployment).unwrap();
		crate::database::test_root(async |outside| {
			registry
				.register(
					outside,
					&acme,
					test_entry(
						"model",
						"model",
						json!({
							"provider": "openai_compatible",
							"model_id": "fixture",
							"endpoint": "http://127.0.0.1:9999/v1",
							"context_window": 128000,
							"provider_max_output_tokens": 4096,
							"modalities": ["text"],
							"cost": {}
						}),
					),
				)
				.await
		})
		.await
		.unwrap();
		crate::database::test_root(async |outside| {
			registry
				.register(
					outside,
					&acme,
					test_entry(
						"agent",
						"worker",
						json!({
							"model": {"id": "model", "version": "1.0.0"},
							"instructions": "Work",
							"bindings": [],
							"remove_default": []
						}),
					),
				)
				.await
		})
		.await
		.unwrap()
	}

	#[rstest::rstest]
	#[tokio::test]
	async fn orphaned_node_wakes_the_conductor_after_its_binding_is_removed(
		#[future] database: DatabaseFixture,
	) {
		let database = database.await;
		database.tenant("acme").await;
		let pool = database.connection.clone().into_postgres().unwrap();
		let store = Store::from_pool(pool, DeploymentId::parse("aidash://journal").unwrap())
			.await
			.unwrap()
			.with_cache_salt(Some(crate::tenant_roots::cache_salt()));
		let scope = crate::tenant_roots::tenant_scope(&store, "acme").await;
		let agent = seed_agent(&store).await;
		let card = store
			.create_thread(&scope, "alice", "Node orphan")
			.await
			.unwrap();
		let new_task = |name: &str| crate::domain::NewTask {
			task_model: None,
			title: name.into(),
			description: name.into(),
			goal: None,
			requirements: json!({}),
			dependencies: vec![],
			parent_id: None,
		};
		let root = store
			.create_task(&scope, card.id, &new_task("root"), "alice", None)
			.await
			.unwrap();
		let conductor = crate::tenant_roots::local_run(&store, &scope, &root, &agent).await;
		let delegated = store
			.create_task(&scope, card.id, &new_task("peer"), "alice", None)
			.await
			.unwrap();
		let doc = topology::decode(
			&json!({
				"participants":[{"id":"peer","node":"aidash://peer/brave-otter-k3m9q2xa","why":"review"}],
				"threads":[], "entry_points":["peer"], "exit_points":["peer"], "why_entry_exit":"review"
			})
			.to_string(),
		)
		.unwrap();
		let mut tx = store.pool.begin(&scope).await.unwrap();
		let mut team = Saved {
			document: doc.clone(),
			revision: 1,
			subnode: None,
			stream: Some(journal::stream(&mut *tx, card.id).await.unwrap()),
			state: Default::default(),
			pending_stop_effects: false,
			runtime: teams::Runtime::default(),
		};
		team.change(
			&mut *tx,
			JournalChange::TopologyApplied(Box::new(AppliedTopology {
				document: doc,
				conductor: conductor.id,
				links: Default::default(),
				limits: Default::default(),
				bindings: Default::default(),
				confirmed_inputs: Default::default(),
			})),
			"apply".into(),
		)
		.await
		.unwrap();
		team.change(
			&mut *tx,
			JournalChange::Routed(JournalRoute::HandedOff {
				text: "Review".into(),
			}),
			"handoff".into(),
		)
		.await
		.unwrap();
		team.change(
			&mut *tx,
			JournalChange::Routed(JournalRoute::NodeBound {
				participant: "peer".into(),
				task: delegated.id,
				queue_key: None,
			}),
			"bind".into(),
		)
		.await
		.unwrap();
		crate::database::lock_order::execute_update_for_mode(
			&mut *tx,
			crate::database::lock_order::LockResource::Tasks,
			vec![crate::database::lock_order::LockKey::Uuid(delegated.id)],
			crate::database::lock_order::LockMode::NoKeyUpdate,
			true,
			|update| {
				update
					.value("node_handoff_card_id", card.id)
					.and_where(Expr::col("id").eq(Expr::value(delegated.id)));
			},
		)
		.await
		.unwrap();
		let locked = lock_card(&mut tx, delegated.id).await.unwrap();
		let end = ended(
			&store,
			&mut tx,
			locked,
			&delegated,
			None,
			None,
			Some("peer failed"),
		)
		.await
		.unwrap();
		assert!(matches!(end, End::Orphaned(_)), "{end:?}");
		let stopped = journal::read(&mut *tx, card.id).await.unwrap().unwrap();
		assert_eq!(stopped.state.orphaned_by, Some(delegated.id));
		assert!(stopped.state.node_tasks.is_empty());
		let notices = RunInput::for_run(&mut *tx, conductor.id).await.unwrap();
		assert!(notices.iter().any(|notice| notice.wakes_team()
			&& notice.content.contains("peer ended while holding work")
			&& notice.content.contains(&delegated.id.to_string())));
		tx.commit().await.unwrap();
	}

	#[rstest::rstest]
	#[tokio::test]
	async fn waiting_for_reply_run_end_skips_host_return_and_orphaned_work_for_peers(
		#[future] database: DatabaseFixture,
	) {
		let database = database.await;
		database.tenant("acme").await;
		let pool = database.connection.clone().into_postgres().unwrap();
		let store = Store::from_pool(pool, DeploymentId::parse("aidash://journal").unwrap())
			.await
			.unwrap()
			.with_cache_salt(Some(crate::tenant_roots::cache_salt()));
		let scope = crate::tenant_roots::tenant_scope(&store, "acme").await;
		let agent = seed_agent(&store).await;

		let card = store
			.create_thread(&scope, "alice", "Waiting for reply #1557")
			.await
			.unwrap();
		let child_thread = store
			.create_thread(&scope, "alice", "Member thread")
			.await
			.unwrap();

		let new_task = |title: &str| crate::domain::NewTask {
			task_model: None,
			title: title.into(),
			description: title.into(),
			goal: None,
			requirements: json!({}),
			dependencies: vec![],
			parent_id: None,
		};
		let lead_task = store
			.create_task(&scope, child_thread.id, &new_task("lead"), "alice", None)
			.await
			.unwrap();
		let holder_task = store
			.create_task(&scope, child_thread.id, &new_task("holder"), "alice", None)
			.await
			.unwrap();
		let peer_task = store
			.create_task(&scope, child_thread.id, &new_task("peer"), "alice", None)
			.await
			.unwrap();

		let lead_run = crate::tenant_roots::local_run(&store, &scope, &lead_task, &agent).await;
		let holder_run = crate::tenant_roots::local_run(&store, &scope, &holder_task, &agent).await;
		let peer_run = crate::tenant_roots::local_run(&store, &scope, &peer_task, &agent).await;

		let doc = two_worker_doc();
		let stream = crate::apps::execution::models::subnode_journal::Stream {
			tenant: "acme".into(),
			node: card.node.to_string(),
			card: card.id,
			subnode: card.id,
		};
		let binding = ParticipantBinding {
			agent: EntityRef {
				id: "worker".into(),
				version: "1.0.0".into(),
			},
			model: None,
			allowance: Allowance::default(),
			role_prompt: None,
			external_agent: None,
		};

		let mut tx = store.pool.begin(&scope).await.unwrap();
		crate::database::lock_order::execute_update_for_mode(
			&mut *tx,
			crate::database::lock_order::LockResource::Threads,
			vec![crate::database::lock_order::LockKey::Uuid(child_thread.id)],
			crate::database::lock_order::LockMode::NoKeyUpdate,
			true,
			|update| {
				update
					.value("card_thread_id", card.id)
					.and_where(Expr::col("id").eq(Expr::value(child_thread.id)));
			},
		)
		.await
		.unwrap();
		for tid in crate::database::lock_order::SortedIds::new([
			lead_task.id,
			holder_task.id,
			peer_task.id,
		])
		.iter()
		.copied()
		{
			crate::database::lock_order::execute_update_for_mode(
				&mut *tx,
				crate::database::lock_order::LockResource::Tasks,
				vec![crate::database::lock_order::LockKey::Uuid(tid)],
				crate::database::lock_order::LockMode::NoKeyUpdate,
				true,
				|update| {
					update
						.value("status", TaskStatus::Running.as_str())
						.value("owner", "alice")
						.and_where(Expr::col("id").eq(Expr::value(tid)));
				},
			)
			.await
			.unwrap();
		}

		let mut team = Saved {
			document: doc.clone(),
			revision: 1,
			subnode: Some(SubnodeId(card.id)),
			stream: Some(stream),
			state: Default::default(),
			pending_stop_effects: false,
			runtime: teams::Runtime::default(),
		};
		team.append_in(
			&store,
			&mut *tx,
			JournalChange::TopologyApplied(Box::new(AppliedTopology {
				document: doc,
				conductor: lead_run.id,
				links: BTreeMap::from([
					("lead".into(), lead_task.id),
					("holder".into(), holder_task.id),
					("peer".into(), peer_task.id),
				]),
				limits: BTreeMap::new(),
				bindings: BTreeMap::from([
					("lead".into(), binding.clone()),
					("holder".into(), binding.clone()),
					("peer".into(), binding),
				]),
				confirmed_inputs: Default::default(),
			})),
			"topo-1".into(),
			None,
			chrono::Utc::now(),
		)
		.await
		.unwrap();
		// Links name each seat's Task; the seats join the Team as the Conductor
		// records them.
		for (name, task) in [
			("lead", lead_task.id),
			("holder", holder_task.id),
			("peer", peer_task.id),
		] {
			team.append_in(
				&store,
				&mut *tx,
				JournalChange::ParticipantJoined {
					participant: name.into(),
					task,
				},
				format!("join-{name}"),
				None,
				chrono::Utc::now(),
			)
			.await
			.unwrap();
		}
		for (name, run_id) in [("holder", holder_run.id), ("peer", peer_run.id)] {
			team.append_in(
				&store,
				&mut *tx,
				JournalChange::RunBound {
					participant: name.into(),
					run: run_id,
				},
				format!("bind-{name}"),
				None,
				chrono::Utc::now(),
			)
			.await
			.unwrap();
		}
		// The entry receives the Card's work before it can ask for help.
		team.append_in(
			&store,
			&mut *tx,
			JournalChange::Routed(JournalRoute::HandedOff {
				text: "Start".into(),
			}),
			"handoff".into(),
			None,
			chrono::Utc::now(),
		)
		.await
		.map(|(event, _)| {
			assert!(
				!matches!(event.change, JournalChange::Refused(_)),
				"{:?}",
				event.change
			)
		})
		.unwrap();
		team.append_in(
			&store,
			&mut *tx,
			JournalChange::Routed(JournalRoute::Asked {
				request_id: None,
				from: "lead".into(),
				thread: "lead-holder".into(),
				to: "holder".into(),
				text: "Handle piece".into(),
			}),
			"ask-holder".into(),
			Some(lead_task.id),
			chrono::Utc::now(),
		)
		.await
		.unwrap();
		team.append_in(
			&store,
			&mut *tx,
			JournalChange::Routed(JournalRoute::Asked {
				request_id: None,
				from: "holder".into(),
				thread: "holder-peer".into(),
				to: "peer".into(),
				text: "Check detail".into(),
			}),
			"ask-peer".into(),
			Some(holder_task.id),
			chrono::Utc::now(),
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();

		let mut tx = store.pool.begin(&scope).await.unwrap();
		// Task settlement normally precedes the terminal phase write.
		let locked = lock_card(&mut tx, holder_task.id).await.unwrap().unwrap();
		assert!(!locked.team.state.members["holder"].run_ended);
		let updated_holder = goals::task(&mut *tx, holder_task.id, false).await.unwrap();
		let completion =
			Completion::new(holder_task.id, "asked", "Waiting for review".into(), None);
		let early = ended(
			&store,
			&mut tx,
			Some(locked),
			&updated_holder,
			Some(holder_run.id),
			Some(&completion),
			None,
		)
		.await
		.unwrap();
		assert!(matches!(early, End::Completion), "{early:?}");

		// End the child-thread Run with an open Ask, then read the Card
		// through settlement's normal lock and replay path (#1557).
		super::journal::record_run_ended_in(
			&mut *tx,
			holder_run.id,
			holder_task.id,
			aidash_domain::RunPhase::Completed,
		)
		.await
		.unwrap();
		let locked = lock_card(&mut tx, holder_task.id)
			.await
			.unwrap()
			.expect("locked card");
		let holder = &locked.team.state.members["holder"];
		assert!(holder.run_ended);
		assert!(holder.waiting_for_reply);
		assert_eq!(locked.team.state.work.waiting_for("holder"), ["peer"]);
		let end = ended(
			&store,
			&mut tx,
			Some(locked),
			&updated_holder,
			Some(holder_run.id),
			None,
			None,
		)
		.await
		.unwrap();
		assert!(matches!(end, End::Completion));

		let reloaded = super::journal::read(&mut *tx, card.id)
			.await
			.unwrap()
			.unwrap();
		assert!(reloaded.state.stopped.is_none());
		assert!(reloaded.state.members["holder"].waiting_for_reply);
		assert!(!reloaded.state.finished());
		assert_eq!(
			goals::task(&mut *tx, peer_task.id, false)
				.await
				.unwrap()
				.status,
			TaskStatus::Running
		);
		assert_ne!(
			RunInput::locked_run(&mut *tx, peer_run.id)
				.await
				.unwrap()
				.control,
			RunControl::Cancelled
		);
		tx.commit().await.unwrap();
	}

	#[rstest::rstest]
	#[case(None, false, false)]
	#[case(
		Some(aidash_domain::ControlSource::DeploymentAdministrator),
		false,
		false
	)]
	#[case(Some(aidash_domain::ControlSource::Tenant), false, false)]
	#[case(Some(aidash_domain::ControlSource::System), false, false)]
	#[case(
		Some(aidash_domain::ControlSource::DeploymentAdministrator),
		true,
		true
	)]
	#[case(Some(aidash_domain::ControlSource::Tenant), true, true)]
	#[case(Some(aidash_domain::ControlSource::Tenant), true, false)]
	#[tokio::test]
	async fn orphaned_work_stop_effects_cancel_peers_leaving_orphan_untouched(
		#[future] database: DatabaseFixture,
		#[case] pause: Option<aidash_domain::ControlSource>,
		#[case] team_stop: bool,
		#[case] parent: bool,
	) {
		let database = database.await;
		database.tenant("acme").await;
		let pool = database.connection.clone().into_postgres().unwrap();
		let store = Store::from_pool(pool, DeploymentId::parse("aidash://journal").unwrap())
			.await
			.unwrap()
			.with_cache_salt(Some(crate::tenant_roots::cache_salt()));
		let scope = crate::tenant_roots::tenant_scope(&store, "acme").await;
		let agent = seed_agent(&store).await;

		let card = store
			.create_thread(&scope, "alice", "Orphaned stop effects #1524")
			.await
			.unwrap();
		let child_thread = store
			.create_thread(&scope, "alice", "Member thread")
			.await
			.unwrap();

		let new_task = |title: &str| crate::domain::NewTask {
			task_model: None,
			title: title.into(),
			description: title.into(),
			goal: None,
			requirements: json!({}),
			dependencies: vec![],
			parent_id: None,
		};
		let lead_task = store
			.create_task(&scope, child_thread.id, &new_task("lead"), "alice", None)
			.await
			.unwrap();
		let holder_task = store
			.create_task(&scope, child_thread.id, &new_task("holder"), "alice", None)
			.await
			.unwrap();
		let peer_task = store
			.create_task(&scope, child_thread.id, &new_task("peer"), "alice", None)
			.await
			.unwrap();

		let lead_run = crate::tenant_roots::local_run(&store, &scope, &lead_task, &agent).await;
		let holder_run = crate::tenant_roots::local_run(&store, &scope, &holder_task, &agent).await;
		let peer_run = crate::tenant_roots::local_run(&store, &scope, &peer_task, &agent).await;

		let earlier = store
			.create_task(
				&scope,
				child_thread.id,
				&new_task("prior peer"),
				"alice",
				None,
			)
			.await
			.unwrap();
		let prior_run = crate::tenant_roots::local_run(&store, &scope, &earlier, &agent).await;
		let doc = two_worker_doc();
		let stream = crate::apps::execution::models::subnode_journal::Stream {
			tenant: "acme".into(),
			node: card.node.to_string(),
			card: card.id,
			subnode: card.id,
		};
		let binding = ParticipantBinding {
			agent: EntityRef {
				id: "worker".into(),
				version: "1.0.0".into(),
			},
			model: None,
			allowance: Allowance::default(),
			role_prompt: None,
			external_agent: None,
		};

		let mut tx = store.pool.begin(&scope).await.unwrap();
		crate::database::lock_order::execute_update_for_mode(
			&mut *tx,
			crate::database::lock_order::LockResource::Threads,
			vec![crate::database::lock_order::LockKey::Uuid(child_thread.id)],
			crate::database::lock_order::LockMode::NoKeyUpdate,
			true,
			|update| {
				update
					.value("card_thread_id", card.id)
					.and_where(Expr::col("id").eq(Expr::value(child_thread.id)));
			},
		)
		.await
		.unwrap();
		for tid in crate::database::lock_order::SortedIds::new([
			lead_task.id,
			holder_task.id,
			peer_task.id,
		])
		.iter()
		.copied()
		{
			crate::database::lock_order::execute_update_for_mode(
				&mut *tx,
				crate::database::lock_order::LockResource::Tasks,
				vec![crate::database::lock_order::LockKey::Uuid(tid)],
				crate::database::lock_order::LockMode::NoKeyUpdate,
				true,
				|update| {
					update
						.value("status", TaskStatus::Running.as_str())
						.value("owner", "alice")
						.and_where(Expr::col("id").eq(Expr::value(tid)));
				},
			)
			.await
			.unwrap();
		}

		let mut team = Saved {
			document: doc.clone(),
			revision: 1,
			subnode: Some(SubnodeId(card.id)),
			stream: Some(stream),
			state: Default::default(),
			pending_stop_effects: false,
			runtime: teams::Runtime::default(),
		};
		team.append_in(
			&store,
			&mut *tx,
			JournalChange::TopologyApplied(Box::new(AppliedTopology {
				document: doc,
				conductor: lead_run.id,
				links: BTreeMap::from([
					("lead".into(), lead_task.id),
					("holder".into(), holder_task.id),
					("peer".into(), earlier.id),
				]),
				limits: BTreeMap::new(),
				bindings: BTreeMap::from([
					("lead".into(), binding.clone()),
					("holder".into(), binding.clone()),
					("peer".into(), binding),
				]),
				confirmed_inputs: Default::default(),
			})),
			"topo-1".into(),
			None,
			chrono::Utc::now(),
		)
		.await
		.map(|(event, _)| {
			assert!(
				!matches!(
					event.change,
					aidash_domain::topology::journal::Change::Refused(_)
				),
				"{:?}",
				event.change
			)
		})
		.unwrap();
		// Links name each seat's Task; the seats join the Team as the Conductor
		// records them.
		for (name, task) in [
			("lead", lead_task.id),
			("holder", holder_task.id),
			("peer", earlier.id),
		] {
			team.append_in(
				&store,
				&mut *tx,
				JournalChange::ParticipantJoined {
					participant: name.into(),
					task,
				},
				format!("join-{name}"),
				None,
				chrono::Utc::now(),
			)
			.await
			.map(|(event, _)| {
				assert!(
					!matches!(
						event.change,
						aidash_domain::topology::journal::Change::Refused(_)
					),
					"{:?}",
					event.change
				)
			})
			.unwrap();
		}
		for (name, run_id) in [("holder", holder_run.id), ("peer", prior_run.id)] {
			team.append_in(
				&store,
				&mut *tx,
				JournalChange::RunBound {
					participant: name.into(),
					run: run_id,
				},
				format!("bind-{name}"),
				None,
				chrono::Utc::now(),
			)
			.await
			.map(|(event, _)| {
				assert!(
					!matches!(
						event.change,
						aidash_domain::topology::journal::Change::Refused(_)
					),
					"{:?}",
					event.change
				)
			})
			.unwrap();
		}
		// This previous Run no longer appears in the current member map.
		team.change(
			&mut *tx,
			JournalChange::MemberRestarted {
				participant: "peer".into(),
				previous: earlier.id,
				task: peer_task.id,
				run: peer_run.id,
			},
			"restart-peer".into(),
		)
		.await
		.unwrap();
		// The entry receives the Card's work before it can ask for help.
		team.append_in(
			&store,
			&mut *tx,
			JournalChange::Routed(JournalRoute::HandedOff {
				text: "Start".into(),
			}),
			"handoff".into(),
			None,
			chrono::Utc::now(),
		)
		.await
		.map(|(event, _)| {
			assert!(
				!matches!(event.change, JournalChange::Refused(_)),
				"{:?}",
				event.change
			)
		})
		.unwrap();
		team.append_in(
			&store,
			&mut *tx,
			JournalChange::Routed(JournalRoute::Asked {
				request_id: None,
				from: "lead".into(),
				thread: "lead-holder".into(),
				to: "holder".into(),
				text: "Handle piece".into(),
			}),
			"ask-holder".into(),
			Some(lead_task.id),
			chrono::Utc::now(),
		)
		.await
		.map(|(event, _)| {
			assert!(
				!matches!(
					event.change,
					aidash_domain::topology::journal::Change::Refused(_)
				),
				"{:?}",
				event.change
			)
		})
		.unwrap();
		tx.commit().await.unwrap();

		// A nested completion waits its turn for the actual Card (ADR 0222),
		// both before and after this owner has published an event.
		let mut holder = store.pool.begin(&scope).await.unwrap();
		assert!(
			lock_card(&mut holder, peer_task.id)
				.await
				.unwrap()
				.is_some()
		);
		for after_event in [false, true] {
			let mut owner = store.pool.begin(&scope).await.unwrap();
			if after_event {
				store
					.event(
						&mut owner,
						Some(child_thread.id),
						"task.updated",
						json!({"task":holder_task}),
					)
					.await
					.unwrap();
			}
			owner.savepoint("nested_completion").await.unwrap();
			let key = "finish-holder";
			let completion = Completion::new(holder_task.id, key, "Done".into(), None);
			// Bound the wait so the owner's connection stays usable.
			native::query("SET LOCAL lock_timeout = '300ms'")
				.execute(&mut *owner)
				.await
				.unwrap();
			let started = std::time::Instant::now();
			let error = tokio::time::timeout(
				std::time::Duration::from_secs(5),
				Box::pin(store.complete_in(
					&mut owner,
					holder_task.id,
					"alice",
					key,
					&completion,
					crate::store::Publication::by(holder_run.id, false),
					None,
					&[],
				)),
			)
			.await
			.expect("the lock timeout ends the wait")
			.unwrap_err();
			assert!(error.has_database_code("55P03"), "{error:?}");
			assert!(
				started.elapsed() >= std::time::Duration::from_millis(250),
				"refused without waiting for the Card: {error:?}"
			);
			owner
				.rollback_to_savepoint("nested_completion")
				.await
				.unwrap();
			owner.rollback().await.unwrap();
		}
		holder.rollback().await.unwrap();

		if let Some(source) = pause {
			let mut tx = store.pool.begin(&scope).await.unwrap();
			store
				.control_one_in_as(
					&mut *tx,
					peer_run.id,
					aidash_domain::RunControlAction::Pause,
					source,
				)
				.await
				.unwrap();
			tx.commit().await.unwrap();
			let mut check = store.pool.begin(&scope).await.unwrap();
			assert!(matches!(
				super::super::teams::require_replaceable(&mut *check, peer_run.id).await,
				Err(crate::Error::Conflict(_))
			));
			check.rollback().await.unwrap();
		}
		let mut tx = store.pool.begin(&scope).await.unwrap();
		let locked = lock_card(&mut tx, holder_task.id)
			.await
			.unwrap()
			.expect("locked card");
		let updated_holder = goals::task(&mut *tx, holder_task.id, false).await.unwrap();

		if team_stop {
			let mut saved = super::journal::read(&mut *tx, card.id)
				.await
				.unwrap()
				.unwrap();
			stops::stop_locked(
				&mut tx,
				&store,
				"acme",
				card.id,
				lead_run.id,
				&mut saved,
				"team stop",
				None,
			)
			.await
			.unwrap();
		} else {
			let end = ended(
				&store,
				&mut tx,
				Some(locked),
				&updated_holder,
				Some(holder_run.id),
				None,
				Some("crashed"),
			)
			.await
			.unwrap();
			assert!(matches!(end, End::Orphaned(_)), "{end:?}");
		}
		let reloaded = super::journal::read(&mut *tx, card.id)
			.await
			.unwrap()
			.unwrap();
		assert!(reloaded.state.stopped.is_some());
		assert_eq!(
			reloaded.state.orphaned_by,
			(!team_stop).then_some(holder_task.id)
		);
		assert_eq!(
			reloaded.state.has_unconfirmed_run_end(peer_run.id),
			pause.is_none()
		);
		assert_eq!(
			reloaded
				.state
				.deferred_stops
				.awaiting_human
				.contains_key(&peer_run.id),
			pause.is_some()
		);
		let unended = stops::unended_runs(&mut *tx, &reloaded).await.unwrap();
		assert!(unended.contains(&prior_run.id), "{unended:?}");
		assert!(unended.contains(&peer_run.id), "{unended:?}");
		assert!(!reloaded.state.is_stop_settled());
		assert!(!reloaded.state.finished());
		assert_eq!(
			goals::task(&mut *tx, peer_task.id, false)
				.await
				.unwrap()
				.status,
			if pause.is_some() {
				TaskStatus::Running
			} else {
				TaskStatus::Cancelled
			}
		);
		assert_eq!(
			RunInput::locked_run(&mut *tx, peer_run.id)
				.await
				.unwrap()
				.control,
			if pause.is_some() {
				RunControl::Paused
			} else {
				RunControl::Cancelled
			}
		);
		assert_eq!(
			goals::task(&mut *tx, holder_task.id, false)
				.await
				.unwrap()
				.status,
			if team_stop {
				TaskStatus::Cancelled
			} else {
				TaskStatus::Running
			},
			"Stop::Orphaned must not cancel the orphaned holder Task itself"
		);
		tx.commit().await.unwrap();
		if let Some(source) = pause {
			use super::journal::reconcile::{reconcile_subnode, tests::test_federation};
			let fed = test_federation(store.clone());
			crate::database::test_root(async |outside| {
				reconcile_subnode(outside, &fed, &scope, card.id).await
			})
			.await
			.unwrap();
			assert_eq!(
				crate::database::test_root(async |outside| store
					.run(outside, &scope, peer_run.id)
					.await)
				.await
				.unwrap()
				.control,
				RunControl::Paused
			);
			if parent {
				let mut tx = store.pool.begin(&scope).await.unwrap();
				stops::stop_thread_and_planned_subnodes(
					&mut *tx,
					&store,
					card.id,
					"human cancelled",
					"cancel-parent",
				)
				.await
				.unwrap();
				tx.commit().await.unwrap();
			} else {
				store
					.control(&scope, peer_run.id, aidash_domain::RunControlAction::Resume)
					.await
					.unwrap();
			}
			crate::database::test_root(async |outside| {
				reconcile_subnode(outside, &fed, &scope, card.id).await
			})
			.await
			.unwrap();
			let preserve =
				parent && source == aidash_domain::ControlSource::DeploymentAdministrator;
			assert_eq!(
				crate::database::test_root(async |outside| store
					.run(outside, &scope, peer_run.id)
					.await)
				.await
				.unwrap()
				.control,
				if preserve {
					RunControl::Paused
				} else {
					RunControl::Cancelled
				}
			);
			assert_eq!(
				crate::database::test_root(async |outside| store
					.task(outside, &scope, peer_task.id)
					.await)
				.await
				.unwrap()
				.status,
				if preserve {
					TaskStatus::Running
				} else {
					TaskStatus::Cancelled
				}
			);
		}
	}
}
