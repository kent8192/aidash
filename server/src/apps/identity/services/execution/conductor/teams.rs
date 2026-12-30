//! Apply Subnode Journal decisions and deliver their notices to the recipients.
use super::entry_inputs::PlanInputsSpec;
use super::*;
use crate::apps::execution::models::RunInput;
use crate::apps::execution::models::subnodes::{SubnodeOperationReceipt, SubnodeRecord};
use crate::apps::workspaces::models::Publisher;
use crate::apps::workspaces::models::{ChannelAttachment, Message};
use aidash_domain::agent_result::{
	DeferredExchange, ExchangedFile, NoticeText, Notify, TeamNotice, render_quoted, render_texts,
};
use aidash_domain::coordination::call::CallRefusal;
use aidash_domain::coordination::team::TeamToolRefusal;
use aidash_domain::topology::{
	EntryPoint,
	journal::{AppliedTopology, Change as JournalChange, ParticipantBinding, Route},
};
use aidash_domain::{
	HandoffOutcome, Task, TeamActionOutcome, ToolContinuation, ToolOutcome, WorkReturnOutcome,
	agent_result::PART_COMMITTED,
	coordination,
	federation::execution::node_handoff::ConfirmedInput,
	role_prompts::{Participant as RoleSeat, Pinned as RolePrompt, Position},
	tool::ReceiptRefusal,
	topology::team::{Notice, NoticePart, Work},
};
use reinhardt::db::orm::Model as _;
use std::collections::BTreeSet;

#[derive(Default, Serialize, Deserialize)]
pub(crate) struct Runtime {
	pub members: BTreeMap<String, Member>,
	/// Persistent downstream members (e.g. Collectors) removed by a Topology edit while
	/// active Work Queue items still depend on them; kept alive until those items drain.
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	pub draining_members: BTreeMap<String, Member>,
	#[serde(default)]
	pub allowances: BTreeMap<String, Allowance>,
	/// The model chosen for each seat whose Agent names none; queued items
	/// start with it as well (ADR 0192).
	#[serde(default)]
	pub models: BTreeMap<String, TaskModel>,
	#[serde(default)]
	pub node_tasks: BTreeMap<Uuid, String>,
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	pub(super) pending_nodes: BTreeMap<String, work_queues::PendingNode>,
	pub links: BTreeMap<String, Uuid>,
	pub(crate) work: Work,
	pub(super) conductor: Option<Uuid>,
	#[serde(default, deserialize_with = "work_queues::deserialize_queues")]
	pub queues: BTreeMap<String, work_queues::WorkQueueRuntime>,
	/// Why the team was stopped. A stopped team starts nothing again: its
	/// queues stay closed and a seat generated later gets no Run (#1408).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub stopped: Option<String>,
	/// When the Conductor first applied this team (#1418).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub started_at: Option<chrono::DateTime<chrono::Utc>>,
	/// When work was last returned or a Work Queue item last settled (#1418).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub last_change_at: Option<chrono::DateTime<chrono::Utc>>,
}

impl Saved {
	pub(super) fn is_team(&self) -> bool {
		!self.runtime.members.is_empty()
			|| !self.runtime.draining_members.is_empty()
			|| !self.runtime.queues.is_empty()
			|| (self.subnode.is_none() && self.runtime.conductor.is_some())
	}
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Member {
	pub task: Uuid,
	pub run: Option<Uuid>,
	#[serde(default)]
	pub(super) pending: Vec<(Uuid, String)>,
	pub allowance: Allowance,
	pub(super) agent: EntityRef,
	#[serde(default)]
	pub(super) receives_node_inputs: bool,
	#[serde(default)]
	pub(super) model: Option<TaskModel>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub(super) role_prompt: Option<RolePrompt>,
	/// The member returned or passed on its work and waits again. Cleared when
	/// it receives a notice. A settled team completes such members (ADR 0195).
	#[serde(default)]
	pub(super) returned: bool,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub(super) external_agent: Option<aidash_domain::external_agent::ExternalAgentSnapshot>,
}

async fn record_work(
	access: &mut Access,
	f: &Federation,
	state: &Saved,
	run: &Run,
	operation: &str,
) -> Result<()> {
	let held: Vec<_> = state
		.document
		.participants
		.iter()
		.map(Participant::id)
		.filter(|id| state.runtime.work.unfinished(id))
		.collect();
	f.store
		.event(
			&mut access.tx,
			Some(run.thread_id),
			"topology.work",
			json!({"revision":state.revision,"run_id":run.id,"held":held,"summary":operation}),
		)
		.await?;
	Ok(())
}

pub(crate) async fn persist(access: &mut Access, root: Uuid, state: &mut Saved) -> Result<()> {
	state.persist_in(&mut **access.tx, root).await?;
	Ok(())
}

/// A modifying pass may already hold a Run, including the original
/// Conductor. Read-only history checks never acquire this lock.
pub(super) async fn lock_open_root(access: &mut Access, root: Uuid) -> Result<bool> {
	root_available(access, root, false, true, None).await
}

pub(super) async fn lock_open_root_until(
	access: &mut Access,
	root: Uuid,
	deadline: tokio::time::Instant,
) -> Result<bool> {
	root_available(access, root, false, true, Some(deadline)).await
}

/// Take the heads of the Card and of its team `root`, and the team's Thread,
/// before the worker's own Thread authority. Nothing is decided here: the pass
/// asks again, under them, whether the Card is open. The Card's own head leads
/// because a pass that binds a Run reads its Conductor Requests (ADR 0240 §6).
pub(crate) async fn prelock_root(
	access: &mut Access,
	root: Uuid,
	deadline: Option<tokio::time::Instant>,
) -> Result<()> {
	use crate::database::authority_change::{current_setting, set_local};
	let card = super::requests::card_of_team(&mut **access.tx, root).await?;
	if deadline.is_none() {
		crate::apps::execution::models::CardHead::lock_ordered(&mut **access.tx, card).await?;
		root_available(access, root, true, true, None).await?;
		return Ok(());
	}
	// The deadline limits only the wait for the Card.
	let previous = current_setting(&mut **access.tx, "lock_timeout").await?;
	limit_root_lock(access, deadline).await?;
	crate::apps::execution::models::CardHead::lock_ordered(&mut **access.tx, card).await?;
	root_available(access, root, true, true, deadline).await?;
	set_local(&mut **access.tx, "lock_timeout", previous).await
}

/// Holds the Tenant's policy before the first Card. A call under a worker's
/// lease does not hold it yet, and a notice it delivers later checks the
/// recipient's authority (ADR 0256).
pub(super) async fn hold_policy(access: &mut Access) -> Result<()> {
	let tenant = access.identity.tenant.clone();
	crate::authorization::Authorization::hold(access.tx.native_mut(), &tenant).await
}

/// Take the head of a Card, then those of its open Subnodes, and then their
/// Thread rows (ADR 0256). The plan stops and restarts Subnodes after it
/// locked the Conductor's Task, and Thread rows come before Tasks. A Subnode
/// found later is refused rather than waited for when the plan reaches it.
pub(super) async fn prelock_plan(access: &mut Access, card: Uuid) -> Result<()> {
	let mut cards: Vec<Uuid> = native::query_scalar(
		&Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("threads"))
			.and_where(Expr::col("card_thread_id").eq(Expr::value(card)))
			.and_where(Expr::col("closed_at").is_null())
			.and_where(Expr::col("deleted_at").is_null())
			.to_string(PostgresQueryBuilder),
	)
	.scalar_all(&mut **access.tx)
	.await?;
	cards.push(card);
	hold_policy(access).await?;
	let cards = crate::database::lock_order::SortedIds::new(cards);
	crate::apps::execution::models::CardHead::lock_all_ordered(
		&mut **access.tx,
		cards.iter().copied(),
	)
	.await?;
	access
		.tx
		.lock_scope()
		.lock::<crate::database::lock_order::Threads, crate::database::lock_order::NoKeyUpdate>(
			cards,
		)
		.await?;
	Ok(())
}

/// Wait for the next Card lock at most until `deadline`, also inside a sweep.
async fn limit_root_lock(
	access: &mut Access,
	deadline: Option<tokio::time::Instant>,
) -> Result<()> {
	if let Some(deadline) = deadline {
		let settlement_deadline =
			crate::database::leased_settlement::SettlementDeadline::from_instant(
				deadline,
				crate::database::leased_settlement::DEFAULT_POLICY.lock_reserve,
				crate::database::leased_settlement::DEFAULT_POLICY.max_lock_timeout,
			);
		settlement_deadline
			.apply_remaining_lock_timeout("judge settlement deadline", &mut **access.tx)
			.await?;
	}
	Ok(())
}

async fn root_available(
	access: &mut Access,
	root: Uuid,
	include_closed: bool,
	lock: bool,
	deadline: Option<tokio::time::Instant>,
) -> Result<bool> {
	let mut query = Query::select();
	query
		.column(Alias::new("id"))
		.from(Alias::new("threads"))
		.and_where(Expr::col("id").eq(Expr::value(root)))
		.and_where(Expr::col("deleted_at").is_null())
		.and_where(Expr::col("archived_at").is_null());
	if !include_closed {
		query.and_where(Expr::col("closed_at").is_null());
	}
	if lock {
		// Card writers wait their turn on the Card's head (ADR 0222), then on
		// the Thread row that Task triggers still lock until #1847's PR 4.
		limit_root_lock(access, deadline).await?;
		hold_policy(access).await?;
		if !crate::apps::execution::models::CardHead::lock_ordered(&mut **access.tx, root).await? {
			return Ok(false);
		}
		limit_root_lock(access, deadline).await?;
		// The Card head above already serializes this Card's writers.
		// lock-wait: the Thread row is held only by short Task writes. A Card
		// this transaction reaches after its Tasks is refused, not waited for.
		let keys = vec![crate::database::lock_order::LockKey::Uuid(root)];
		let behavior = crate::database::lock_order::late_in(
			&mut **access.tx,
			crate::database::lock_order::LockResource::Threads,
			&keys,
		)
		.await?;
		return Ok(crate::database::lock_order::query_optional(
			&mut **access.tx,
			crate::database::lock_order::LockResource::Threads,
			keys,
			crate::database::lock_order::LockMode::NoKeyUpdate,
			behavior,
			query,
			None,
		)
		.await?
		.is_some());
	}
	Ok(native::query(&query.to_string(PostgresQueryBuilder))
		.fetch_optional(&mut **access.tx)
		.await?
		.is_some())
}

/// The last return can close the Card while the submitter is still
/// inspecting its manifest. Only existing, authorized Runs can read history.
pub(crate) async fn require_delivery_history(access: &mut Access, root: Uuid) -> Result<()> {
	if !root_available(access, root, true, false, None).await? {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotVisible,
		));
	}
	let context = access.context.clone();
	access.context["subnode_read_threads"] = json!([root]);
	let allowed = access.allowed(root, "thread.read").await;
	access.context = context;
	if !allowed? {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotVisible,
		));
	}
	Ok(())
}

pub(crate) async fn parent_thread(access: &mut Access, thread: Uuid) -> Result<Option<Uuid>> {
	super::requests::parent_card(&mut **access.tx, thread).await
}

/// The recorded source and its enclosing Threads. Use only during a proof
/// of an explicitly selected record so the producer's journal can be checked.
pub(crate) async fn delivery_proof_threads(access: &mut Access, source: Uuid) -> Result<Vec<Uuid>> {
	let mut threads = vec![source];
	if let Some(parent) = parent_thread(access, source).await? {
		threads.push(parent);
		if let Some(root) = parent_thread(access, parent).await? {
			threads.push(root);
		}
	}
	Ok(threads)
}

/// Read a message that Run `run` received as input again, under its authority of
/// now, and return the Thread that holds it (ADR 0221).
pub(crate) async fn recheck_input_message(
	access: &mut Access,
	run: Uuid,
	run_thread: Uuid,
	message: Uuid,
) -> Result<Uuid> {
	let source =
		RunInput::delivered_input_thread(&mut **access.tx, run, "message", message).await?;
	let context = access.context.clone();
	let result = async {
		if let Some(source) = source {
			access.context["subnode_read_threads"] =
				json!(delivery_proof_threads(access, source).await?);
		}
		let thread = source.unwrap_or(run_thread);
		access.thread_record(thread, "message", message).await?;
		Ok(thread)
	}
	.await;
	access.context = context;
	result
}

/// Resolve the admitted Conductor for a local Entry Point to which the host
/// handed confirmed inputs. A sibling, replacement or arbitrary Subnode Run
/// never inherits this read path from the shared Node.
pub(crate) async fn node_input_admission(
	access: &mut Access,
	run: &aidash_domain::RunMetadata,
) -> Result<Option<Uuid>> {
	let Some((card, admission)) = node_input_candidate(&mut **access.tx, run).await? else {
		return Ok(None);
	};
	let received =
		crate::apps::workspaces::repositories::conducted::received_root(access, admission).await?;
	Ok(received
		.filter(|root| root.thread_id == card)
		.map(|_| admission))
}

/// Locate a possible Home callback before taking a worker lease. Only
/// node_input_admission establishes the actual parent for the worker.
pub(crate) async fn node_input_candidate(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	run: &aidash_domain::RunMetadata,
) -> Result<Option<(Uuid, Uuid)>> {
	let Some(card) = super::requests::parent_card(tx, run.thread_id).await? else {
		return Ok(None);
	};
	let Some(state) = journal::read(tx, card).await? else {
		return Ok(None);
	};
	if !state.runtime.members.values().any(|member| {
		member.task == run.task_id && member.run == Some(run.id) && member.receives_node_inputs
	}) {
		return Ok(None);
	}
	let Some(admission) = state.runtime.conductor else {
		return Ok(None);
	};
	Ok(Some((card, admission)))
}

pub(crate) async fn require_open_root(access: &mut Access, root: Uuid) -> Result<()> {
	if !lock_open_root(access, root).await? {
		return Err(Error::Conflict("The Card is closed or unavailable.".into()));
	}
	Ok(())
}

pub(super) async fn link(
	access: &mut Access,
	f: &Federation,
	run: &Run,
	subnode: Uuid,
	name: &str,
) -> Result<Uuid> {
	let id = Uuid::new_v4();
	let tenant = access.identity.tenant.clone();
	let subject = access.identity.subject.clone();
	// Every link of a Card works in the Card's Scratch Space (#1271 decision 45).
	let scratch = crate::apps::workspaces::repositories::scratch::thread_space_id(
		&mut **access.tx,
		&tenant,
		run.thread_id,
	)
	.await?;
	f.store
		.create_thread_in(
			&mut access.tx,
			crate::store::ThreadInsert {
				id,
				tenant: &tenant,
				node: &run.node,
				title: name,
				scratch_space_id: scratch,
				created_by: &subject,
				card_thread_id: Some(subnode),
				completion_review: None,
			},
		)
		.await?;
	f.store
		.record_thread_tenant_in(&mut access.tx, id, &tenant, &subject)
		.await?;
	Ok(id)
}

pub(super) async fn require_replaceable(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	run: Uuid,
) -> Result<()> {
	let current = crate::apps::execution::models::RunInput::queue_receiver(tx, run).await?;
	if crate::apps::execution::repositories::interventions::protected(tx, &current, false).await? {
		return Err(Error::Conflict(
			"A protected Participant needs a human decision before replacement.".into(),
		));
	}
	Ok(())
}

/// End a Participant's Task that a Topology change replaced or removed (#1384
/// decision 5). Cancelling the Run alone left the Task RUNNING, so it never
/// Folded, never pruned and kept its volume. A completed Task keeps its status.
pub(super) async fn end_replaced_task(access: &mut Access, f: &Federation, id: Uuid) -> Result<()> {
	end_replaced_task_in(access.tx.native_mut(), &f.store, id).await
}

/// `end_replaced_task` with only the store transaction, as a held-work
/// settlement has when the holder's Task ends (ADR 0216).
pub(super) async fn end_replaced_task_in(
	tx: &mut native::Transaction,
	store: &crate::store::Store,
	id: Uuid,
) -> Result<()> {
	if crate::apps::execution::repositories::interventions::task_protected(&mut **tx, id, false)
		.await?
	{
		return Err(Error::Conflict(
			"A protected Participant cannot be removed.".into(),
		));
	}
	let task: aidash_domain::Task = crate::database::query_as(
		&Query::select()
			.column(reinhardt::query::ColumnRef::Asterisk)
			.from(Alias::new("tasks"))
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(&mut **tx)
	.await?;
	if task.status.is_terminal() {
		return Ok(());
	}
	let owner = task
		.owner
		.clone()
		.unwrap_or_else(|| task.created_by.clone());
	store
		.transition_in(
			tx,
			task.id,
			task.revision,
			&owner,
			aidash_domain::TaskStatus::Cancelled,
			&crate::apps::execution::repositories::settlement::terminal::Ending::cancelled(
				aidash_domain::settlement::CancelReason::ConductorStopped {
					reason: aidash_domain::settlement::NonEmptyReason::parse(
						"A Topology change replaced or removed this Participant.",
					)?,
				},
			),
		)
		.await?;
	Ok(())
}

/// Whether `id` ended COMPLETED: its work is in the Space Base already, so a
/// replacement starts there instead of taking over its Layer.
async fn completed(access: &mut Access, id: Uuid) -> Result<bool> {
	let status: Option<String> = native::query_scalar(
		&Query::select()
			.column(Alias::new("status"))
			.from(Alias::new("tasks"))
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **access.tx)
	.await?;
	Ok(status.as_deref() == Some("COMPLETED"))
}

/// The first seat whose Run has ended, if any: the team must be reapplied
/// before it takes more work.
async fn ended_member(access: &mut Access, runtime: &Runtime) -> Result<Option<String>> {
	if runtime.members.is_empty() {
		return Ok(None);
	}
	let terminal: Option<Uuid> = native::query_scalar(
		&Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("task_executions"))
			.and_where(
				Expr::col("id").is_in(
					runtime
						.members
						.values()
						.filter_map(|m| m.run.map(Expr::value)),
				),
			)
			.and_where(
				Expr::col("phase")
					.is_in(["COMPLETED", "FAILED", "CANCELLED"])
					.or(Expr::col("control").eq("CANCELLED")),
			)
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **access.tx)
	.await?;
	Ok(terminal.map(|run| {
		runtime
			.members
			.iter()
			.find(|(_, member)| member.run == Some(run))
			.map_or_else(|| run.to_string(), |(id, _)| id.clone())
	}))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn conduct<'a>(
	access: &'a mut Access,
	f: &'a Federation,
	run: &'a Run,
	task: &'a Task,
	doc: Topology,
	team: BTreeMap<String, SeatSpec>,
	op: &'a str,
	input: &'a Value,
	key: &'a str,
	node_inputs: &'a [ConfirmedInput],
	plan_inputs: PlanInputsSpec,
) -> futures_util::future::BoxFuture<'a, Result<Value>> {
	Box::pin(conduct_inner(
		access,
		f,
		run,
		task,
		doc,
		team,
		op,
		input,
		key,
		node_inputs,
		plan_inputs,
	))
}

#[allow(clippy::too_many_arguments)]
async fn conduct_inner(
	access: &mut Access,
	f: &Federation,
	run: &Run,
	task: &Task,
	doc: Topology,
	team: BTreeMap<String, SeatSpec>,
	op: &str,
	input: &Value,
	key: &str,
	node_inputs: &[ConfirmedInput],
	plan_inputs: PlanInputsSpec,
) -> Result<Value> {
	let mut previous = saved(access, task.thread_id).await?;
	// A document names a model only as id@version. A Participant on the Card's
	// model runs with the Card's reasoning effort, so a Duty's chosen effort
	// still reaches its worker (#1384).
	let team: BTreeMap<String, SeatSpec> = team
		.into_iter()
		.map(|(id, mut t)| {
			if let (Some(model), Some(card)) = (t.model_mut(), task.task_model.as_ref())
				&& model.model == card.model
			{
				model.reasoning_effort = card.reasoning_effort;
			}
			(id, t)
		})
		.collect();

	if op == "work_handoff" {
		let mut state = previous.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted,
		))?;
		if state.runtime.conductor != Some(run.id) {
			return Err(Error::ToolRefused(
				TeamToolRefusal::TeamOfOtherConductor {
					thread: task.thread_id,
					revision: state.revision,
				}
				.refused(),
			));
		}
		if let Some(member) = ended_member(access, &state.runtime).await? {
			// Name the team: a Conductor that also runs Task Plan entries
			// otherwise reads this as a refusal for the entry it just applied
			// and rebuilds its plan (#1409).
			return Err(Error::ToolRefused(
				TeamToolRefusal::TeamHasEndedMember {
					thread: task.thread_id,
					revision: state.revision,
					words: member.to_string(),
				}
				.refused(),
			));
		}
		let text = content(input, "instruction")?;
		let received = if run.is_local(f.config.deployment.as_str()) {
			None
		} else {
			nodes::arrival(access, task.thread_id).await?
		};
		// A queued Entry Point receives this instruction with each source item.
		// Persistent members and Nodes receive it as one notice.
		let mut queued = BTreeSet::new();
		let mut routed = false;
		for entry in state.document.classified_entry_points() {
			match entry {
				EntryPoint::Queued { id, .. } => {
					queued.insert(id.to_owned());
				}
				EntryPoint::Persistent { .. } | EntryPoint::Node { .. } => routed = true,
			}
		}
		let queue_tasks =
			work_queues::handoff_sources(access, f, &mut state, run, task, text, key).await?;
		let dispatch = if routed {
			let mut notices: Vec<Notice> = state
				.change(
					&mut **access.tx,
					JournalChange::Routed(Route::HandedOff { text: text.into() }),
					format!("{}:{key}:handoff", run.id),
				)
				.await?
				.into_iter()
				.filter(|n| n.recipient.as_ref().is_none_or(|id| !queued.contains(id)))
				.collect();
			let node = f.config.deployment.node(run.node.clone()).to_string();
			for notice in &mut notices {
				if let Some(member) = notice
					.recipient
					.as_ref()
					.and_then(|id| state.runtime.members.get_mut(id))
				{
					// Every local Entry Point repeats a local Conductor's reads, whether
					// its Run already started or starts with this delivery (ADR 0189). A
					// remote Conductor's sources are checked at its own Home.
					if member.run.is_some() || run.is_local(f.config.deployment.as_str()) {
						let worker_task = goals::task(&mut **access.tx, member.task, false).await?;
						super::require_handoff_reads_for(
							access,
							&run.metadata(),
							&member.agent,
							member.external_agent.is_some(),
							&node,
							&worker_task,
						)
						.await?;
					}
					if member.run.is_some()
						&& let Some(handoff) =
							received.as_ref().filter(|route| !route.inputs.is_empty())
					{
						member.receives_node_inputs = true;
						for result in &handoff.inputs {
							notice.messages.push(
								TeamNotice::ConfirmedInput {
									message: result.message,
									attachments: result
										.attachments
										.iter()
										.map(|file| (file.id, file.sha256.clone()))
										.collect(),
								}
								.into(),
							);
						}
					}
				}
			}
			deliver(
				access,
				f,
				&mut state,
				run,
				task,
				key,
				notices,
				None,
				node_inputs,
			)
			.await?
		} else {
			vec![]
		};
		if !state.runtime.queues.is_empty() {
			persist(access, task.thread_id, &mut state).await?;
		}
		let mut team_tasks: Vec<Uuid> = state.runtime.members.values().map(|m| m.task).collect();
		let mut wait_tasks = team_tasks.clone();
		wait_tasks.extend(state.runtime.node_tasks.keys().copied());
		// Report the committed start, but only wake on ordinary participants,
		// Nodes and host notices (including the final source manifest).
		team_tasks.extend(queue_tasks);
		team_tasks.extend(state.runtime.node_tasks.keys().copied());
		let mut result = ToolOutcome::Handoff(HandoffOutcome::Team {
			tasks: team_tasks,
			wait_tasks: Some(wait_tasks),
		})
		.receipt();
		result["dispatch"] = json!(dispatch);
		record_work(access, f, &state, run, "Work handed to the Entry Points").await?;
		return super::record_receipt(access, run, op, input, key, result).await;
	}
	if op != "topology_apply" {
		return Err(Error::Internal("a team operation has no handler".into()));
	}
	let previous_links = previous.as_ref().map(link_memberships).unwrap_or_default();
	let revision = previous.as_ref().map_or(0, |s| s.revision);
	if input.get("revision").and_then(Value::as_i64).unwrap_or(0) != revision {
		return Err(Error::Conflict("The Topology revision changed.".into()));
	}
	let mut handoff = match previous.as_mut() {
		Some(old) => Box::pin(migration::prepare(access, run, old, &doc, input, key)).await?,
		None => migration::Handoff::default(),
	};
	let mut outgoing = Vec::new();
	let mut restarted = BTreeSet::new();
	let prior_queues_empty = previous
		.as_ref()
		.is_none_or(|s| s.runtime.queues.is_empty());
	let prior_state = previous
		.as_ref()
		.map(|s| s.state.clone())
		.unwrap_or_default();
	let bindings: BTreeMap<_, _> =
		team.iter()
			.map(|(id, t)| {
				(
					id.clone(),
					ParticipantBinding {
						agent: t.entry().clone(),
						model: t.model().cloned(),
						allowance: t.allowance(),
						role_prompt: run.context.role_prompt.as_ref().map(|p| {
							RolePrompt::new(p.requester(), participant_position(&doc, id))
						}),
						external_agent: t.external_snapshot(id, (revision + 1) as u64),
					},
				)
			})
			.collect();
	let participants: BTreeMap<_, _> = team
		.values()
		.map(|t| {
			let entry = t.entry();
			(format!("{}@{}", entry.id, entry.version), entry.clone())
		})
		.collect();
	let mut runtime = Runtime::default();
	let mut management = Management {
		access,
		federation: f,
		creator_authority: Allowance::default(),
		candidate_authority: Some(Allowance::default()),
		message_limit: 0,
	};
	if !participants.is_empty() {
		let node = management.access.node_resource(&run.node).await?;
		management
			.access
			.require(
				&node,
				aidash_domain::identity::tenant_administration::SUBNODE_CREATE,
			)
			.await?;
	}
	let reasons = topology::team::change_reasons(previous.as_ref().map(|s| &s.document), &doc);
	let previous_duties = previous
		.as_ref()
		.map(|s| s.document.duties.clone())
		.unwrap_or_default();
	let mut existing = None;
	// The Task each Participant id held before this change. A replacement Task
	// for the same id takes over its Layer unless the Conductor asked for a
	// fresh start (#1384 decision 5).
	let mut replaced: BTreeMap<String, Uuid> = BTreeMap::new();
	let mut layer_notices = Vec::new();
	let fresh = input["from"].as_str() == Some("fresh");
	let mut pending_instructions = BTreeMap::new();
	if let Some(state) = previous {
		runtime = state.runtime;
		let same_document = serde_json::to_value(&state.document)? == serde_json::to_value(&doc)?;
		if same_document {
			// Delivery removes each seat's instruction. Keep the rest across a team restart.
			pending_instructions = state.state.playbook_instructions;
		}
		replaced = runtime
			.members
			.iter()
			.map(|(id, member)| (id.clone(), member.task))
			.collect();
		runtime
			.work
			.check_replacement(&doc)
			.map_err(|reason| Error::Conflict(reason.into()))?;
		for seat in &state.document.participants {
			if let Participant::Node { id, node, agent, .. } = seat
				&& runtime.work.unfinished(id)
				&& !doc.participants.iter().any(
					|p| matches!(p,Participant::Node{id:next,node:target,agent:executor,..} if next==id && target==node && executor==agent),
				) {
				return Err(Error::Conflict(
					"A Node with unfinished work cannot be replaced.".into(),
				));
			}
		}
		if let Some(old_id) = state.subnode {
			let mut old = management.lock(old_id).await?.ok_or_else(|| {
				Error::Internal("the Subnode a team was applied to is missing".into())
			})?;
			if old.state == aidash_domain::subnodes::State::Active
				&& old.leader.is_none()
				&& ((same_document
					&& runtime.queues.is_empty()
					// A fresh restart records an implicit migration, but has
					// no explicit handoff that would retain the old members.
					&& input["migration"].is_null()
					&& ended_member(management.access, &runtime).await?.is_some())
					|| old.creator_run_id != run.id)
			{
				management
					.dissolve(&old, aidash_domain::subnodes::EndReason::Dissolved)
					.await?;
				old.state = aidash_domain::subnodes::State::Dissolved;
			}
			if old.state == aidash_domain::subnodes::State::Active {
				if same_document && !runtime.queues.is_empty() {
					// Rebuilding the entire Subnode also abandons every healthy
					// sibling. Only rebind a terminal Run of the same Agent.
					// A user's cancellation is never a request to restart.
					for (id, member) in &runtime.members {
						if let Some(run_id) = member.run
							&& team.get(id).is_some_and(|new| {
								new.entry() == &member.agent && new.model() == member.model.as_ref()
							}) {
							let old = RunInput::queue_receiver(&mut **management.access.tx, run_id)
								.await?;
							if matches!(
								old.phase(),
								aidash_domain::RunPhase::Failed
									| aidash_domain::RunPhase::Completed
							) && old.control == aidash_domain::RunControl::Active
								&& old.lease_owner.is_none()
							{
								restarted.insert(id.clone());
							}
						}
					}
					for id in &restarted {
						runtime.members.remove(id);
					}
				}
				let referenced = work_queues::referenced_member_ids(&runtime);
				let mut removed = Vec::new();
				for (id, member) in &runtime.members {
					if team.get(id).is_some_and(|new| {
						new.entry() == &member.agent && new.model() == member.model.as_ref()
					}) {
						continue;
					}
					if let Some(run) = member.run {
						require_replaceable(&mut **management.access.tx, run).await?;
					}
					if runtime.work.unfinished(id)
						|| (member.run.is_none()
							&& generation_pending(management.access, member.task).await?)
					{
						return Err(Error::Conflict(
							"A Participant with unfinished work cannot be removed.".into(),
						));
					}
					removed.push(id.clone());
				}
				for id in removed {
					if let Some(member) = runtime.members.remove(&id) {
						if referenced.contains(&id) {
							runtime.draining_members.insert(id, member);
						} else if let Some(member_run) = member.run {
							outgoing.push(member_run);
						}
					}
				}
				if old.leader.is_none() {
					let pinned_agents: Vec<EntityRef> = runtime
						.queues
						.values()
						.flat_map(|q| q.executions.values())
						.filter(|exec| !exec.phase.is_terminal())
						.filter_map(work_queues::ItemExecution::pinned_document)
						.flat_map(|d| d.participants.iter())
						.filter_map(|p| match p {
							Participant::Agent { agent, .. }
							| Participant::ExternalAgent {
								external_agent: agent,
								..
							} => EntityRef::parse_short(agent),
							_ => None,
						})
						.chain(runtime.draining_members.values().map(|m| m.agent.clone()))
						.collect();
					for member in &old.members {
						let still_needed = participants
							.values()
							.any(|a| a.id == member.agent_id && a.version == member.agent_version)
							|| pinned_agents.iter().any(|a| {
								a.id == member.agent_id && a.version == member.agent_version
							});
						if !still_needed {
							management
								.remove_member(
									&old,
									&EntityRef {
										id: member.agent_id.clone(),
										version: member.agent_version.clone(),
									},
								)
								.await?;
						}
					}
				}
			} else {
				let links = std::mem::take(&mut runtime.links);
				runtime = Runtime {
					links,
					..Runtime::default()
				};
			}
			if runtime.members.is_empty()
				&& let Some(leader) = old.leader.as_ref()
				&& management.member_has_active_work(&old, leader).await?
			{
				return Err(Error::Conflict(
					"Finish the current one-Agent hand-over before replacing its team.".into(),
				));
			}
			if old.state == aidash_domain::subnodes::State::Active
				&& old.leader.is_none()
				&& !participants.is_empty()
			{
				for agent in participants.values() {
					if !old
						.members
						.iter()
						.any(|m| m.agent_id == agent.id && m.agent_version == agent.version)
					{
						management.add_member(&old, agent, run.id).await?;
					}
				}
				existing = Some(old);
			} else if old.state == aidash_domain::subnodes::State::Active {
				aidash_application::subnodes::dissolve(&mut management, &run.metadata(), old.id)
					.await?;
			}
		}
	}
	let node_address = format!("{}/{}", management.access.node_id, run.node);
	let subnode = if participants.is_empty() {
		None
	} else if let Some(old) = existing {
		Some(old)
	} else {
		let create = Create {
			leader: None,
			members: participants.values().cloned().collect(),
			allowance: Allowance::default(),
			title: Some(task.title.clone()),
		};
		let mut creation = Creation {
			access: &mut *management.access,
			federation: f,
			node_address,
			card_thread_id: Some(task.thread_id),
			creator_authority: Allowance::default(),
			members: participants
				.keys()
				.map(|k| (k.clone(), Allowance::default()))
				.collect(),
			requested: None,
		};
		Some(
			aidash_application::subnodes::create(&mut creation, &run.metadata(), key, &create)
				.await?,
		)
	};
	// The Conductor's document never names the protective ceiling: the person's
	// stored limit for each queue is what the scaler dispatches under.
	let limits = crate::apps::workspaces::repositories::queue_limits::caps(
		&mut **management.access.tx,
		task.thread_id,
	)
	.await?;
	work_queues::sync_queues(&doc, &limits, &mut runtime)?;
	let queued_members = work_queues::queued_member_ids(&runtime);
	let referenced = work_queues::referenced_member_ids(&runtime);
	let mut next_allowances = BTreeMap::new();
	for (id, allowance) in std::mem::take(&mut runtime.allowances) {
		if referenced.contains(&id) || runtime.draining_members.contains_key(&id) {
			next_allowances.insert(id, allowance);
		}
	}
	for (id, t) in &team {
		next_allowances.insert(id.clone(), t.allowance());
	}
	runtime.allowances = next_allowances;
	let mut next_models = BTreeMap::new();
	for (id, model) in std::mem::take(&mut runtime.models) {
		if referenced.contains(&id) || runtime.draining_members.contains_key(&id) {
			next_models.insert(id, model);
		}
	}
	for (id, t) in &team {
		if let Some(model) = t.model() {
			next_models.insert(id.clone(), model.clone());
		}
	}
	runtime.models = next_models;
	let subjects = management.access.subjects.clone();
	let mut members = BTreeMap::new();
	let mut updates = Vec::new();
	let document = serde_json::to_string(&doc)?;
	for (id, t) in team {
		if queued_members.contains(&id) {
			if let Some(old_member) = runtime.members.remove(&id)
				&& let Some(old_run) = old_member.run
			{
				require_replaceable(&mut **management.access.tx, old_run).await?;
				f.store
					.control_in(
						&mut management.access.tx,
						old_run,
						aidash_domain::RunControlAction::Cancel,
					)
					.await?;
			}
			continue;
		}
		if let Some(mut m) = runtime
			.members
			.remove(&id)
			.filter(|m| &m.agent == t.entry() && m.model.as_ref() == t.model())
		{
			m.allowance = t.allowance();
			m.external_agent = t.external_snapshot(&id, (revision + 1) as u64);
			// A seat whose Run has ended takes no input. It keeps its place until
			// the team is applied again, and its end never blocks a revision.
			let ended = match m.run {
				Some(member_run) => {
					let receiver =
						RunInput::read_run(&mut **management.access.tx, member_run).await?;
					receiver.phase().is_terminal()
						|| receiver.control == aidash_domain::RunControl::Cancelled
				}
				None => false,
			};
			if ended || !restarted.is_empty() {
				members.insert(id, m);
				continue;
			}
			updates.push(Notice {
				recipient: Some(id.clone()),
				messages: vec![
					TeamNotice::TopologyRevised {
						revision: (revision + 1) as u64,
						document: document.to_string(),
					}
					.into(),
				],
				pieces: Vec::new(),
			});
			members.insert(id, m);
			continue;
		}
		management.access.subjects = subjects.clone();
		let external_snapshot = t.external_snapshot(&id, (revision + 1) as u64);
		let instruction = TeamNotice::SeatAssigned {
			participant: id.to_string(),
			document: document.to_string(),
		}
		.notice()
		.render();
		let (child, agent) = if let Some(snapshot) = external_snapshot.as_ref() {
			management
				.task_for_external(
					subnode
						.as_ref()
						.ok_or_else(|| Error::Internal("an applied team has no Subnode".into()))?,
					snapshot,
					&run.metadata(),
					&format!("{key}:{id}"),
					&id,
					&instruction,
				)
				.await?
		} else {
			management
				.task_for(
					subnode
						.as_ref()
						.ok_or_else(|| Error::Internal("an applied team has no Subnode".into()))?,
					t.entry(),
					&run.metadata(),
					&format!("{key}:{id}"),
					&id,
					&instruction,
					None,
					t.model().cloned(),
					None,
				)
				.await?
		};
		if let Some(&old) = replaced.get(&id)
			&& old != child
		{
			use crate::apps::execution::repositories::task_pods;
			if let Some(notice) =
				task_pods::inspection::restart_notice(&mut **management.access.tx, old).await?
			{
				let notice = aidash_domain::agent_result::Notify::notice(&notice).render();
				if !fresh {
					return Err(Error::Conflict(format!(
						"Participant {id} cannot continue from Task {old}. {notice} Final writes cannot be verified. Choose from: \"fresh\" to start from the Space Base."
					)));
				}
				layer_notices.push(
					json!({"participant": id, "task_id":old, "reason":notice,"from":"fresh"}),
				);
			}
			if !fresh && !completed(management.access, old).await? {
				task_pods::hand_over(management.access.tx.native_mut(), old, child).await?;
			}
		}
		let receiver: Option<Uuid> = native::query_scalar(
			&Query::select()
				.column(Alias::new("id"))
				.from(Alias::new("task_executions"))
				.and_where(Expr::col("task_id").eq(Expr::value(child)))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(&mut **management.access.tx)
		.await?;
		let role_prompt = run
			.context
			.role_prompt
			.as_ref()
			.map(|prompt| RolePrompt::new(prompt.requester(), participant_position(&doc, &id)));
		let Some(run) = receiver else {
			return Err(Error::Internal(
				"a team seat was applied without a receiver Run".into(),
			));
		};
		park(management.access, f, run, role_prompt.clone()).await?;
		members.insert(
			id,
			Member {
				task: child,
				run: receiver,
				pending: vec![],
				agent,
				model: t.model().cloned(),
				receives_node_inputs: false,
				allowance: t.allowance(),
				role_prompt,
				returned: false,
				external_agent: external_snapshot,
			},
		);
	}
	management.access.subjects = subjects;
	runtime.members = members;
	Box::pin(handoff.authorize(management.access, run, &runtime, &replaced, fresh)).await?;
	for member_run in outgoing {
		require_replaceable(&mut **management.access.tx, member_run).await?;
		f.store
			.control_in(
				&mut management.access.tx,
				member_run,
				aidash_domain::RunControlAction::Cancel,
			)
			.await?;
	}
	updates.append(&mut handoff.notices);
	// Every replaced Task that no member keeps ends now; its Layer either went
	// to the replacement above or is released after its prune (#1384).
	for (_, old) in replaced {
		if !runtime.members.values().any(|m: &Member| m.task == old)
			&& !runtime
				.draining_members
				.values()
				.any(|m: &Member| m.task == old)
		{
			end_replaced_task(management.access, f, old).await?;
		}
	}
	let mut links = BTreeMap::new();
	for written in &doc.threads {
		let thread = match runtime.links.remove(&written.id) {
			Some(id) => id,
			None => link(management.access, f, run, task.thread_id, &written.id).await?,
		};
		links.insert(written.id.clone(), thread);
	}
	let active_pinned_threads: BTreeSet<String> = runtime
		.queues
		.values()
		.flat_map(|q| q.executions.values())
		.filter(|exec| !exec.phase.is_terminal())
		.filter_map(work_queues::ItemExecution::pinned_document)
		.flat_map(|d| d.threads.iter().map(|t| t.id.clone()))
		.collect();
	let mut dropped = Vec::new();
	for (thread_name, id) in std::mem::take(&mut runtime.links) {
		if active_pinned_threads.contains(&thread_name) {
			links.insert(thread_name, id);
		} else {
			dropped.push(id);
		}
	}
	let dropped = crate::database::lock_order::SortedIds::new(dropped);
	if !dropped.is_empty() {
		// The document names these Threads only after later rows are locked, so
		// they are not waited for (ADR 0256 section 1.8).
		// orm-query-exception: `lock_order` adds the row locks to this query
		crate::database::lock_order::late::query_all(
			&mut **management.access.tx,
			crate::database::lock_order::LockResource::Threads,
			dropped
				.iter()
				.copied()
				.map(crate::database::lock_order::LockKey::Uuid)
				.collect(),
			crate::database::lock_order::LockMode::NoKeyUpdate,
			Query::select()
				.column(Alias::new("id"))
				.from(Alias::new("threads"))
				.and_where(Expr::col("id").is_in(dropped.iter().copied().map(Expr::value)))
				.order_by(Alias::new("id"), reinhardt::query::Order::Asc)
				.to_owned(),
			None,
		)
		.await?;
	}
	for id in dropped.iter().copied() {
		// A link the new document drops becomes read-only from now on:
		// `conducted::read_only` refuses every write to a closed nested Thread,
		// and its Card's archive and deletion carry it. Keep the first drop time.
		crate::database::lock_order::execute_update_for_mode(
			&mut **management.access.tx,
			crate::database::lock_order::LockResource::Threads,
			vec![crate::database::lock_order::LockKey::Uuid(id)],
			crate::database::lock_order::LockMode::NoKeyUpdate,
			true,
			|update| {
				update
					.value(Alias::new("closed_at"), chrono::Utc::now())
					.and_where(Expr::col("id").eq(Expr::value(id)))
					.and_where(Expr::col("closed_at").is_null())
					.and_where(Expr::col("deleted_at").is_null());
			},
		)
		.await?;
	}
	runtime.links = links;
	runtime.conductor = Some(run.id);
	let instructions = serde_json::from_value::<Option<_>>(input["playbook_instructions"].clone())?
		.unwrap_or(pending_instructions);
	runtime.started_at.get_or_insert_with(chrono::Utc::now);
	let mut result = handoff.result(revision + 1);
	if !layer_notices.is_empty() && result.is_object() {
		result["task_layers"] = json!(layer_notices);
	}
	let mut state = Saved {
		document: doc,
		revision: revision + 1,
		subnode: subnode.map(|s| s.id),
		stream: Some(super::journal::stream(&mut **management.access.tx, task.thread_id).await?),
		state: prior_state,
		pending_stop_effects: false,
		runtime,
	};
	let departed: Vec<_> = state
		.state
		.members
		.iter()
		.filter(|(id, m)| {
			state
				.runtime
				.members
				.get(*id)
				.is_none_or(|new| new.task != m.task)
		})
		.map(|(id, m)| (id.clone(), m.task))
		.collect();
	for (id, task) in departed {
		if restarted.contains(&id) {
			let replacement = state.runtime.members.get(&id).ok_or_else(|| {
				Error::Internal("a restarted team member has no replacement Run".into())
			})?;
			let change = JournalChange::MemberRestarted {
				participant: id,
				previous: task,
				task: replacement.task,
				run: replacement.run.ok_or_else(|| {
					Error::Internal("a restarted team member has no replacement Run".into())
				})?,
			};
			state
				.change(
					&mut **management.access.tx,
					change,
					format!("{key}:restart:{task}"),
				)
				.await?;
			continue;
		}
		if state.state.work.unfinished(&id) {
			state
				.change_in(
					&f.store,
					&mut **management.access.tx,
					JournalChange::MemberTaskEnded {
						participant: id.clone(),
						task,
					},
					format!("{key}:ended:{task}"),
				)
				.await?;
		}
		state
			.change(
				&mut **management.access.tx,
				JournalChange::ParticipantLeft {
					participant: id.clone(),
				},
				format!("{key}:left:{task}"),
			)
			.await?;
	}
	let applied = AppliedTopology {
		document: state.document.clone(),
		conductor: run.id,
		links: state.runtime.links.clone(),
		limits,
		bindings,
		confirmed_inputs: plan_inputs.resolve(&state.state),
	};
	state
		.change(
			&mut **management.access.tx,
			JournalChange::TopologyApplied(Box::new(applied)),
			format!("{}:{key}:apply", run.id),
		)
		.await?;
	let joined: Vec<_> = state
		.runtime
		.members
		.iter()
		.filter(|(id, _)| !state.state.members.contains_key(*id))
		.map(|(id, m)| (id.clone(), m.task, m.run))
		.collect();
	let topology_sequence = state.state.sequence;
	if instructions != state.state.playbook_instructions {
		state
			.change(
				&mut **management.access.tx,
				JournalChange::PlaybookInstructions { instructions },
				format!("{}:{key}:playbook-instructions", run.id),
			)
			.await?;
	}
	for (id, task, receiver) in joined {
		state
			.change(
				&mut **management.access.tx,
				JournalChange::ParticipantJoined {
					participant: id.clone(),
					task,
				},
				format!("{key}:join:{task}"),
			)
			.await?;
		if let Some(receiver) = receiver {
			state
				.change(
					&mut **management.access.tx,
					JournalChange::RunBound {
						participant: id,
						run: receiver,
					},
					format!("{key}:bind:{receiver}"),
				)
				.await?;
		}
	}
	replay_new_links(management.access, &state, &previous_links).await?;
	if !restarted.is_empty() {
		Box::pin(work_queues::expert::recheck(
			management.access,
			f,
			&mut state,
			task.thread_id,
		))
		.await?;
		Box::pin(work_queues::outbox::reconcile(
			management.access,
			&f.store,
			task.thread_id,
			&mut state,
		))
		.await?;
	}
	let sender = run
		.metadata()
		.executor_subject(f.config.deployment.as_str());
	for (i, notice) in updates.into_iter().enumerate() {
		deliver_local(
			management.access,
			f,
			topology_sequence,
			&mut state,
			notice,
			&sender,
			NoticeOrigin::Run(run.id),
			format!(
				"{}{}:{key}:{i}",
				aidash_domain::run_input::TEAM_CONTEXT_PREFIX,
				run.id
			),
		)
		.await?;
	}
	f.store
		.event(
			&mut management.access.tx,
			Some(task.thread_id),
			"topology.updated",
			json!({"run_id":run.id, "links":state.runtime.links, "revision":state.revision,"reasons":reasons,"document":state.document,"runs":state.runtime.members.iter().map(|(id,m)|(id,m.run)).collect::<BTreeMap<_,_>>(),"request":input.get("request"),"migration":handoff.summary(),"work_pieces":state.runtime.work.pieces()}),
		)
		.await?;
	if !state.runtime.queues.is_empty()
		|| !state.state.queues.is_empty()
		|| !state.runtime.draining_members.is_empty()
		|| !state.state.draining.is_empty()
		|| !prior_queues_empty
	{
		persist(management.access, task.thread_id, &mut state).await?;
	}
	let duties = Box::pin(super::duties::reconcile(
		management.access,
		f,
		run,
		task,
		&previous_duties,
		&state.document,
		key,
	))
	.await?;
	if !duties.is_empty() && result.is_object() {
		result["duties"] = json!(duties);
	}
	super::record_receipt(management.access, run, op, input, key, result).await
}

fn refusal(reason: &str) -> Error {
	Error::ToolRefused(
		TeamToolRefusal::Rejected {
			words: reason.into(),
		}
		.refused(),
	)
}

fn content<'a>(input: &'a Value, key: &str) -> Result<&'a str> {
	input[key]
		.as_str()
		.filter(|s| !s.trim().is_empty())
		.ok_or_else(|| {
			Error::ToolRefused(
				CallRefusal::FieldEmpty {
					words: key.to_string(),
				}
				.refused(),
			)
		})
}

pub(super) fn participant_position(doc: &Topology, id: &str) -> Position {
	let moderator = doc.threads.iter().any(
		|thread| matches!(&thread.wake, Some(topology::Wake::Moderator(member)) if member == id),
	);
	let board = doc.threads.iter().any(|thread| {
		(thread.participants.len() >= 3 || thread.wake.is_some())
			&& thread.participants.iter().any(|member| member == id)
			&& !matches!(&thread.wake, Some(topology::Wake::Moderator(member)) if member == id)
	});
	let asks = doc.threads.iter().any(|thread| {
		thread.writers.iter().any(|writer| writer == id)
			&& thread.ask.iter().any(|[asker, _]| asker == id)
	});
	Position::Participant(RoleSeat {
		entry: doc.entry_points.iter().any(|member| member == id),
		exit: doc.exit_points.iter().any(|member| member == id),
		moderator,
		board,
		asks,
	})
}

async fn park(
	access: &mut Access,
	f: &Federation,
	id: Uuid,
	role_prompt: Option<RolePrompt>,
) -> Result<()> {
	use aidash_domain::run_state::{ReadyState, ResumeState, RunState, WaitingState};
	let waiting = RunState::Waiting(Box::new(WaitingState::TaskWait {
		wake_at: chrono::Utc::now() + chrono::Duration::hours(1),
		cursor: 0,
		resume: ResumeState::Ready(ReadyState {}),
	}));
	let mut run = RunInput::queue_receiver(&mut **access.tx, id).await?;
	run.state = waiting;
	run.recovery.team_wait = true;
	run.context.role_prompt = role_prompt;
	let observed = RunInput::for_run(&mut **access.tx, id)
		.await?
		.last()
		.map_or(run.observed_input_seq, |i| i.seq);
	crate::apps::execution::repositories::store::run_state::park_team_wait(
		&mut **access.tx,
		&run,
		observed,
	)
	.await?;
	f.store
		.run_event(
			&mut access.tx,
			id,
			Some(run.thread_id),
			"execution.waiting_for_team",
			json!({"run_id":id, "task_id":run.task_id,"phase":"WAITING"}),
		)
		.await?;
	Ok(())
}

/// Start the one Task that runs a Router or Watcher script. The script runs
/// in the first persistent Entry Point, and no other Entry Point starts:
///
/// - Further persistent Entry Points and Nodes receive the Duty's business
///   event only after the Router decides to start work.
/// - A Work Queue starts a Run per item, and its source is that later work. A
///   script is neither, so the source stays unread here.
pub(crate) async fn start_script(
	access: &mut Access,
	f: &Federation,
	state: &mut Saved,
	run: &Run,
	task: &Task,
	key: &str,
) -> Result<Value> {
	let entry = script_entry(&state.document)
		.map(str::to_owned)
		.ok_or_else(|| {
			refusal(
				"A Duty script needs an Entry Point that is neither a Work Queue member nor a Node.",
			)
		})?;
	let member_task = state
		.runtime
		.members
		.get(&entry)
		.ok_or_else(|| Error::Internal("a team member is missing from the runtime".into()))?
		.task;
	let notice = Notice {
		recipient: Some(entry),
		// A Duty script Task's description is a sentence of this Node, not an Agent's words.
		messages: vec![NoticeText::records(task.description.clone())],
		pieces: Vec::new(),
	};
	deliver(access, f, state, run, task, key, vec![notice], None, &[]).await?;
	Ok(ToolOutcome::Handoff(HandoffOutcome::Single {
		task_id: member_task,
	})
	.receipt())
}

fn script_entry(document: &Topology) -> Option<&str> {
	document
		.classified_entry_points()
		.into_iter()
		.find_map(|entry| match entry {
			EntryPoint::Persistent { id } => Some(id),
			EntryPoint::Queued { .. } | EntryPoint::Node { .. } => None,
		})
}

struct FileExchange {
	conductor: bool,
	recipients: BTreeMap<String, Uuid>,
	files: Vec<ChannelAttachment>,
}

pub(super) fn file_exchange_id(run: Uuid, key: &str, input: &Value) -> Uuid {
	Uuid::new_v5(
		&run,
		crate::registry::digest(&json!(["team-file-exchange", key, input])).as_bytes(),
	)
}

/// A standing seat receives the instruction on its first work. Queue
/// attempts have independent Tasks and read the same instruction at dispatch.
async fn instruct_seat(
	tx: &mut crate::database::native::Transaction,
	state: &mut Saved,
	notice: &mut Notice,
) -> Result<()> {
	if let Some(who) = &notice.recipient
		&& state.runtime.work.unfinished(who)
		&& let Some(instruction) = state.state.playbook_instructions.get(who)
	{
		notice.messages.extend([
			TeamNotice::PlaybookInstruction { seat: who.clone() }.into(),
			NoticeText::unrecorded(instruction.clone()),
		]);
		state
			.change(
				&mut **tx,
				JournalChange::PlaybookInstructionDelivered {
					participant: who.clone(),
				},
				format!("playbook-delivery:{}:{who}", state.revision),
			)
			.await?;
	}
	Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn deliver(
	access: &mut Access,
	f: &Federation,
	state: &mut Saved,
	sender: &Run,
	root: &Task,
	key: &str,
	notices: Vec<Notice>,
	exchange: Option<&FileExchange>,
	node_inputs: &[ConfirmedInput],
) -> Result<Vec<Value>> {
	let route_sequence = state.state.sequence;
	let mut dispatch = vec![];
	let files: Vec<Uuid> = exchange
		.into_iter()
		.flat_map(|exchange| exchange.files.iter().map(|file| file.id))
		.collect();
	let touched_queues = work_queues::enqueue_pass_notices(
		&f.store,
		access.tx.native_mut(),
		state,
		&notices,
		sender.task_id,
		None,
		None,
		&files,
	)
	.await?;
	if !touched_queues.is_empty() {
		persist(access, root.thread_id, state).await?;
	}
	for queue in &touched_queues {
		work_queues::dispatch_queue_batch(access, f, state, sender, queue, key).await?;
	}
	let queued_members = work_queues::queued_member_ids(&state.runtime);
	for (i, mut notice) in notices.into_iter().enumerate() {
		if notice
			.recipient
			.as_deref()
			.is_some_and(|r| queued_members.contains(r))
		{
			continue;
		}
		instruct_seat(&mut access.tx, state, &mut notice).await?;
		if let Some(who) = &notice.recipient
			&& let Some(Participant::Node { node, agent, .. }) =
				state.document.participants.iter().find(|p| p.id() == who)
		{
			let target = aidash_domain::nodes::NodeAddress::parse(node)?;
			let agent = agent
				.as_deref()
				.map(|name| {
					EntityRef::parse_short(name)
						.filter(|reference| !reference.is_latest())
						.ok_or_else(|| {
							Error::Internal("a pinned Participant reference does not parse".into())
						})
				})
				.transpose()?;
			let request = format!("team-node:{}:{key}:{i}", sender.id);
			work_queues::deliveries::bind_node(&mut state.runtime, who, &request, None);
			let references = work_queues::deliveries::node_references(&state.runtime, &request);
			let joins_queue = !references.is_empty();
			let (task, model) = nodes::handoff(
				access,
				f,
				sender,
				root,
				&target,
				&request,
				&render_texts(&notice.messages),
				who,
				state.revision,
				// A Host Return pins its Completion Message for the Node (ADR 0216).
				&state.runtime.work.node_inputs(who, None, node_inputs),
				references,
				state.cause_at(route_sequence),
				agent.as_ref(),
			)
			.await?;
			work_queues::deliveries::reserve_node(&mut state.runtime, &request, task.id);
			state
				.change(
					&mut **access.tx,
					JournalChange::Routed(Route::NodeBound {
						participant: who.clone(),
						task: task.id,
						queue_key: None,
					}),
					format!("node-bound:{}", task.id),
				)
				.await?;
			let mut outgoing = json!({"task_id":task.id,"node":target,"model":model,"agent":agent.unwrap_or_else(nodes::executor)});
			if joins_queue {
				outgoing["queue_join"] = json!([root.thread_id, request]);
			}
			dispatch.push(outgoing);
			continue;
		}
		let linked_exchange = exchange.and_then(|exchange| {
			let thread = match &notice.recipient {
				Some(id) => Some(*exchange.recipients.get(id)?),
				None if exchange.conductor => None,
				None => return None,
			};
			Some(NoticeOrigin::Exchange(sender.id, &exchange.files, thread))
		});
		deliver_local(
			access,
			f,
			route_sequence,
			state,
			notice,
			&sender
				.metadata()
				.executor_subject(f.config.deployment.as_str()),
			linked_exchange.unwrap_or(NoticeOrigin::Run(sender.id)),
			format!(
				"{}{}:{key}:{i}",
				aidash_domain::run_input::TEAM_NOTICE_PREFIX,
				sender.id
			),
		)
		.await?;
	}
	Ok(dispatch)
}

/// Nothing is left to do in the team: no participant holds unfinished work,
/// its Work Queues are settled, and no Conductor Request it routed still owes
/// a decision or a delivery (ADR 0240). A Running Task Plan entry reads
/// Finished then.
pub(super) fn is_settled(state: &Saved) -> bool {
	work_queues::settled(&state.document, &state.runtime)
		&& !state.state.has_outstanding_conductor_requests()
		&& state.runtime.pending_nodes.is_empty()
		&& state.state.pending_nodes.is_empty()
		&& state.runtime.work.is_empty()
		&& state.state.work.is_empty()
		&& state
			.document
			.participants
			.iter()
			.all(|p| !state.runtime.work.unfinished(p.id()))
		&& state
			.runtime
			.draining_members
			.keys()
			.all(|id| !state.runtime.work.unfinished(id))
}

/// Complete every member Task in `targets` that can now end cleanly and cancel its Run.
async fn complete_member_tasks(
	store: &crate::store::Store,
	tx: &mut crate::database::native::Transaction,
	state: &mut Saved,
	targets: Vec<(Uuid, Option<Uuid>)>,
) -> Result<Vec<Uuid>> {
	let mut ended = Vec::new();
	for (id, run) in targets {
		let task = goals::task(&mut **tx, id, false).await?;
		if task.status.is_terminal() {
			ended.push(id);
			continue;
		}
		let Some(owner) = task.owner.clone() else {
			continue;
		};
		// Once the Home refused, the original Run owns the retry after the
		// person answers. Another settlement must not cancel that continuation.
		if let Some(run) = run
			&& crate::store::Store::member_review(&mut **tx, run)
				.await?
				.is_some()
		{
			continue;
		}
		let key = format!("team-settled:{id}");
		let completion = aidash_domain::deliverable::Completion::new(
			id,
			&key,
			"The team's work is settled; this member returned its work.".into(),
			None,
		);
		let savepoint = "team_settled_member";
		tx.savepoint(savepoint).await?;
		// Completing a Task can settle the team again, so the future is boxed.
		let result = Box::pin(store.complete_in(
			tx,
			id,
			&owner,
			&key,
			&completion,
			crate::store::Publication {
				run,
				tracked: false,
			},
			None,
			&[],
		))
		.await;
		if let Err(error) = result {
			if crate::apps::execution::models::subnode_journal::batch::requires_rollback(&error) {
				// The outer owner aborts. Savepoint cleanup cannot replace the SQLSTATE.
				return Err(error);
			}
			tx.rollback_to_savepoint(savepoint).await?;
			tx.release_savepoint(savepoint).await?;
			if matches!(error, Error::UnresolvedChildren)
				&& let Some(run) = run
			{
				// The failed completion (including its Fold) is gone. Record
				// the refusal in the outer Card transaction before releasing it.
				Box::pin(store.request_member_review(tx, id, run)).await?;
			}
			continue;
		}
		tx.release_savepoint(savepoint).await?;
		let mut unbound_run = run;
		if let Some(name) = state
			.runtime
			.members
			.iter()
			.find_map(|(name, m)| (m.task == id).then(|| name.clone()))
		{
			// MemberTaskEnded owns cancellation of the Run bound to this seat.
			unbound_run =
				run.filter(|run| state.state.members.get(&name).and_then(|m| m.run) != Some(*run));
			state
				.change_in(
					store,
					&mut **tx,
					JournalChange::MemberTaskEnded {
						participant: name,
						task: id,
					},
					format!("member-ended:{id}"),
				)
				.await?;
		}
		ended.push(id);
		if let Some(run) = unbound_run {
			// Draining members may no longer have an active Journal seat.
			journal::effects::apply_effects(
				&mut **tx,
				store,
				&[aidash_domain::topology::journal::Effect::CancelRun { run }],
			)
			.await?;
		}
	}
	Ok(ended)
}

/// Complete the Task of every member that returned its work and end its Run,
/// once the team has settled (ADR 0195). A Task that cannot complete here, for
/// example one that carries a Goal, keeps its state and the team stays as it was.
/// `caller` is the Task whose own tool call settled the team: it is left to end
/// through its own turn, so its Run is never cancelled under its tool call.
/// Returns the Tasks completed.
pub(crate) async fn complete_returned_members(
	store: &crate::store::Store,
	tx: &mut crate::database::native::Transaction,
	state: &mut Saved,
	caller: Option<Uuid>,
) -> Result<Vec<Uuid>> {
	let returned: Vec<(Uuid, Option<Uuid>)> = state
		.runtime
		.members
		.values()
		.filter(|member| member.returned && Some(member.task) != caller)
		.map(|member| (member.task, member.run))
		.collect();
	complete_member_tasks(store, tx, state, returned).await
}

/// Complete and retire any draining member removed in a previous Topology revision once
/// no active Work Queue items reference it and it holds no unfinished work.
pub(crate) async fn complete_draining_members(
	store: &crate::store::Store,
	tx: &mut crate::database::native::Transaction,
	state: &mut Saved,
) -> Result<()> {
	complete_draining_members_except(store, tx, state, None).await?;
	Ok(())
}

fn eligible_draining_members(
	state: &Saved,
	caller: Option<Uuid>,
) -> Vec<(String, Uuid, Option<Uuid>)> {
	if state.runtime.draining_members.is_empty() {
		return Vec::new();
	}
	let referenced = work_queues::referenced_member_ids(&state.runtime);
	state
		.runtime
		.draining_members
		.iter()
		.filter(|(id, m)| {
			Some(m.task) != caller
				&& !referenced.contains(*id)
				&& !state.runtime.work.unfinished(id)
				&& !work_queues::holds_external_item_request(&state.runtime, id)
		})
		.map(|(id, m)| (id.clone(), m.task, m.run))
		.collect()
}

async fn complete_draining_members_except(
	store: &crate::store::Store,
	tx: &mut crate::database::native::Transaction,
	state: &mut Saved,
	caller: Option<Uuid>,
) -> Result<Vec<Uuid>> {
	let eligible = eligible_draining_members(state, caller);
	if eligible.is_empty() {
		return Ok(Vec::new());
	}
	let tasks: Vec<(Uuid, Option<Uuid>)> = eligible.iter().map(|(_, t, r)| (*t, *r)).collect();
	let ended = complete_member_tasks(store, tx, state, tasks).await?;
	for (id, task_id, _) in eligible {
		if ended.contains(&task_id) {
			state.runtime.draining_members.remove(&id);
		}
	}
	Ok(ended)
}

fn update_member_returned(state: &mut Saved, who: &str, task_id: Uuid, returned: bool) {
	if let Some(member) = state
		.runtime
		.members
		.get_mut(who)
		.filter(|member| member.task == task_id)
	{
		member.returned = returned;
	}
	if let Some(member) = state
		.runtime
		.draining_members
		.get_mut(who)
		.filter(|member| member.task == task_id)
	{
		member.returned = returned;
	}
}

fn can_settle_draining_caller(state: &Saved, who: &str, task_id: Uuid) -> bool {
	state
		.runtime
		.draining_members
		.get(who)
		.is_some_and(|member| member.task == task_id)
		&& !state.runtime.work.unfinished(who)
		&& !work_queues::holds_external_item_request(&state.runtime, who)
		&& !work_queues::referenced_member_ids(&state.runtime).contains(who)
}

fn settle_draining_caller(state: &mut Saved, who: &str, task_id: Uuid) -> bool {
	if can_settle_draining_caller(state, who, task_id) {
		state.runtime.draining_members.remove(who);
		true
	} else {
		false
	}
}

/// A Task that carries the team of its own Thread (a root team, or a Task
/// Plan's Card) has just completed: its members that returned their work end
/// with it, so none stays RUNNING in a team wait (ADR 0195). Members still
/// holding work keep their state and the team stays as it was.
pub(crate) async fn complete_returned_members_of_thread(
	store: &crate::store::Store,
	tx: &mut crate::database::native::Transaction,
	thread: Uuid,
) -> Result<()> {
	let Some(mut state) = super::journal::read(&mut **tx, thread).await? else {
		return Ok(());
	};
	if !state.is_team() || !is_settled(&state) {
		return Ok(());
	}
	let ended_returned = complete_returned_members(store, tx, &mut state, None).await?;
	let ended_draining = complete_draining_members_except(store, tx, &mut state, None).await?;
	if ended_returned.is_empty() && ended_draining.is_empty() {
		return Ok(());
	}
	if !ended_draining.is_empty() {
		state.persist_in(&mut **tx, thread).await?;
	}
	Ok(())
}

#[derive(Clone, Copy)]
enum NoticeOrigin<'a> {
	Run(Uuid),
	Exchange(Uuid, &'a [ChannelAttachment], Option<Uuid>),
	Deferred(&'a DeferredExchange),
	Requester(&'a aidash_domain::Message),
	System,
}

pub(super) async fn deliver_queue_notice(
	store: &crate::store::Store,
	tx: &mut crate::database::native::Transaction,
	state: &mut Saved,
	mut notice: Notice,
	key: String,
	producer: Option<Uuid>,
) -> Result<()> {
	instruct_seat(tx, state, &mut notice).await?;
	let recipient = notice.recipient.clone();
	let mut delivered = BTreeSet::new();
	for (key, part) in by_request(state, notice, &key) {
		if let Some(held) = part.messages.iter().find_map(NoticeText::exchange)
			&& delivered.insert((held.exchange, part.request.clone()))
		{
			let who = recipient
				.as_deref()
				.ok_or_else(|| Error::Internal("a held team exchange has no recipient".into()))?;
			let member = state
				.runtime
				.members
				.get(who)
				.or_else(|| state.runtime.draining_members.get(who))
				.filter(|member| member.run == Some(held.receiver))
				.ok_or(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::AuthorityChanged,
				))?;
			let task = member.task;
			let receives_node_inputs = member.receives_node_inputs;
			let sender = RunInput::read_run(&mut **tx, held.author)
				.await?
				.metadata()
				.executor_subject(store.deployment.as_str());
			crate::apps::identity::models::AuthorizationRunRead::lock_source_in(
				&mut **tx,
				held.receiver,
				held.link,
			)
			.await?;
			let (message, key) = publish_notice(
				&mut **tx,
				state,
				state.state.sequence,
				AddressedNotice {
					source: held.link,
					receiver: Some(held.receiver),
					sender: &sender,
					origin: NoticeOrigin::Deferred(held),
					texts: &part.messages,
				},
				key,
			)
			.await?;
			work_queues::admit_notice_message(store, tx, held.receiver, &message, &key).await?;
			work_queues::deliveries::bind_member(
				&mut state.runtime,
				who,
				task,
				message.id,
				&part.pieces,
			);
			wake(
				tx,
				state,
				who.to_owned(),
				None,
				receives_node_inputs,
				format!("wake:{key}"),
			)
			.await?;
			continue;
		}
		let notice = Notice {
			recipient: recipient.clone(),
			messages: part.messages,
			pieces: part.pieces,
		};
		deliver_queue_part(store, tx, state, notice, key, part.author.or(producer)).await?;
	}
	Ok(())
}

/// Name the parts of one release independently so that an Ask, author or
/// file exchange can never replace another one under the same delivery key.
fn by_request(state: &Saved, notice: Notice, key: &str) -> Vec<(String, NoticePart)> {
	let Notice {
		recipient,
		messages,
		pieces,
	} = notice;
	let parts = match &recipient {
		Some(who) => state.runtime.work.split_by_request(who, messages, &pieces),
		None => vec![NoticePart {
			request: None,
			author: None,
			messages,
			pieces,
		}],
	};
	let mut copies = BTreeMap::<Option<String>, usize>::new();
	parts
		.into_iter()
		.map(|part| {
			let mut key = aidash_domain::run_input::ask_notice_key(key, part.request.as_deref());
			let copy = copies.entry(part.request.clone()).or_default();
			if *copy > 0 {
				key = format!("{key}:copy-{copy}");
			}
			*copy += 1;
			(key, part)
		})
		.collect()
}

async fn deliver_queue_part(
	store: &crate::store::Store,
	tx: &mut crate::database::native::Transaction,
	state: &mut Saved,
	notice: Notice,
	key: String,
	producer: Option<Uuid>,
) -> Result<()> {
	let texts = notice.messages;
	let content = render_texts(&texts);
	let Some(who) = notice.recipient else {
		let conductor = state
			.runtime
			.conductor
			.ok_or_else(|| Error::Internal("a team has no Conductor Run".into()))?;
		let receiver = RunInput::read_run(&mut **tx, conductor).await?;
		// A seat can finish after its Conductor's Run has ended.
		if receiver.execution_lifecycle().is_terminal() {
			return work_queues::leave_notice_in(
				store,
				tx,
				&receiver,
				&texts,
				&key,
				producer,
				state.cause(),
			)
			.await;
		}
		return work_queues::deliver_notice_in(
			store,
			tx,
			conductor,
			&texts,
			key,
			producer,
			state.cause(),
		)
		.await;
	};
	if let Some(Participant::Node { node, .. }) =
		state.document.participants.iter().find(|p| p.id() == who)
	{
		// Settlement has only the store transaction. Reserve these pieces
		// until the post-commit dispatcher has the creator's live authority.
		work_queues::deliveries::bind_node(&mut state.runtime, &who, &key, None);
		let delivery = work_queues::PendingNode::Notice {
			seat: who,
			target: aidash_domain::nodes::NodeAddress::parse(node)?,
			content: texts,
		};
		// The Fold releases the Node's pieces into runtime work. Journal that
		// change in this transaction before NodeDelivery binds them by key.
		state.append_item_progress(&mut **tx).await?;
		state
			.change(
				&mut **tx,
				JournalChange::NodeDelivery {
					key: key.clone(),
					delivery: Some(Box::new(delivery)),
				},
				format!("node-notice:{key}"),
			)
			.await?;
		return Ok(());
	}
	let member = state
		.runtime
		.members
		.get(&who)
		.or_else(|| state.runtime.draining_members.get(&who))
		.ok_or_else(|| Error::Internal("a team member is missing from the runtime".into()))?;
	let receives_node_inputs = member.receives_node_inputs;
	let thread = goals::task(&mut **tx, member.task, false).await?.thread_id;
	let pending = if let Some(run) = member.run {
		work_queues::deliver_notice_in(
			store,
			tx,
			run,
			&texts,
			key.clone(),
			producer,
			state.cause(),
		)
		.await?;
		work_queues::expert::AskDelivery::bind_initial(&mut **tx, run, &key, member.task).await?;
		None
	} else {
		let message = Message::publish_message(
			&mut **tx,
			crate::apps::workspaces::models::NewMessage {
				thread,
				sender: "system",
				content: &content,
				key: Some(&key),
				publisher: Publisher::notice(&texts, producer),
				cause: state.cause(),
			},
			aidash_domain::provenance::Audience::Thread(thread),
		)
		.await?;
		Some((message.id, key.clone()))
	};
	let task = member.task;
	// A seat without a Run gets the message when it starts. No later message carries
	// this work, so it is bound now and the ledger proves it.
	work_queues::deliveries::bind_member(
		&mut state.runtime,
		&who,
		task,
		Message::keyed_id(thread, &key),
		&notice.pieces,
	);
	wake(
		tx,
		state,
		who,
		pending,
		receives_node_inputs,
		format!("wake:{key}"),
	)
	.await
}

/// End the wait of member `who`, which has got new input.
pub(super) async fn wake(
	tx: &mut crate::database::native::Transaction,
	state: &mut Saved,
	who: String,
	pending: Option<(Uuid, String)>,
	receives_node_inputs: bool,
	key: String,
) -> Result<()> {
	let journaled_member = state.state.members.contains_key(&who);
	if journaled_member {
		state
			.change(
				&mut **tx,
				JournalChange::Woken {
					participant: who.clone(),
					pending: pending.clone(),
					receives_node_inputs,
				},
				key,
			)
			.await?;
	}
	let member = state
		.runtime
		.members
		.get_mut(&who)
		.or_else(|| state.runtime.draining_members.get_mut(&who))
		.ok_or_else(|| Error::Internal("a team member is missing from the runtime".into()))?;
	member.returned = false;
	if journaled_member {
		member
			.pending
			.clone_from(&state.state.members[&who].pending);
	} else if let Some(item) = pending {
		member.pending.push(item);
	}
	Ok(())
}

fn append_exchange_summary(content: &mut String, files: &[ChannelAttachment], key: &str) {
	content.push_str(&exchange_summary(files, |file| {
		ChannelAttachment::exchanged_id(file.id, key)
	}));
}

/// The host's list of the files of an exchange, which ends the text of its message.
pub(super) fn exchange_summary(
	files: &[ChannelAttachment],
	id: impl Fn(&ChannelAttachment) -> Uuid,
) -> String {
	let files = files
		.iter()
		.map(|file| ExchangedFile {
			filename: file.filename.clone(),
			attachment: id(file),
			sha256: file.sha256.clone(),
			bytes: file.size_bytes,
		})
		.collect();
	format!(
		"\n\n{}",
		TeamNotice::ThreadAttachments { files }.notice().render()
	)
}

#[expect(
	clippy::too_many_arguments,
	reason = "The cause names the originating Journal event across the entire fan-out"
)]
async fn deliver_local(
	access: &mut Access,
	f: &Federation,
	causing_sequence: u64,
	state: &mut Saved,
	notice: Notice,
	sender: &str,
	origin: NoticeOrigin<'_>,
	key: String,
) -> Result<()> {
	let recipient = notice.recipient.clone();
	let parts = by_request(state, notice, &key);
	let origins = part_origins(origin, &key, &parts);
	for ((key, part), (origin, author)) in parts.iter().zip(origins) {
		let subject = match author {
			Some(author) => Some(work_queues::author_subject(&mut **access.tx, f, author).await?),
			None => None,
		};
		deliver_local_part(
			access,
			f,
			causing_sequence,
			state,
			Notice {
				recipient: recipient.clone(),
				messages: part.messages.clone(),
				pieces: part.pieces.clone(),
			},
			subject.as_deref().unwrap_or(sender),
			origin,
			key.clone(),
		)
		.await?;
	}
	Ok(())
}

struct AddressedNotice<'a> {
	source: Uuid,
	receiver: Option<Uuid>,
	sender: &'a str,
	origin: NoticeOrigin<'a>,
	texts: &'a [NoticeText],
}

/// Both a normal team action and a Work Queue settlement can release a
/// standing member's waiting work. They publish the same addressed copy.
async fn publish_notice(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	state: &Saved,
	causing_sequence: u64,
	notice: AddressedNotice<'_>,
	key: String,
) -> Result<(aidash_domain::Message, String)> {
	let AddressedNotice {
		mut source,
		receiver,
		sender,
		origin,
		texts,
	} = notice;
	let restored;
	let exchange = match origin {
		NoticeOrigin::Exchange(_, files, link) => Some((files, link)),
		NoticeOrigin::Deferred(held) => {
			if receiver != Some(held.receiver)
				|| !link_memberships(state).contains(&(held.receiver, held.link))
			{
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::AuthorityChanged,
				));
			}
			let stream = state
				.stream
				.as_ref()
				.ok_or_else(|| Error::Internal("Missing Subnode stream".into()))?;
			restored = ChannelAttachment::exchange_source(tx, &stream.tenant, sender, held).await?;
			Some((restored.as_slice(), Some(held.link)))
		}
		_ => None,
	};
	// When the Aidash file list follows, the words before it are marked.
	let mut content = if exchange.is_some() {
		render_quoted(texts)
	} else {
		render_texts(texts)
	};
	let mut key = key;
	if let Some((files, link)) = exchange {
		if let Some(link) = link {
			source = link;
		}
		key.push_str(aidash_domain::run_input::TEAM_FILE_EXCHANGE_SUFFIX);
		append_exchange_summary(&mut content, files, &key);
	}

	// A normal Pass can release a queue manifest that waited at a join.
	// The final sender alone cannot own those earlier authors' words.
	let publisher = match origin {
		NoticeOrigin::Run(run) | NoticeOrigin::Exchange(run, ..) => {
			match Publisher::notice(texts, Some(run)) {
				combined @ Publisher::Combined(_) => combined,
				_ => Publisher::Run(run),
			}
		}
		NoticeOrigin::Deferred(held) => Publisher::Run(held.author),
		NoticeOrigin::Requester(_) => Publisher::Person,
		NoticeOrigin::System => Publisher::notice(texts, None),
	};
	let audience = receiver
		.map(aidash_domain::provenance::Audience::Run)
		.unwrap_or(aidash_domain::provenance::Audience::Thread(source));
	let (message, inserted) = Message::publish_message_keyed(
		&mut *tx,
		crate::apps::workspaces::models::NewMessage {
			thread: source,
			sender,
			content: &content,
			key: Some(&key),
			publisher,
			cause: state.cause_at(causing_sequence),
		},
		audience,
	)
	.await?;
	if inserted && let NoticeOrigin::Requester(original) = origin {
		crate::apps::workspaces::models::ChannelAttachment::copy_message(
			&mut *tx, original, &message,
		)
		.await?;
	}
	if inserted && let Some((files, _)) = exchange {
		ChannelAttachment::copy_exchange(&mut *tx, files, &message, &key).await?;
	}
	Ok((message, key))
}

/// The origin of each part of a notice from `origin`, with the Run that wrote the part
/// when that is another one.
fn part_origins<'a>(
	origin: NoticeOrigin<'a>,
	key: &str,
	parts: &'a [(String, NoticePart)],
) -> Vec<(NoticeOrigin<'a>, Option<Uuid>)> {
	// The files of an Ask go with that Ask, not with older ones that were held back.
	let own = match origin {
		NoticeOrigin::Exchange(run, ..) => own_ask(key, run).filter(|own| {
			parts
				.iter()
				.any(|(_, part)| part.request.as_ref() == Some(own))
		}),
		_ => None,
	};
	// The host's own words of a Pass need no second copy of the files.
	let passed = match origin {
		NoticeOrigin::Exchange(run, ..) => parts.iter().any(|(_, part)| {
			part.request.is_none()
				&& part.author == Some(run)
				&& !part.messages.iter().any(|text| text.exchange().is_some())
		}),
		_ => false,
	};
	let mut delivered = BTreeSet::new();
	parts
		.iter()
		.map(|(_, part)| {
			if let Some(held) = part.messages.iter().find_map(NoticeText::exchange) {
				// A Pass can carry distinct Asks. An External Agent must be
				// able to read its copy under the key of each such Ask.
				let source = if delivered.insert((held.exchange, part.request.clone())) {
					NoticeOrigin::Deferred(held)
				} else {
					NoticeOrigin::Run(held.author)
				};
				return (source, Some(held.author));
			}
			let origin = match origin {
				NoticeOrigin::Exchange(run, ..)
					if passed && part.request.is_none() && part.author.is_none() =>
				{
					NoticeOrigin::Run(run)
				}
				NoticeOrigin::Exchange(run, ..) if own.is_some() && part.request != own => {
					NoticeOrigin::Run(run)
				}
				// The person wrote the rest of the notice, not another one's Ask.
				NoticeOrigin::Requester(_) if part.request.is_some() => NoticeOrigin::System,
				origin => origin,
			};
			// Work can wait at a join until another Run releases it. The Run that wrote
			// it stays its producer, because the Read Recheck follows the producer's
			// reads (ADR 0221). The files of an exchange belong to the Run that sent
			// them.
			let sender = match origin {
				NoticeOrigin::Run(run) | NoticeOrigin::Exchange(run, ..) => Some(run),
				NoticeOrigin::Deferred(held) => Some(held.author),
				NoticeOrigin::Requester(_) | NoticeOrigin::System => None,
			};
			match part.author.filter(|author| Some(*author) != sender) {
				Some(author) => (NoticeOrigin::Run(author), Some(author)),
				None => (origin, None),
			}
		})
		.collect()
}

/// The ID of the Ask that `run` made in the operation of a notice key
/// `<prefix><run>:<operation>:<index>`.
fn own_ask(key: &str, run: Uuid) -> Option<String> {
	let (operation, _) = key
		.strip_prefix(aidash_domain::run_input::TEAM_NOTICE_PREFIX)?
		.strip_prefix(&format!("{run}:"))?
		.rsplit_once(':')?;
	Some(topology::team::ask_request_id(run, operation))
}

#[expect(
	clippy::too_many_arguments,
	reason = "The cause names the originating Journal event across the entire fan-out"
)]
async fn deliver_local_part(
	access: &mut Access,
	f: &Federation,
	causing_sequence: u64,
	state: &mut Saved,
	notice: Notice,
	sender: &str,
	origin: NoticeOrigin<'_>,
	key: String,
) -> Result<()> {
	// New input ends a member's wait after `work_return`.
	if let Some(who) = notice.recipient.as_deref() {
		if let Some(member) = state.runtime.members.get_mut(who) {
			member.returned = false;
		} else if let Some(member) = state.runtime.draining_members.get_mut(who) {
			member.returned = false;
		}
	}
	let mut admitted = true;
	let (id, source) = match &notice.recipient {
		Some(who) => {
			let member = state
				.runtime
				.members
				.get(who)
				.or_else(|| state.runtime.draining_members.get(who))
				.ok_or_else(|| {
					Error::Internal("a team member is missing from the runtime".into())
				})?;
			let task = goals::task(&mut **access.tx, member.task, false).await?;
			(member.run, task.thread_id)
		}
		None => {
			let id = state
				.runtime
				.conductor
				.ok_or_else(|| Error::Internal("a team has no Conductor Run".into()))?;
			let run = RunInput::queue_receiver(&mut **access.tx, id).await?;
			// An admitted Conductor uses its private receiving Card here.
			let source = if run.is_local(f.config.deployment.as_str()) {
				run.thread_id
			} else {
				crate::apps::workspaces::repositories::conducted::received_root(access, id)
					.await?
					.ok_or_else(|| Error::Internal("the Card of a team is missing".into()))?
					.thread_id
			};
			// A seat can finish after its Conductor's Run has ended. That Run
			// takes no input, so the Message stays on the Thread.
			admitted = !run.execution_lifecycle().is_terminal();
			(Some(id), source)
		}
	};
	let (message, key) = publish_notice(
		&mut **access.tx,
		state,
		causing_sequence,
		AddressedNotice {
			source,
			receiver: id,
			sender,
			origin,
			texts: &notice.messages,
		},
		key,
	)
	.await?;
	if let Some(id) = id
		&& admitted
	{
		admit_notice(access, f, id, &message, &key).await?;
	}
	if let Some(participant) = notice.recipient {
		let task = state
			.runtime
			.members
			.get(&participant)
			.or_else(|| state.runtime.draining_members.get(&participant))
			.ok_or_else(|| Error::Internal("a team member is missing from the runtime".into()))?
			.task;
		work_queues::deliveries::bind_member(
			&mut state.runtime,
			&participant,
			task,
			message.id,
			&notice.pieces,
		);
		let m = state
			.runtime
			.members
			.get_mut(&participant)
			.or_else(|| state.runtime.draining_members.get_mut(&participant))
			.ok_or_else(|| Error::Internal("a team member is missing from the runtime".into()))?;
		let pending = id.is_none().then(|| (message.id, key.clone()));
		if let Some(item) = &pending {
			m.pending.push(item.clone());
		}
		let receives_node_inputs = m.receives_node_inputs;
		if state.state.members.contains_key(&participant) {
			state
				.change(
					&mut **access.tx,
					JournalChange::Woken {
						participant,
						pending,
						receives_node_inputs,
					},
					format!("wake:{key}"),
				)
				.await?;
		}
	}
	Ok(())
}

pub(super) struct ExternalItemTarget {
	pub(super) queue: String,
	pub(super) item: String,
	pub(super) request_id: String,
	asker: String,
	thread: String,
	link_thread: Option<Uuid>,
	asker_task: Uuid,
	asker_run: Option<Uuid>,
	asker_agent: Option<EntityRef>,
}

/// The team a seat's Run works in, if it has one.
async fn seat_team(access: &mut Access, run: &Run) -> Result<Option<Saved>> {
	let Some(root) = parent_thread(access, run.thread_id).await? else {
		return Ok(None);
	};
	saved(access, root).await
}

pub(crate) async fn in_team(access: &mut Access, run: &Run) -> Result<bool> {
	Ok(parent_thread(access, run.thread_id).await?.is_some())
}

/// Refuse a direct seat's Run whose Topology no longer gives it that seat.
pub(crate) async fn require_current_seat(access: &mut Access, run: &Run) -> Result<()> {
	let seat = run
		.context
		.external_agent_seat()
		.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted,
		))?;
	let aidash_domain::external_agent::ExternalAgentAuthorizationBasis::DirectSeat {
		seat_id, ..
	} = &seat.authorization
	else {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted,
		));
	};
	seat_team(access, run)
		.await?
		.is_some_and(|team| {
			team.state
				.seats_external_agent(run.id, seat_id, &seat.entry)
		})
		.then_some(())
		.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::AuthorityChanged,
		))
}

/// What waits for this seat's answer: its item's work, or its team's work and the
/// Asks other items sent to it.
pub(crate) async fn seat_work(
	access: &mut Access,
	run: &Run,
) -> Result<aidash_application::ports::execution::ExternalAgentSeatWork> {
	let Some(team) = seat_team(access, run).await? else {
		return Ok(Default::default());
	};
	let runtime = &team.runtime;
	let mut held = aidash_application::ports::execution::ExternalAgentSeatWork::default();
	let mut take = |requests: Vec<topology::team::HeldRequest>| {
		for request in requests {
			match request.request_id {
				Some(id) => {
					held.open_requests.insert(id);
				}
				None => held.unkeyed = true,
			}
		}
	};
	if let Some((queue, item, who)) = work_queues::participant_location(runtime, run.task_id) {
		take(
			runtime.queues[&queue].executions[&item]
				.work
				.held_requests(&who),
		);
		return Ok(held);
	}
	let Some(who) = runtime
		.members
		.iter()
		.chain(&runtime.draining_members)
		.find(|(_, member)| member.task == run.task_id && member.run == Some(run.id))
		.map(|(who, _)| who)
	else {
		return Ok(held);
	};
	take(runtime.work.held_requests(who));
	held.open_requests.extend(
		runtime
			.queues
			.values()
			.flat_map(|queue| queue.executions.values())
			.filter(|item| !item.phase.is_terminal())
			.flat_map(|item| &item.open_requests)
			.filter(|request| {
				request.target == *who
					&& request.kind == work_queues::OpenRequestKind::ExternalMember
			})
			.map(|request| request.request_id.clone()),
	);
	Ok(held)
}

/// What the seat's Work Queue item declares as input, and the folder that holds
/// what its participants wrote so far.
pub(crate) async fn seat_item(
	access: &mut Access,
	run: &Run,
) -> Result<Option<(Vec<topology::QueueItemInputValue>, String)>> {
	let Some(team) = seat_team(access, run).await? else {
		return Ok(None);
	};
	let Some((queue, item, _)) = work_queues::participant_location(&team.runtime, run.task_id)
	else {
		return Ok(None);
	};
	Ok(team.runtime.queues[&queue]
		.state
		.items
		.get(&item)
		.map(|item| (item.spec.inputs.clone(), item.output_dir.clone())))
}

fn find_external_item_request(
	state: &Saved,
	who: &str,
	request_id: Option<&str>,
) -> Result<Option<ExternalItemTarget>> {
	use topology::team::{PieceOrigin, resolve_reply};
	let mut matches = Vec::new();
	for (queue, rt) in &state.runtime.queues {
		for (item, exec) in &rt.executions {
			if exec.phase.is_terminal() {
				continue;
			}
			for req in &exec.open_requests {
				if req.target == who
					&& req.kind == work_queues::OpenRequestKind::ExternalMember
					&& request_id.is_none_or(|key| req.request_id == key)
				{
					matches.push((queue, item, exec, req));
				}
			}
		}
	}
	let Some((queue, item, exec, req)) = matches.first().copied() else {
		return Ok(None);
	};
	resolve_reply(
		request_id,
		state
			.runtime
			.work
			.ready_origins(who, None)
			.chain(matches.iter().map(|(_, _, _, r)| PieceOrigin::Ask {
				asker: &r.asker,
				thread: Some(&r.thread),
				request_id: Some(&r.request_id),
			})),
	)
	.map_err(|e| {
		Error::ToolRefused(
			TeamToolRefusal::ExternalItemUnanswerable {
				words: e.message().into(),
			}
			.refused(),
		)
	})?;
	let link_thread = exec
		.links
		.get(&req.thread)
		.or_else(|| state.runtime.links.get(&req.thread))
		.copied();
	let part = exec.participants.get(&req.asker);
	let asker_task = part.map_or(req.asker_task, |p| p.task);
	let asker_run = part.and_then(|p| p.run);
	let doc = exec.pinned_document().unwrap_or(&state.document);
	let asker_agent = doc.participants.iter().find_map(|p| match p {
		Participant::Agent { id, agent, .. }
		| Participant::ExternalAgent {
			id,
			external_agent: agent,
			..
		} if id == &req.asker => EntityRef::parse_short(agent),
		_ => None,
	});
	Ok(Some(ExternalItemTarget {
		queue: queue.clone(),
		item: item.clone(),
		request_id: req.request_id.clone(),
		asker: req.asker.clone(),
		thread: req.thread.clone(),
		link_thread,
		asker_task,
		asker_run,
		asker_agent,
	}))
}

fn parse_named_result(input: &Value) -> Result<Option<&str>> {
	input
		.get("result")
		.map(|result| {
			result
				.as_str()
				.filter(|name| !name.trim().is_empty())
				.ok_or_else(|| Error::ToolRefused(CallRefusal::ConfirmedResultMissing.refused()))
		})
		.transpose()
}

async fn check_file_exchange_recipient(
	access: &mut Access,
	sender_run: &Run,
	link_thread: Uuid,
	recipient_task: Uuid,
	recipient_run: Uuid,
	recipient_agent: &EntityRef,
) -> Result<()> {
	let receiver = goals::task(&mut **access.tx, recipient_task, false).await?;
	let chain = super::recipient_subjects(access, recipient_run).await?;
	let context = std::mem::replace(
		&mut access.context,
		json!({"thread_id": link_thread, "task_id": sender_run.task_id}),
	);
	let can_publish = async {
		let link = access.thread(link_thread).await?;
		access.require(&link, "message.create").await
	}
	.await;
	access.context = context;
	can_publish?;
	super::check_handoff_visibility(
		access,
		&sender_run.metadata(),
		recipient_agent,
		&receiver,
		chain,
		Some(link_thread),
	)
	.await
}

#[allow(clippy::too_many_arguments)]
async fn stage_and_archive_exchange(
	access: &mut Access,
	f: &Federation,
	run: &Run,
	root: Uuid,
	plan_root: Option<Uuid>,
	key: &str,
	text: &str,
	exchange: Option<&ExchangeFiles>,
	input: &Value,
	cause: Option<(i64, &str, Uuid)>,
) -> Result<(aidash_domain::Message, Vec<ChannelAttachment>)> {
	access
		.require_thread(run.thread_id, "message.create")
		.await?;
	let sender = run.executor_subject(f.config.deployment.as_str());
	let publication_key = if exchange.is_some() {
		format!("team-file-source:{key}")
	} else {
		format!("team-result:{key}")
	};
	// An exchange's source is the sender's archive copy. The link post and
	// addressed notices deliver the reply. Publishing the source to the whole
	// Subnode also puts it in unrelated participants' Thread previews.
	let audience = if exchange.is_some() && input.get("result").is_none() {
		aidash_domain::provenance::Audience::Run(run.id)
	} else {
		// A named Task Plan result uses this very message as its confirmed version.
		crate::store::Store::resolve_run_audience(&mut **access.tx, Some(run.id), run.thread_id)
			.await?
	};
	let message = Message::publish_message(
		&mut **access.tx,
		crate::apps::workspaces::models::NewMessage {
			thread: run.thread_id,
			sender: &sender,
			content: text,
			key: Some(&publication_key),
			publisher: Publisher::Run(run.id),
			cause,
		},
		audience,
	)
	.await?;
	let Some(exchange) = exchange else {
		return Ok((message, Vec::new()));
	};
	let files = exchange.attach(access, f, run, &message).await?;
	let task = crate::apps::workspaces::repositories::conducted::latest_root(access, root)
		.await?
		.ok_or_else(|| Error::Internal("the Card of a team is missing".into()))?;
	let root_task = if let Some(plan_root) = plan_root {
		crate::apps::workspaces::repositories::conducted::latest_root(access, plan_root)
			.await?
			.ok_or_else(|| Error::Internal("the Card of a team is missing".into()))?
			.id
	} else {
		task.id
	};
	crate::apps::drives::jobs::archive_exchange(
		access,
		run,
		root_task,
		exchange.id,
		&message,
		&files,
	)
	.await?;
	Ok((message, files))
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn post_to_thread(
	access: &mut Access,
	run: &Run,
	sender: &str,
	thread: Uuid,
	text: &str,
	post_key: &str,
	cause: Option<(i64, &str, Uuid)>,
	audience: aidash_domain::provenance::Audience,
) -> Result<(aidash_domain::Message, bool)> {
	let (message, inserted) = Message::publish_message_keyed(
		&mut **access.tx,
		crate::apps::workspaces::models::NewMessage {
			thread,
			sender,
			content: text,
			key: Some(post_key),
			publisher: Publisher::Run(run.id),
			cause,
		},
		audience,
	)
	.await?;
	Ok((message, inserted))
}

/// Publishing the source message and scheduling its Drive copy take a shared
/// Subnode lock. Pending item delivery then needs the creator Run and the same
/// Subnode for update. Take that pair first, since even NOWAIT cannot upgrade
/// a shared lock in this transaction (ADR 0256).
async fn prelock_item_publication(access: &mut Access, state: &Saved) -> Result<()> {
	let subnode = state
		.subnode
		.ok_or_else(|| Error::Internal("a Queue has no Subnode".into()))?;
	crate::apps::identity::repositories::subnodes::lock_for_queue(
		&mut **access.tx,
		&access.identity.tenant,
		subnode,
	)
	.await?;
	Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn participate_external_item_reply(
	access: &mut Access,
	f: &Federation,
	state: &mut Saved,
	run: &Run,
	root: Uuid,
	plan_root: Option<Uuid>,
	key: &str,
	who: &str,
	text: &str,
	input: &Value,
	file_exchange: Option<&ExchangeFiles>,
	target: ExternalItemTarget,
) -> Result<Value> {
	let named_result = parse_named_result(input)?;
	let exit_return = state.document.exit_points.contains(&who.to_owned());
	if named_result.is_some() && (!exit_return || plan_root.is_none()) {
		return Err(Error::ToolRefused(
			TeamToolRefusal::ResultNotFromExitPoint.refused(),
		));
	}
	let board_readers: Vec<String> = {
		let pinned = state
			.runtime
			.queues
			.get(&target.queue)
			.and_then(|q| q.executions.get(&target.item))
			.and_then(work_queues::ItemExecution::pinned_document)
			.unwrap_or(&state.document);
		pinned
			.threads
			.iter()
			.find(|t| t.id == target.thread && t.wake.is_some())
			.map(|board| {
				let readers = match &board.wake {
					Some(topology::Wake::All) => board.participants.clone(),
					Some(topology::Wake::Moderator(m)) if m != who => vec![m.clone()],
					_ => Vec::new(),
				};
				readers
					.into_iter()
					.filter(|r| {
						r != who
							&& r != &target.asker && (state.runtime.members.contains_key(r)
							|| state.runtime.draining_members.contains_key(r))
					})
					.collect()
			})
			.unwrap_or_default()
	};

	let mut files = Vec::new();
	let mut archive = None;
	let mut confirmed = None;
	let mut dispatch = Vec::new();
	let sender_subject = run
		.metadata()
		.executor_subject(f.config.deployment.as_str());

	if file_exchange.is_some() || named_result.is_some() {
		prelock_item_publication(access, state).await?;
		if file_exchange.is_some() {
			let link_thread = target.link_thread.ok_or_else(|| {
				Error::ToolRefused(TeamToolRefusal::FileRecipientNotRelated.refused())
			})?;
			let receiver_run = target.asker_run.ok_or_else(|| {
				Error::ToolRefused(
					TeamToolRefusal::FileRecipientWithoutRun {
						words: target.asker.to_string(),
					}
					.refused(),
				)
			})?;
			let receiver_agent = target.asker_agent.as_ref().ok_or_else(|| {
				Error::Internal("a queued question has no asker to receive its files".into())
			})?;
			check_file_exchange_recipient(
				access,
				run,
				link_thread,
				target.asker_task,
				receiver_run,
				receiver_agent,
			)
			.await?;
			for reader in &board_readers {
				let member = state
					.runtime
					.members
					.get(reader)
					.or_else(|| state.runtime.draining_members.get(reader))
					.filter(|member| member.run.is_some())
					.ok_or_else(|| {
						Error::ToolRefused(
							TeamToolRefusal::FileRecipientWithoutRun {
								words: reader.to_string(),
							}
							.refused(),
						)
					})?;
				let member_run = member
					.run
					.ok_or_else(|| Error::Internal("a team member has no Run".into()))?;
				check_file_exchange_recipient(
					access,
					run,
					link_thread,
					member.task,
					member_run,
					&member.agent,
				)
				.await?;
			}
		}
		let (source_msg, attached) = stage_and_archive_exchange(
			access,
			f,
			run,
			root,
			plan_root,
			key,
			text,
			file_exchange,
			input,
			state.cause(),
		)
		.await?;
		files = attached;
		archive = file_exchange.map(|files| files.id);
		if let (Some(name), Some(plan_root)) = (named_result, plan_root) {
			dispatch =
				super::plan::confirm_exit(access, f, plan_root, root, who, name, &source_msg)
					.await?;
			confirmed = Some(source_msg.id);
		}
	}

	let item_task_id = state
		.runtime
		.queues
		.get(&target.queue)
		.and_then(|q| q.state.items.get(&target.item))
		.and_then(|r| r.child_task_id);
	let (mut output, returned) = if files.is_empty() {
		if let Some(link_thread) = target.link_thread {
			let audience = item_task_id
				.map(aidash_domain::provenance::Audience::Item)
				.ok_or_else(|| {
					Error::Conflict("a started Work Queue item has no child Task".into())
				})?;
			post_to_thread(
				access,
				run,
				&sender_subject,
				link_thread,
				text,
				&format!("team-post:{key}:{link_thread}"),
				state.cause(),
				audience,
			)
			.await?;
		}
		work_queues::answer_external_item_request(access, f, state, run, who, &target, text).await?
	} else {
		let link_thread = target.link_thread.ok_or_else(|| {
			Error::Internal("a queued question has no asker to receive its files".into())
		})?;
		let item_audience = item_task_id
			.map(aidash_domain::provenance::Audience::Item)
			.ok_or_else(|| Error::Conflict("a started Work Queue item has no child Task".into()))?;
		let receiver_run = target.asker_run.ok_or_else(|| {
			Error::Internal("a queued question has no asker to receive its files".into())
		})?;
		let receiver_task = goals::task(&mut **access.tx, target.asker_task, false).await?;
		let receiver_run_row = RunInput::queue_receiver(&mut **access.tx, receiver_run).await?;
		let receiver_live = !receiver_task.status.is_terminal()
			&& !receiver_run_row.metadata().phase.is_terminal()
			&& receiver_run_row.control != aidash_domain::RunControl::Cancelled;
		let post_key = format!("team-post:{key}:{link_thread}");

		let (preview_wakes_asker, doc) = {
			let exec = state
				.runtime
				.queues
				.get(&target.queue)
				.and_then(|q| q.executions.get(&target.item))
				.ok_or_else(|| {
					Error::Internal("the Queue journal lacks an item execution".into())
				})?;
			let doc = exec.pinned_document().unwrap_or(&state.document).clone();
			let mut preview_work = exec.work.clone();
			let preview_notices = preview_work
				.answer_request(&doc, who, &target.request_id, text)
				.map_err(refusal)?;
			let wakes_asker = preview_notices
				.iter()
				.any(|n| n.recipient.as_deref() == Some(target.asker.as_str()));
			(wakes_asker, doc)
		};

		if receiver_live && preview_wakes_asker {
			post_to_thread(
				access,
				run,
				&sender_subject,
				link_thread,
				text,
				&post_key,
				state.cause(),
				item_audience,
			)
			.await?;
			let notices = state
				.runtime
				.queues
				.get_mut(&target.queue)
				.and_then(|q| {
					q.update_progress(&target.item, |prog| {
						let notices = prog
							.work
							.answer_request(&doc, who, &target.request_id, text)
							.map_err(refusal)?;
						prog.open_requests
							.retain(|r| r.request_id != target.request_id);
						work_queues::push_progress_event(
							prog,
							"work_return",
							Some(who.to_owned()),
							notices.first().and_then(|n| n.recipient.clone()),
							None,
							None,
							Some(target.request_id.clone()),
							None,
						);
						Ok::<_, Error>(notices)
					})
				})
				.ok_or_else(|| {
					Error::Internal("the Queue journal lacks an item progress".into())
				})??;
			let exchange_key = format!(
				"{}{}:{key}:0{}",
				aidash_domain::run_input::TEAM_NOTICE_PREFIX,
				run.id,
				aidash_domain::run_input::TEAM_FILE_EXCHANGE_SUFFIX
			);
			let mut exchange_content = notices
				.iter()
				.find(|n| n.recipient.as_deref() == Some(target.asker.as_str()))
				.map(|n| render_quoted(&n.messages))
				.unwrap_or_else(|| render_quoted(&[NoticeText::agent(text)]));
			append_exchange_summary(&mut exchange_content, &files, &exchange_key);
			let exchange_audience = aidash_domain::provenance::Audience::Run(receiver_run);
			let (exchange_msg, inserted) = Message::publish_message_keyed(
				&mut **access.tx,
				crate::apps::workspaces::models::NewMessage {
					thread: link_thread,
					sender: &sender_subject,
					content: &exchange_content,
					key: Some(&exchange_key),
					publisher: Publisher::Run(run.id),
					cause: state.cause(),
				},
				exchange_audience,
			)
			.await?;
			if inserted {
				ChannelAttachment::copy_exchange(
					&mut **access.tx,
					&files,
					&exchange_msg,
					&exchange_key,
				)
				.await?;
			}
			admit_notice(access, f, receiver_run, &exchange_msg, &exchange_key).await?;
			let mut deliver_other = false;
			if let Some(q) = state.runtime.queues.get_mut(&target.queue) {
				q.update_progress(&target.item, |prog| {
					for notice in notices {
						if notice.recipient.as_deref() != Some(target.asker.as_str())
							&& notice.recipient.is_some()
						{
							prog.pending_notices.push(work_queues::PendingItemNotice {
								recipient: notice.recipient,
								messages: notice.messages,
								pieces: notice.pieces,
							});
							deliver_other = true;
						}
					}
				});
			}
			work_queues::journal_item_participant_updated(
				&f.store,
				&mut **access.tx,
				state,
				&target.queue,
				&target.item,
				&target.asker,
				work_queues::ItemParticipantStatus::Working,
				None,
				"reply-wake",
			)
			.await?;
			if deliver_other {
				work_queues::deliver_pending_item_work(
					access,
					f,
					state,
					run,
					&target.queue,
					&target.item,
				)
				.await?;
			}
		} else {
			let mut post_text = render_quoted(&[NoticeText::agent(text)]);
			append_exchange_summary(&mut post_text, &files, &post_key);
			let (post_msg, inserted) = post_to_thread(
				access,
				run,
				&sender_subject,
				link_thread,
				&post_text,
				&post_key,
				state.cause(),
				item_audience,
			)
			.await?;
			if inserted {
				ChannelAttachment::copy_exchange(&mut **access.tx, &files, &post_msg, &post_key)
					.await?;
			}
			crate::apps::identity::models::AuthorizationRunRead::record_sources(
				&mut **access.tx,
				receiver_run,
				link_thread,
				&[("message".into(), post_msg.id)],
			)
			.await?;
			let mut deliver_any = false;
			if let Some(q) = state.runtime.queues.get_mut(&target.queue) {
				let res = q.update_progress(&target.item, |prog| {
					let notices = prog
						.work
						.answer_request(&doc, who, &target.request_id, &post_text)
						.map_err(refusal)?;
					prog.open_requests
						.retain(|r| r.request_id != target.request_id);
					work_queues::push_progress_event(
						prog,
						"work_return",
						Some(who.to_owned()),
						notices.first().and_then(|n| n.recipient.clone()),
						None,
						None,
						Some(target.request_id.clone()),
						None,
					);
					for notice in notices {
						if notice.recipient.is_some() {
							prog.pending_notices.push(work_queues::PendingItemNotice {
								recipient: notice.recipient,
								messages: notice.messages,
								pieces: notice.pieces,
							});
							deliver_any = true;
						}
					}
					Ok::<(), Error>(())
				});
				if let Some(err) = res.and_then(Result::err) {
					return Err(err);
				}
			}
			if deliver_any {
				work_queues::deliver_pending_item_work(
					access,
					f,
					state,
					run,
					&target.queue,
					&target.item,
				)
				.await?;
			}
		}

		let more = !state.runtime.work.held_requests(who).is_empty()
			|| work_queues::holds_external_item_request(&state.runtime, who);
		let returned = WorkReturnOutcome::returned(more);
		let mut out = ToolOutcome::WorkReturn(returned).receipt();
		out["status"] = json!("returned");
		out["sent"] = json!(true);
		out["request_id"] = json!(target.request_id);
		(out, returned)
	};

	if !board_readers.is_empty()
		&& let Some(link_thread) = target.link_thread
	{
		let causing_sequence = state.state.sequence;
		let origin = if files.is_empty() {
			NoticeOrigin::Run(run.id)
		} else {
			NoticeOrigin::Exchange(run.id, &files, Some(link_thread))
		};
		for (idx, reader) in board_readers.into_iter().enumerate() {
			deliver_local(
				access,
				f,
				causing_sequence,
				state,
				Notice {
					recipient: Some(reader),
					messages: vec![
						TeamNotice::BoardNote {
							from: who.to_string(),
							thread: None,
						}
						.into(),
						NoticeText::agent(text.to_owned()),
					],
					pieces: Vec::new(),
				},
				&sender_subject,
				origin,
				format!(
					"{}{}:{key}:board:{idx}",
					aidash_domain::run_input::TEAM_NOTICE_PREFIX,
					run.id
				),
			)
			.await?;
		}
	}

	output["dispatch"] = json!(dispatch);
	if let Some(version) = confirmed {
		output["confirmed_version"] = json!(version);
		let name = named_result.unwrap_or("");
		deliver_local(
			access,
			f,
			state.state.sequence,
			state,
			Notice {
				recipient: None,
				messages: vec![
					TeamNotice::ResultConfirmed {
						participant: who.to_owned(),
						name: name.to_owned(),
						thread: run.thread_id,
						message: version,
					}
					.into(),
				],
				pieces: Vec::new(),
			},
			&sender_subject,
			if files.is_empty() {
				NoticeOrigin::Run(run.id)
			} else {
				NoticeOrigin::Exchange(run.id, &files, None)
			},
			format!(
				"{}{}:{key}:confirm",
				aidash_domain::run_input::TEAM_NOTICE_PREFIX,
				run.id
			),
		)
		.await?;
	}
	if let Some(job) = archive {
		output["drive_archive"] = json!({"job_id": job, "status": "pending"});
	}

	let returned_flag = returned == WorkReturnOutcome::ReturnedIdle;
	update_member_returned(state, who, run.task_id, returned_flag);
	if returned_flag && state.state.members.contains_key(who) && !state.state.work.unfinished(who) {
		state
			.append(
				&mut **access.tx,
				JournalChange::Routed(Route::NoteRead {
					participant: who.to_owned(),
					result: None,
				}),
				format!("{key}:returned"),
				Some(run.task_id),
				chrono::Utc::now(),
			)
			.await?;
	}
	state.runtime.last_change_at = Some(chrono::Utc::now());
	complete_draining_members_except(&f.store, access.tx.native_mut(), state, Some(run.task_id))
		.await?;
	let caller_drained = returned_flag && settle_draining_caller(state, who, run.task_id);
	let settled = if caller_drained {
		true
	} else if returned_flag && plan_root.is_some() && is_settled(state) {
		complete_returned_members(&f.store, access.tx.native_mut(), state, Some(run.task_id))
			.await?;
		true
	} else {
		false
	};
	if settled {
		output["team_settled"] = json!(true);
		ToolOutcome::TeamAction(TeamActionOutcome::TeamSettled).write_receipt(&mut output);
	}
	Ok(output)
}

pub(super) async fn notify_send_hold(
	access: &mut Access,
	f: &Federation,
	state: &mut Saved,
	event: &topology::journal::Event,
) -> Result<()> {
	if let Some(hold) = &event.send_hold {
		let notice = hold.notice();
		deliver_local(
			access,
			f,
			event.sequence,
			state,
			notice,
			"system",
			NoticeOrigin::System,
			format!("team-notice:send-hold:{}", event.dedup_key),
		)
		.await?;
	}
	Ok(())
}

/// The receipt of a call the team's journal refused.
pub(super) fn send_refusal(reason: &topology::journal::Refusal) -> Value {
	let refusal = ReceiptRefusal::Team(reason.clone());
	if *reason == topology::journal::Refusal::SendHeld {
		// Readers of the receipt match this code.
		json!({"status":"refused","code":"send_held","reason":"send_held","refusal":refusal})
	} else {
		json!({"status":"refused","code":"refused","reason":reason.to_string(),"refusal":refusal})
	}
}

pub(super) fn participate<'a>(
	access: &'a mut Access,
	f: &'a Federation,
	run: &'a Run,
	op: &'a str,
	input: Value,
	submitted: &'a Submission,
	key: &'a str,
) -> futures_util::future::BoxFuture<'a, Result<Value>> {
	Box::pin(participate_inner(access, f, run, op, input, submitted, key))
}

use topology::team::ask_request_id;

async fn participate_inner(
	access: &mut Access,
	f: &Federation,
	run: &Run,
	op: &str,
	input: Value,
	submitted: &Submission,
	key: &str,
) -> Result<Value> {
	let root = parent_thread(access, run.thread_id)
		.await?
		.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted,
		))?;
	let plan_root = parent_thread(access, root).await?;
	for card in plan_root.into_iter().chain([root]) {
		if matches!(op, "queue_delivery_read" | "queue_wave_read") {
			require_delivery_history(access, card).await?;
		} else {
			require_open_root(access, card).await?;
		}
	}
	let fresh = RunInput::queue_receiver(&mut **access.tx, run.id).await?;
	if fresh.phase().is_terminal() || fresh.control != aidash_domain::RunControl::Active {
		return Err(Error::Conflict(
			"The Participant's Run no longer accepts work.".into(),
		));
	}
	let mut state = saved(access, root).await?.ok_or(Error::ForbiddenBecause(
		aidash_domain::ForbiddenReason::NotGranted,
	))?;
	if state.runtime.stopped.is_some() {
		return Err(Error::ToolRefused(TeamToolRefusal::TeamStopped.refused()));
	}
	// Only a member of the Topology's live Subnode, in its Thread, may act.
	let subnode = state
		.subnode
		.ok_or_else(|| Error::Internal("the Subnode a team was applied to is missing".into()))?
		.0;
	SubnodeRecord::objects()
		.filter(SubnodeRecord::field_id().eq(subnode))
		.filter(SubnodeRecord::field_thread_id().eq(run.thread_id))
		.filter(SubnodeRecord::field_state().eq("active"))
		.all_with_executor(access.tx.native_mut())
		.await
		.map_err(reinhardt::core::exception::Error::from)
		.map_err(Error::from)?
		.pop()
		.ok_or_else(|| Error::Internal("the Subnode a team was applied to is missing".into()))?;
	let (who, in_queue_item) = if let Some(id) = state
		.runtime
		.members
		.iter()
		.chain(state.runtime.draining_members.iter())
		.find(|(_, m)| {
			m.run == Some(run.id)
				&& m.task == run.task_id
				&& m.agent.id == run.agent_id
				&& m.agent.version == run.agent_version
		})
		.map(|(id, _)| id.clone())
	{
		(id, false)
	} else {
		let id = work_queues::participant_for_task(&state.runtime, run.task_id).ok_or(
			Error::ForbiddenBecause(aidash_domain::ForbiddenReason::NotGranted),
		)?;
		(id, true)
	};
	// Reads always re-evaluate authority, even when the caller reuses a call key.
	if op == "queue_delivery_read" {
		return work_queues::deliveries::read(access, &state, run, &who, &input).await;
	}
	if op == "queue_wave_read" {
		return work_queues::deliveries::wave(access, &state, run, Some(&who), &input).await;
	}
	if op == "queue_delivery_ask" {
		// Delivery Follow-ups always check live authority first and deduplicate
		// through the Card Writer ledger (ADR 0274).
		let result =
			work_queues::follow_up::ask(access, f, &mut state, run, root, &who, &input, key)
				.await?;
		persist(access, root, &mut state).await?;
		return Ok(result);
	}
	if op == "queue_delivery_decide" {
		work_queues::deliveries::authorize(&state, run, &who, &input)?;
	}
	let file_exchange = submitted.files.as_ref();
	let key = format!("{}:{key}", run.id);
	let signature = crate::registry::digest(&json!([op, input]));
	if let Some(result) = SubnodeOperationReceipt::replay(
		&mut **access.tx,
		&access.identity.tenant,
		run.id,
		&key,
		&signature,
	)
	.await?
	{
		return Ok(result);
	}
	if op == "report_invalid_input" {
		let result = Box::pin(taint::report_invalid_input(
			access, &f.store, run, &input, &key,
		))
		.await?;
		SubnodeOperationReceipt::save(
			&mut **access.tx,
			&access.identity.tenant,
			run.id,
			&key,
			&signature,
			result.clone(),
		)
		.await?;
		return Ok(result);
	}
	if op == "queue_delivery_decide" {
		let result = Box::pin(work_queues::deliveries::decide(
			access, f, &mut state, run, &who, &input,
		))
		.await?;
		persist(access, root, &mut state).await?;
		SubnodeOperationReceipt::save(
			&mut **access.tx,
			&access.identity.tenant,
			run.id,
			&key,
			&signature,
			result.clone(),
		)
		.await?;
		return Ok(result);
	}
	if in_queue_item {
		if file_exchange.is_some() {
			prelock_item_publication(access, &state).await?;
		}
		let task = crate::apps::workspaces::repositories::conducted::latest_root(access, root)
			.await?
			.ok_or_else(|| Error::Internal("the Card of a team is missing".into()))?;
		let result = work_queues::participate_in_item(
			access,
			f,
			&mut state,
			run,
			root,
			&task,
			&key,
			&who,
			op,
			&input,
			file_exchange,
		)
		.await?;
		SubnodeOperationReceipt::save(
			&mut **access.tx,
			&access.identity.tenant,
			run.id,
			&key,
			&signature,
			result.clone(),
		)
		.await?;
		persist(access, root, &mut state).await?;
		if matches!(op, "ask" | "pass" | "work_return") {
			record_work(access, f, &state, run, &format!("{who}: {op}")).await?;
		}
		return Ok(result);
	}
	if op == "queue_enqueue" {
		let output = Box::pin(work_queues::enqueue(
			access,
			f,
			&mut state,
			run,
			root,
			&who,
			&input,
			submitted.items.clone(),
			&key,
		))
		.await?;
		persist(access, root, &mut state).await?;
		SubnodeOperationReceipt::save(
			&mut **access.tx,
			&access.identity.tenant,
			run.id,
			&key,
			&signature,
			output.clone(),
		)
		.await?;
		return Ok(output);
	}
	// Under the Conductor Request contract a member's Topology Request, Task
	// Plan proposal and Conductor Question are admitted by the Card Writer
	// (ADR 0240 §1). A Conductor Question exists only there, so without the
	// contract the Subnode Journal refuses it.
	if op == "conductor_ask"
		|| (op == "topology_request"
			&& super::requests::contract(&f.store, &mut **access.tx, plan_root.unwrap_or(root))
				.await?
				.is_some())
	{
		let output = Box::pin(super::requests::intake::participant_request(
			access,
			f,
			&mut state,
			super::requests::intake::Intake {
				run,
				card: plan_root.unwrap_or(root),
				plan_root,
				who: &who,
				item: None,
				op,
				input: &input,
				key: &key,
			},
		))
		.await?;
		SubnodeOperationReceipt::save(
			&mut **access.tx,
			&access.identity.tenant,
			run.id,
			&key,
			&signature,
			output.clone(),
		)
		.await?;
		persist(access, root, &mut state).await?;
		return Ok(output);
	}
	let text = content(
		&input,
		if op == "topology_request" {
			"reason"
		} else {
			"content"
		},
	)?;
	let continue_work = op == "work_return" && input["continue_work"] == true;
	if continue_work
		&& (input["result"]
			.as_str()
			.is_none_or(|name| name.trim().is_empty())
			|| input
				.get("question")
				.is_some_and(|question| !question.is_null()))
	{
		return Err(Error::ToolRefused(
			CallRefusal::ConfirmedResultMissing.refused(),
		));
	}
	if op == "work_return"
		&& let Some(question) = input.get("question").filter(|value| !value.is_null())
	{
		let target = question["task"]
			.as_str()
			.and_then(|id| Uuid::parse_str(id).ok())
			.ok_or_else(|| Error::ToolRefused(CallRefusal::QuestionTaskMissing.refused()))?;
		let (event, _) = state
			.append(
				&mut **access.tx,
				JournalChange::NodeQuestionAnswered {
					from: who.clone(),
					question: target,
					text: text.into(),
				},
				key.clone(),
				Some(run.task_id),
				chrono::Utc::now(),
			)
			.await?;
		let output = if let JournalChange::Refused(reason) = &event.change {
			send_refusal(reason)
		} else {
			let mut output = nodes::reply(access, run, question, text, Some(&event)).await?;
			ToolOutcome::TeamAction(TeamActionOutcome::NodeQuestionAnswered)
				.write_receipt(&mut output);
			output["status"] = json!("returned");
			notify_send_hold(access, f, &mut state, &event).await?;
			output
		};
		SubnodeOperationReceipt::save(
			&mut **access.tx,
			&access.identity.tenant,
			run.id,
			&key,
			&signature,
			output.clone(),
		)
		.await?;
		return Ok(output);
	}
	if op == "topology_request"
		&& let Some(change) = input.get("task_plan")
	{
		let plan_root = plan_root.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted,
		))?;
		let proposal = Uuid::new_v5(&run.id, format!("plan-proposal:{key}").as_bytes());
		let sender = run.executor_subject(f.config.deployment.as_str());
		let reviewer = state
			.runtime
			.conductor
			.ok_or_else(|| Error::Internal("a team has no Conductor Run".into()))?;
		let held = state.state.send_holds.contains_key(&who);
		let mut review = if held {
			Value::Null
		} else {
			super::plan::propose(
				access,
				plan_root,
				proposal,
				&sender,
				reviewer,
				change.clone(),
				text,
				None,
				super::plan::ProposalConflict::Draft,
			)
			.await?
		};
		if review["status"] == "refused" {
			return Ok(review);
		}
		if held || review["status"] == "reviewing" {
			let (event, mut notices) = state
				.append(
					&mut **access.tx,
					JournalChange::Routed(Route::PlanProposed {
						from: who.clone(),
						proposal,
						reason: text.into(),
						request_id: None,
					}),
					key.clone(),
					Some(run.task_id),
					chrono::Utc::now(),
				)
				.await?;
			if let JournalChange::Refused(reason) = &event.change {
				review = send_refusal(reason);
				// The proposal is already saved, unless a send hold kept it from being made.
				if !held {
					review[PART_COMMITTED] = json!(true);
				}
			}
			if event.send_hold.is_some() {
				notices.pop();
			}
			for notice in notices {
				deliver_local(
					access,
					f,
					event.sequence,
					&mut state,
					notice,
					&sender,
					NoticeOrigin::Run(run.id),
					format!(
						"{}plan:{proposal}",
						aidash_domain::run_input::TEAM_NOTICE_PREFIX
					),
				)
				.await?;
			}
			notify_send_hold(access, f, &mut state, &event).await?;
		}
		if review["status"] != "refused" {
			ToolOutcome::TeamAction(TeamActionOutcome::PlanProposed).write_receipt(&mut review);
		}
		SubnodeOperationReceipt::save(
			&mut **access.tx,
			&access.identity.tenant,
			run.id,
			&key,
			&signature,
			review.clone(),
		)
		.await?;
		return Ok(review);
	}
	let written = input["thread"].as_str().unwrap_or("");
	let link = match op {
		"ask" | "write_note" => state.runtime.links.get(written).copied(),
		_ if input.get("thread").is_some() => {
			return Err(Error::Invalid("this team operation takes no thread".into()));
		}
		_ => None,
	};
	let request_id = input
		.get("request_id")
		.and_then(Value::as_str)
		.map(str::trim)
		.filter(|s| !s.is_empty());
	let mut posts = BTreeMap::<Uuid, Vec<String>>::new();
	let mut return_threads = std::collections::BTreeSet::new();
	let mut return_recipients = BTreeSet::new();
	let mut added = usize::from(op == "ask");
	let mut returned_work = op == "work_return" && !continue_work;
	if returned_work {
		if let Some(target) = find_external_item_request(&state, &who, request_id)? {
			if state.state.send_holds.contains_key(&who) {
				let output = send_refusal(&topology::journal::Refusal::SendHeld);
				SubnodeOperationReceipt::save(
					&mut **access.tx,
					&access.identity.tenant,
					run.id,
					&key,
					&signature,
					output.clone(),
				)
				.await?;
				return Ok(output);
			}
			let output = participate_external_item_reply(
				access,
				f,
				&mut state,
				run,
				root,
				plan_root,
				&key,
				&who,
				text,
				&input,
				file_exchange,
				target,
			)
			.await?;
			SubnodeOperationReceipt::save(
				&mut **access.tx,
				&access.identity.tenant,
				run.id,
				&key,
				&signature,
				output.clone(),
			)
			.await?;
			persist(access, root, &mut state).await?;
			record_work(access, f, &state, run, &format!("{who}: {op}")).await?;
			return Ok(output);
		}
		let return_links = match request_id {
			Some(req_id) => state.runtime.work.return_links_for_request(&who, req_id),
			None => state.runtime.work.return_links(&who),
		};
		for (written, askers) in return_links {
			let id = *state
				.runtime
				.links
				.get(&written)
				.ok_or_else(|| Error::Internal("a routed link has no Thread".into()))?;
			return_threads.insert(id);
			return_recipients.extend(askers.iter().cloned());
			posts.insert(id, askers.into_iter().collect());
		}
	}
	let mut pass_work = None;
	let mut ceiling_notices = Vec::new();
	let request_key = format!("team-request:{key}");
	let request =
		(op == "topology_request").then(|| Message::keyed_id(run.thread_id, &request_key));
	let ask_id = (op == "ask").then(|| ask_request_id(run.id, &key));
	let mut post_body = text.to_owned();
	let route = match op {
		"ask" => {
			let to = content(&input, "to")?;
			if work_queues::queued_member_ids(&state.runtime).contains(to) {
				return Err(Error::ToolRefused(TeamToolRefusal::AskIntoQueue.refused()));
			}
			if !state.state.send_holds.contains_key(&who)
				&& let Err(cycle) = work_queues::check_outside_ask(&state, &who, to)
			{
				let notice = format!(
					"The ask from {who} to {to} on {written} would deadlock with outstanding work: {cycle}"
				);
				let told = TeamNotice::AskDeadlock {
					from: who.to_string(),
					to: to.to_owned(),
					thread: written.to_owned(),
					cycle: Some(cycle.to_string()),
				};
				deliver_local(
					access,
					f,
					state.state.sequence,
					&mut state,
					Notice {
						recipient: None,
						messages: vec![told.into()],
						pieces: Vec::new(),
					},
					&run.executor_subject(f.config.deployment.as_str()),
					NoticeOrigin::Run(run.id),
					format!(
						"{}deadlock:{key}",
						aidash_domain::run_input::TEAM_NOTICE_PREFIX
					),
				)
				.await?;
				let refusal =
					ReceiptRefusal::Coordination(coordination::Refusal::AskCircularWait {
						words: notice.clone(),
						notified: true,
					});
				let result = json!({"status":"refused","code":"circular_wait","reason":notice,
					"refusal":refusal,PART_COMMITTED:true});
				SubnodeOperationReceipt::save(
					&mut **access.tx,
					&access.identity.tenant,
					run.id,
					&key,
					&signature,
					result.clone(),
				)
				.await?;
				return Ok(result);
			}
			Route::Asked {
				request_id: ask_id.clone(),
				from: who.clone(),
				thread: written.into(),
				to: to.into(),
				text: text.into(),
			}
		}
		"pass" => {
			let choice = input
				.get("loop")
				.map(|choice| {
					serde_json::from_value(choice.clone())
						.map_err(|_| Error::ToolRefused(CallRefusal::LoopChoiceInvalid.refused()))
				})
				.transpose()?;
			let max_rounds = u64::from(
				crate::apps::identity::repositories::execution_settings::topology_max_rounds(
					&mut **access.tx,
					&access.identity.tenant,
				)
				.await?,
			);
			if let Some((queue, item)) = state.runtime.queues.iter().find_map(|(name, q)| {
				q.state
					.items
					.values()
					.find(|item| item.child_task_id == Some(run.task_id))
					.map(|item| (name.clone(), item.item_id.clone()))
			}) {
				if file_exchange.is_some() {
					return Err(Error::ToolRefused(
						TeamToolRefusal::OutputOutsideItem.refused(),
					));
				}
				// Record the intent now. Only settlement of this item's Goal can
				// forward the work, including when the Run has been retried.
				let (event, _) = state
					.append(
						&mut **access.tx,
						JournalChange::QueuePassRecorded {
							queue,
							item,
							task: run.task_id,
							max_rounds,
							pass: topology::work_queue::QueuePass {
								choice,
								content: text.into(),
							},
						},
						key.clone(),
						Some(run.task_id),
						chrono::Utc::now(),
					)
					.await?;
				let output = if let JournalChange::Refused(reason) = &event.change {
					send_refusal(reason)
				} else {
					json!({"status":"recorded","message":"Finish the item. The host will pass the result when its wave settles."})
				};
				SubnodeOperationReceipt::save(
					&mut **access.tx,
					&access.identity.tenant,
					run.id,
					&key,
					&signature,
					output.clone(),
				)
				.await?;
				return Ok(output);
			}
			pass_work = Some((state.runtime.work.clone(), choice, max_rounds));
			Route::Passed {
				from: who.clone(),
				text: text.into(),
				choice,
				max_rounds,
			}
		}
		"work_return" if continue_work => Route::Progress {
			from: who.clone(),
			result: content(&input, "result")?.into(),
			text: text.into(),
		},
		"work_return" if request_id.is_none() && !state.runtime.work.unfinished(&who) => {
			Route::NoteRead {
				participant: who.clone(),
				result: state
					.document
					.exit_points
					.contains(&who)
					.then(|| text.into()),
			}
		}
		"work_return" => {
			if let Some(req_id) = request_id
				&& !state.state.send_holds.contains_key(&who)
			{
				state
					.runtime
					.work
					.clone()
					.answer_request(&state.document, &who, req_id, text)
					.map_err(refusal)?;
			}
			Route::Answered {
				request_id: request_id.map(str::to_owned),
				from: who.clone(),
				node_task: None,
				text: text.into(),
			}
		}
		"write_note" => Route::Note {
			from: who.clone(),
			thread: written.into(),
			named: serde_json::from_value(
				input.get("named").cloned().unwrap_or_else(|| json!([])),
			)?,
			text: text.into(),
		},
		"topology_request" => Route::TopologyRequested {
			from: who.clone(),
			message: request.ok_or_else(|| {
				Error::Internal("a Topology request has no request message".into())
			})?,
			reason: text.into(),
			request_id: None,
			item: None,
		},
		_ => return Err(Error::Internal("a team operation has no handler".into())),
	};
	let (event, mut notices) = state
		.append(
			&mut **access.tx,
			JournalChange::Routed(route),
			key.clone(),
			Some(run.task_id),
			chrono::Utc::now(),
		)
		.await?;
	if let JournalChange::Refused(reason) = &event.change {
		let mut output = send_refusal(reason);
		if matches!(reason,topology::journal::Refusal::Invalid(detail) if detail == topology::team::CIRCULAR_WAIT)
		{
			let to = content(&input, "to")?;
			let notice = format!(
				"The ask from {who} to {to} on {written} would deadlock with outstanding work."
			);
			let told = TeamNotice::AskDeadlock {
				from: who.to_string(),
				to: to.to_owned(),
				thread: written.to_owned(),
				cycle: None,
			};
			deliver_local(
				access,
				f,
				event.sequence,
				&mut state,
				Notice {
					recipient: None,
					messages: vec![told.into()],
					pieces: Vec::new(),
				},
				&run.executor_subject(f.config.deployment.as_str()),
				NoticeOrigin::Run(run.id),
				format!(
					"{}deadlock:{key}",
					aidash_domain::run_input::TEAM_NOTICE_PREFIX
				),
			)
			.await?;
			let refusal = ReceiptRefusal::Coordination(coordination::Refusal::AskCircularWait {
				words: notice.clone(),
				notified: true,
			});
			output = json!({"status":"refused","code":"circular_wait","reason":notice,
				"refusal":refusal,PART_COMMITTED:true});
		}
		SubnodeOperationReceipt::save(
			&mut **access.tx,
			&access.identity.tenant,
			run.id,
			&key,
			&signature,
			output.clone(),
		)
		.await?;
		return Ok(output);
	}
	if event.send_hold.is_some() {
		notices.pop();
	}
	// Recover the exact Thread destinations from the same pre-event work
	// and round ceiling. Only an accepted Journal decision may post them.
	if let Some((mut prior, choice, max_rounds)) = pass_work {
		post_body = prior.render_pass(&who, text);
		let pass = prior
			.pass(&state.document, &who, text, choice, max_rounds)
			.map_err(|reason| {
				Error::ToolRefused(
					TeamToolRefusal::Rejected {
						words: reason.into(),
					}
					.refused(),
				)
			})?;
		added = pass.added;
		for (thread, recipients) in pass.destinations {
			let id = *state
				.runtime
				.links
				.get(&thread)
				.ok_or_else(|| Error::Internal("a routed link has no Thread".into()))?;
			posts.insert(id, recipients.into_iter().collect());
		}
		if let Some(links) = pass.returned_links {
			returned_work = true;
			for (thread, askers) in links {
				let id = *state
					.runtime
					.links
					.get(&thread)
					.ok_or_else(|| Error::Internal("a routed link has no Thread".into()))?;
				return_threads.insert(id);
				return_recipients.extend(askers.iter().cloned());
				let readers = posts.entry(id).or_default();
				readers.extend(askers);
				readers.sort_unstable();
				readers.dedup();
			}
		}
		for (i, stop) in pass.ceilings_reached.into_iter().enumerate() {
			let thread = *state
				.runtime
				.links
				.get(&stop.thread)
				.ok_or_else(|| Error::Internal("a routed link has no Thread".into()))?;
			let stopped = stop.notice();
			let notice = stopped.notice().render();
			let audience = aidash_domain::provenance::Audience::Thread(thread);
			let sender = run.executor_subject(f.config.deployment.as_str());
			let stop_key = format!("team-round-ceiling:{key}:{i}");
			Message::publish_message(
				&mut **access.tx,
				crate::apps::workspaces::models::NewMessage {
					thread,
					sender: &sender,
					content: &notice,
					key: Some(&stop_key),
					publisher: Publisher::Run(run.id),
					cause: state.cause(),
				},
				audience,
			)
			.await?;
			ceiling_notices.push(Notice {
				recipient: None,
				messages: vec![stopped.into()],
				pieces: Vec::new(),
			});
		}
	}
	if let Some(expected) = request {
		let audience = aidash_domain::provenance::Audience::Thread(run.thread_id);
		let sender = run
			.metadata()
			.executor_subject(f.config.deployment.as_str());
		let message = Message::publish_message(
			&mut **access.tx,
			crate::apps::workspaces::models::NewMessage {
				thread: run.thread_id,
				sender: &sender,
				content: text,
				key: Some(&request_key),
				publisher: Publisher::Run(run.id),
				cause: state.cause(),
			},
			audience,
		)
		.await?;
		f.store
			.record_output_in_to(
				&mut access.tx,
				Some(run.id),
				run.thread_id,
				"message",
				message.id,
				audience,
			)
			.await?;
		debug_assert_eq!(message.id, expected);
	}
	if let Some(link) = link {
		let recipients = if op == "ask" {
			let committed_ask_id = match &event.change {
				JournalChange::Routed(Route::Asked { request_id, .. }) => request_id.as_deref(),
				_ => ask_id.as_deref(),
			};
			post_body = topology::team::PieceOrigin::Ask {
				asker: &who,
				thread: Some(written),
				request_id: committed_ask_id,
			}
			.render(text);
			vec![content(&input, "to")?.into()]
		} else {
			notices.iter().filter_map(|n| n.recipient.clone()).collect()
		};
		posts.insert(link, recipients);
	}
	// An ask can travel beyond its original Thread. Only the host may
	// relay an answer there when the current holder cannot write to it.
	let mut relay_threads = std::collections::BTreeSet::new();
	for id in posts.keys() {
		let thread = state
			.document
			.threads
			.iter()
			.find(|thread| state.runtime.links.get(&thread.id) == Some(id))
			.ok_or(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotVisible,
			))?;
		if !thread.writers.contains(&who) {
			if !return_threads.contains(id) {
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotGranted,
				));
			}
			relay_threads.insert(*id);
		}
	}
	let task = crate::apps::workspaces::repositories::conducted::latest_root(access, root)
		.await?
		.ok_or_else(|| Error::Internal("the Card of a team is missing".into()))?;
	let mut exchange = None;
	let mut archive = None;
	let mut confirmed = None;
	let mut dispatch = Vec::new();
	let named_result = parse_named_result(&input)?;
	let exit_return = op == "work_return" && state.document.exit_points.contains(&who);
	if named_result.is_some() && (!exit_return || plan_root.is_none()) {
		return Err(Error::ToolRefused(
			TeamToolRefusal::ResultNotFromExitPoint.refused(),
		));
	}
	if file_exchange.is_some() || named_result.is_some() {
		let recipients = posts
			.iter()
			.flat_map(|(thread, members)| members.iter().map(move |id| (id.clone(), *thread)))
			.collect::<BTreeMap<_, _>>();
		let to_conductor = (exit_return || (op == "pass" && returned_work))
			&& notices.iter().any(|notice| notice.recipient.is_none());
		if file_exchange.is_some()
			&& recipients.is_empty()
			&& !to_conductor
			&& named_result.is_none()
		{
			return Err(Error::ToolRefused(
				TeamToolRefusal::FileRecipientNotRelated.refused(),
			));
		}
		let mut receivers = BTreeMap::new();
		for (recipient, thread) in &recipients {
			// An exchange publishes attachments under the sending Run.
			if file_exchange.is_some() && relay_threads.contains(thread) {
				return Err(Error::ToolRefused(
					TeamToolRefusal::ReplyCannotAttach.refused(),
				));
			}
			let member = state
				.runtime
				.members
				.get(recipient)
				.or_else(|| state.runtime.draining_members.get(recipient))
				.filter(|member| member.run.is_some())
				.ok_or_else(|| {
					Error::ToolRefused(
						TeamToolRefusal::FileRecipientWithoutRun {
							words: recipient.to_string(),
						}
						.refused(),
					)
				})?;
			let member_run = member
				.run
				.ok_or_else(|| Error::Internal("a team member has no Run".into()))?;
			check_file_exchange_recipient(
				access,
				run,
				*thread,
				member.task,
				member_run,
				&member.agent,
			)
			.await?;
			receivers.insert(recipient.clone(), member_run);
		}
		let (message, files) = stage_and_archive_exchange(
			access,
			f,
			run,
			root,
			plan_root,
			&key,
			text,
			file_exchange,
			&input,
			state.cause(),
		)
		.await?;
		if let Some(prepared) = file_exchange {
			archive = Some(prepared.id);
			// Only a successfully attached source can be carried by waiting work.
			// The shared Work projection is journaled in this same transaction,
			// even for a team with no Work Queue.
			let mut deferred = false;
			for (seat, receiver) in receivers {
				deferred |= state.runtime.work.defer_exchange(
					&seat,
					added,
					return_recipients.contains(&seat),
					&DeferredExchange {
						author: run.id,
						receiver,
						link: recipients[&seat],
						source: message.id,
						exchange: prepared.id,
						attachments: prepared.ids.clone(),
					},
				);
			}
			if deferred {
				state.append_item_progress(&mut **access.tx).await?;
			}
			exchange = Some(FileExchange {
				conductor: to_conductor,
				recipients,
				files,
			});
		}
		if let (Some(name), Some(plan_root)) = (named_result, plan_root) {
			dispatch =
				super::plan::confirm_exit(access, f, plan_root, root, &who, name, &message).await?;
			let told: NoticeText = TeamNotice::ResultConfirmed {
				participant: who.to_owned(),
				name: name.to_owned(),
				thread: run.thread_id,
				message: message.id,
			}
			.into();
			if let Some(notice) = notices.iter_mut().find(|notice| notice.recipient.is_none()) {
				notice.messages.push(told);
			} else {
				if let Some(exchange) = &mut exchange {
					exchange.conductor = true;
				}
				notices.push(Notice {
					recipient: None,
					messages: vec![told],
					pieces: Vec::new(),
				});
			}
			confirmed = Some(message.id);
		}
	}
	notices.extend(ceiling_notices);
	// Work has its own destination. Other board readers receive the post as
	// a note, without acquiring another copy or changing the return address.
	if op == "ask" || returned_work {
		for (id, members) in &mut posts {
			if op == "pass" && !return_threads.contains(id) {
				continue;
			}
			let Some(board) = state
				.document
				.threads
				.iter()
				.find(|t| t.wake.is_some() && state.runtime.links.get(&t.id) == Some(id))
			else {
				continue;
			};
			let readers: Vec<_> = match &board.wake {
				Some(topology::Wake::All) => board.participants.clone(),
				Some(topology::Wake::Moderator(m)) if m != &who => vec![m.clone()],
				_ => Vec::new(),
			};
			for reader in readers {
				if reader != who
					&& (state.runtime.members.contains_key(&reader)
						|| state.runtime.draining_members.contains_key(&reader))
					&& !members.contains(&reader)
				{
					members.push(reader.clone());
					if !notices
						.iter()
						.any(|n| n.recipient.as_ref() == Some(&reader))
					{
						notices.push(Notice {
							recipient: Some(reader),
							messages: vec![
								TeamNotice::BoardNote {
									from: who.to_string(),
									thread: None,
								}
								.into(),
								NoticeText::agent(post_body.clone()),
							],
							pieces: Vec::new(),
						});
					}
				}
			}
		}
	}
	for thread in posts.into_keys() {
		let post_key = format!("team-post:{key}:{thread}");
		if relay_threads.contains(&thread) {
			let answer = render_texts(&[
				TeamNotice::AnswerRelayed {
					from: who.to_string(),
					run: run.id,
				}
				.into(),
				NoticeText::agent(text.to_owned()),
			]);
			Message::publish_message(
				&mut **access.tx,
				crate::apps::workspaces::models::NewMessage {
					thread,
					sender: "system",
					content: &answer,
					key: Some(&post_key),
					publisher: Publisher::SystemRelay(run.id),
					cause: state.cause(),
				},
				aidash_domain::provenance::Audience::Thread(thread),
			)
			.await?;
			continue;
		}
		post_to_thread(
			access,
			run,
			&run.metadata()
				.executor_subject(f.config.deployment.as_str()),
			thread,
			&post_body,
			&post_key,
			state.cause(),
			aidash_domain::provenance::Audience::Thread(thread),
		)
		.await?;
	}
	if op == "write_note" {
		notices.retain(|n| {
			n.recipient.as_ref().is_none_or(|id| {
				state.runtime.members.contains_key(id)
					|| state.runtime.draining_members.contains_key(id)
			})
		});
	}
	if let Some(cycle) = state.runtime.work.wait_cycle() {
		notices.push(Notice {
			recipient: None,
			messages: vec![
				TeamNotice::WaitCycle {
					cycle: cycle.into_iter().map(str::to_owned).collect(),
				}
				.into(),
			],
			pieces: Vec::new(),
		});
	}
	dispatch.extend(
		deliver(
			access,
			f,
			&mut state,
			run,
			&task,
			&key,
			notices,
			exchange.as_ref(),
			&[],
		)
		.await?,
	);
	notify_send_hold(access, f, &mut state, &event).await?;
	// A settled planned team has no work left to ask of its members: complete
	// those parked after returning work, so the Conductor's wait sees the end
	// (ADR 0195). Until then a member may be asked again and keeps waiting.
	let caller_is_draining = state
		.runtime
		.draining_members
		.get(&who)
		.is_some_and(|member| member.task == run.task_id);
	let more_requests = !state.runtime.work.held_requests(&who).is_empty()
		|| work_queues::holds_external_item_request(&state.runtime, &who);
	// Passing the last piece parks this member even when the Pass sent
	// nothing back to the Conductor. Only the team settling ends its Task.
	if returned_work || op == "pass" {
		let idle = !more_requests && (op != "pass" || !state.runtime.work.unfinished(&who));
		update_member_returned(&mut state, &who, run.task_id, idle);
	}
	let mut team_settled = false;
	if op == "work_return" || returned_work || (caller_is_draining && op == "pass") {
		state.runtime.last_change_at = Some(chrono::Utc::now());
		if !continue_work && !more_requests {
			complete_draining_members_except(
				&f.store,
				access.tx.native_mut(),
				&mut state,
				Some(run.task_id),
			)
			.await?;
			if settle_draining_caller(&mut state, &who, run.task_id) {
				team_settled = true;
			}
		}
		if returned_work && !more_requests && plan_root.is_some() && is_settled(&state) {
			complete_returned_members(
				&f.store,
				access.tx.native_mut(),
				&mut state,
				Some(run.task_id),
			)
			.await?;
			// The caller ends through its own turn instead of waiting.
			team_settled = true;
		}
	}
	// Ask and Topology Request leave the current piece with its holder.
	// The holder must wait for the answer even though the piece is still held.
	let outcome = if team_settled {
		ToolOutcome::TeamAction(TeamActionOutcome::TeamSettled)
	} else {
		match op {
			"ask" => ToolOutcome::TeamAction(TeamActionOutcome::Asked),
			"topology_request" => ToolOutcome::TeamAction(TeamActionOutcome::TopologyRequested),
			"work_return" if continue_work => ToolOutcome::WorkReturn(WorkReturnOutcome::Continued),
			"work_return" => ToolOutcome::WorkReturn(WorkReturnOutcome::returned(more_requests)),
			"pass" => ToolOutcome::TeamAction(TeamActionOutcome::Passed {
				holds_more: more_requests,
			}),
			"write_note" => ToolOutcome::TeamAction(TeamActionOutcome::Noted),
			_ => {
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::CapabilityUnapproved,
				));
			}
		}
	};
	let waits = outcome.continuation() != ToolContinuation::Continue;
	let mut result = if waits {
		json!({})
	} else {
		json!({"sent":true})
	};
	if team_settled {
		result["team_settled"] = json!(true);
	}
	outcome.write_receipt(&mut result);
	if waits
		&& let Some(status) = match op {
			"work_return" => Some("returned"),
			"pass" => Some("passed"),
			"ask" => Some("asked"),
			_ => None,
		} {
		result["status"] = json!(status);
	}
	result["dispatch"] = json!(dispatch);
	if let Some(id) = ask_id {
		result["request_id"] = json!(id);
	}
	if let Some(version) = confirmed {
		result["confirmed_version"] = json!(version);
	}
	if let Some(job) = archive {
		result["drive_archive"] = json!({"job_id":job,"status":"pending"});
	}
	if op == "topology_request" {
		f.store
			.event(
				&mut access.tx,
				Some(run.thread_id),
				"topology.requested",
				json!({"message_id":request,"summary":format!("Request from {who}"),"reason":text,"run_id":run.id}),
			)
			.await?;
	}
	SubnodeOperationReceipt::save(
		&mut **access.tx,
		&access.identity.tenant,
		run.id,
		&key,
		&signature,
		result.clone(),
	)
	.await?;
	if !state.runtime.draining_members.is_empty()
		|| caller_is_draining
		|| !state.runtime.queues.is_empty()
	{
		persist(access, root, &mut state).await?;
	}
	if matches!(op, "ask" | "pass" | "work_return") {
		record_work(access, f, &state, run, &format!("{who}: {op}")).await?;
	}
	Ok(result)
}

/// Return a nested Thread's open parent.
pub(crate) async fn link_root(access: &mut Access, thread: Uuid) -> Result<Option<Uuid>> {
	let root = parent_thread(access, thread).await?;
	if let Some(root) = root {
		require_open_root(access, root).await?;
	}
	Ok(root)
}

pub(crate) async fn requester_note(
	access: &mut Access,
	f: &Federation,
	root: Uuid,
	message: &mut aidash_domain::Message,
	posting: &str,
) -> Result<Option<bool>> {
	let Some(mut state) = saved(access, root).await? else {
		return Ok(Some(false));
	};
	let Some((name, _)) = state
		.runtime
		.links
		.iter()
		.find(|(_, id)| **id == message.thread_id)
	else {
		return Ok(Some(false));
	};
	let resource = access.thread(root).await?;
	let link = state
		.document
		.threads
		.iter()
		.find(|l| &l.id == name)
		.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotVisible,
		))?;
	if resource.attributes["owner"] != access.identity.subject {
		access.require(&resource, "thread.read").await?;
		let writer=state.document.participants.iter().any(|seat|matches!(seat, Participant::Person{id,person,..} if person==&access.identity.subject && link.writers.contains(id)));
		if !writer {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotGranted,
			));
		}
	}
	let root_task =
		crate::apps::workspaces::repositories::conducted::latest_root(access, root).await?;
	let from = state.document.participants.iter().find_map(|p| match p {
		Participant::Person { id, person, .. }
			if (person == &message.sender
				|| (person == "requester"
					&& root_task
						.as_ref()
						.is_some_and(|root| root.created_by == message.sender)))
				&& link.writers.contains(id) =>
		{
			Some(id.clone())
		}
		_ => None,
	});
	let held = from
		.as_ref()
		.is_some_and(|id| state.state.send_holds.contains_key(id));
	if held {
		// Undo the attempted composer post before appending the refusal.
		access
			.tx
			.native_mut()
			.rollback_to_savepoint(posting)
			.await?;
	}
	let named = message
		.content
		.split(|c: char| !c.is_alphanumeric() && !matches!(c, '@' | '-' | '_'))
		.filter_map(|word| word.strip_prefix('@').map(str::to_owned))
		.collect();
	// A Run posts with a child credential under its person's name.
	let delegated = !crate::apps::identity::services::person::wrote_as_person(access).await?;
	let (event, mut notices) = state
		.append(
			&mut **access.tx,
			JournalChange::Routed(Route::PersonNote {
				delegated,
				from,
				message: message.id,
				thread: name.clone(),
				named,
				text: message.content.clone(),
			}),
			format!("person-note:{}", message.id),
			None,
			chrono::Utc::now(),
		)
		.await?;
	if matches!(
		&event.change,
		JournalChange::Refused(topology::journal::Refusal::SendHeld)
	) {
		if !held {
			// Replaying a refused key after a lift must not publish it.
			access
				.tx
				.native_mut()
				.rollback_to_savepoint(posting)
				.await?;
		}
		return Ok(None);
	}
	if held {
		return Err(Error::Conflict("The Thread post was rolled back".into()));
	}
	if event.send_hold.is_some() {
		notices.pop();
	}
	Message::record_routing(&mut **access.tx, message, &event).await?;
	let delivered = !notices.is_empty() || event.send_hold.is_some();
	for notice in notices {
		let recipient = notice
			.recipient
			.as_ref()
			.ok_or_else(|| Error::Internal("a delivered notice names no recipient".into()))?;
		let key = format!("team-person:{}:{recipient}", message.id);
		deliver_local(
			access,
			f,
			event.sequence,
			&mut state,
			notice,
			&message.sender,
			NoticeOrigin::Requester(message),
			key,
		)
		.await?;
	}
	notify_send_hold(access, f, &mut state, &event).await?;
	Ok(Some(delivered))
}

pub(crate) async fn request_message(
	access: &mut Access,
	subnode: Uuid,
	message_id: Uuid,
) -> Result<Option<aidash_domain::Message>> {
	let message: Option<aidash_domain::Message> = crate::database::query_as(
		&Query::select()
			.column(reinhardt::query::ColumnRef::Asterisk)
			.from(Alias::new("messages"))
			.and_where(Expr::col("id").eq(Expr::value(message_id)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut **access.tx)
	.await?;
	let Some(message) = message else {
		return Ok(None);
	};
	if message.thread_id != subnode {
		let child: Option<Uuid> = native::query_scalar(
			&Query::select()
				.column(Alias::new("id"))
				.from(Alias::new("threads"))
				.and_where(Expr::col("id").eq(Expr::value(message.thread_id)))
				.and_where(Expr::col("card_thread_id").eq(Expr::value(subnode)))
				.and_where(Expr::col("deleted_at").is_null())
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(&mut **access.tx)
		.await?;
		if child.is_none() {
			return Ok(None);
		}
	}
	let exists: Option<Uuid> = native::query_scalar(
		&crate::apps::execution::models::event_records::readable(&mut **access.tx)
			.await?
			.column(Alias::new("id"))
			.and_where(Expr::col("thread_id").eq(Expr::value(message.thread_id)))
			.and_where(Expr::col("kind").eq("topology.requested"))
			.and_where(Expr::cust("data ->> 'message_id'").eq(message_id.to_string()))
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **access.tx)
	.await?;
	if exists.is_none() {
		return Ok(None);
	}
	// The inherited lease normally reaches only the Subnode Thread. Check this request
	// in its verified child Thread while retaining message and provenance checks.
	let context = access.context.clone();
	if message.thread_id != subnode {
		access.context["subnode_read_threads"] = json!([message.thread_id]);
	}
	let visible: Result<bool> = async {
		Ok(access.allowed(message.thread_id, "thread.read").await?
			&& access.message_visible(&message).await?)
	}
	.await;
	access.context = context;
	Ok(visible?.then_some(message))
}
/// Admit one Message to `run`. The limit is read on this transaction, since it
/// may have admitted the receiver itself, and before `team_message` locks the
/// inbox head, a leaf lock (ADR 0227).
pub(super) async fn admit_notice(
	access: &mut Access,
	f: &Federation,
	run: Uuid,
	message: &aidash_domain::Message,
	key: &str,
) -> Result<()> {
	let receiver = RunInput::read_run(&mut **access.tx, run).await?;
	// Lock AuthorizationThreads (1570) before publishing (AdvisoryRunInput 2035)
	// and before `RunInput::team_message` locks RunInboxHeads (3500) (ADR 0256).
	crate::apps::identity::models::AuthorizationRunRead::lock_source_in(
		&mut **access.tx,
		run,
		message.thread_id,
	)
	.await?;
	let limit = f.message_limit_in(&mut **access.tx, &receiver).await?;
	crate::apps::identity::services::run_inputs::publish(
		&mut **access.tx,
		message.thread_id,
		&aidash_domain::provenance::Publication {
			content: aidash_domain::provenance::Content::new(
				aidash_domain::provenance::ContentKind::Message,
				message.id,
			),
			producer: message.run_id,
			audience: aidash_domain::provenance::Audience::Run(run),
			subnode_handoff: false,
		},
	)
	.await?;
	RunInput::team_message(
		&mut **access.tx,
		f.config.deployment.as_str(),
		run,
		message,
		key,
		limit,
	)
	.await?;
	crate::apps::identity::models::AuthorizationRunRead::record_sources(
		&mut **access.tx,
		run,
		message.thread_id,
		&[("message".into(), message.id)],
	)
	.await?;
	Ok(())
}

/// Generation owns approval and quota. Bind the resulting Run and admit queued
/// team messages in the very transaction that delegates the approved Agent.
pub(crate) async fn generated(
	access: &mut Access,
	f: &Federation,
	task: Uuid,
	agent: &EntityRef,
) -> Result<()> {
	let child = goals::task(&mut **access.tx, task, false).await?;
	let root: Option<Uuid> = native::query_scalar(
		&Query::select()
			.column(Alias::new("card_thread_id"))
			.from(Alias::new("threads"))
			.and_where(Expr::col("id").eq(Expr::value(child.thread_id)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut **access.tx)
	.await?;
	let Some(root) = root else { return Ok(()) };
	// The generated Agent can take a seat whose former Run asked the Conductor.
	let mut requests = super::requests::hold_for_bind(&mut **access.tx, root).await?;
	require_open_root(access, root).await?;
	let Some(mut state) = saved(access, root).await? else {
		return Ok(());
	};
	let previous_links = link_memberships(&state);
	let Some((_, member)) = state
		.runtime
		.members
		.iter_mut()
		.find(|(_, m)| m.task == task)
	else {
		return Ok(());
	};
	if &member.agent != agent {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::WrongScope,
		));
	}
	let id: Uuid = native::query_scalar(
		&Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("task_executions"))
			.and_where(Expr::col("task_id").eq(Expr::value(task)))
			.and_where(Expr::col("agent_id").eq(agent.id.as_str()))
			.and_where(Expr::col("agent_version").eq(agent.version.as_str()))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut **access.tx)
	.await?;
	if let Some(previous) = member.run {
		return if previous == id {
			Ok(())
		} else {
			Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::AuthorityChanged,
			))
		};
	}
	if state.runtime.stopped.is_some() {
		require_replaceable(&mut **access.tx, id).await?;
		// The team was stopped while this seat awaited generation: the new
		// Run ends at once instead of starting work for a stopped Card (#1408).
		f.store
			.control_in(&mut access.tx, id, aidash_domain::RunControlAction::Cancel)
			.await?;
		return Ok(());
	}
	park(access, f, id, member.role_prompt.clone()).await?;
	let participant = state
		.state
		.members
		.iter()
		.find(|(_, m)| m.task == task)
		.map(|(id, _)| id.clone())
		.ok_or_else(|| Error::Internal("a team member is missing from the runtime".into()))?;
	member.run = Some(id);
	for (message, key) in std::mem::take(&mut member.pending) {
		let message: aidash_domain::Message = crate::database::query_as(
			&Query::select()
				.column(reinhardt::query::ColumnRef::Asterisk)
				.from(Alias::new("messages"))
				.and_where(Expr::col("id").eq(Expr::value(message)))
				.and_where(Expr::col("thread_id").eq(Expr::value(child.thread_id)))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_one(&mut **access.tx)
		.await?;
		admit_notice(access, f, id, &message, &key).await?;
		work_queues::expert::AskDelivery::bind_initial(&mut **access.tx, id, &key, task).await?;
	}
	state
		.change(
			&mut **access.tx,
			JournalChange::RunBound {
				participant,
				run: id,
			},
			format!("bind:{id}"),
		)
		.await?;
	replay_new_links(access, &state, &previous_links).await?;
	if !state.runtime.queues.is_empty() {
		Box::pin(work_queues::expert::recheck(access, f, &mut state, root)).await?;
		Box::pin(work_queues::outbox::reconcile(
			access, &f.store, root, &mut state,
		))
		.await?;
		persist(access, root, &mut state).await?;
	}
	super::requests::settle_bind(&f.store, &mut **access.tx, requests.as_mut(), &mut state).await
}

/// A Node can only be asked or be an Exit Point. Its return wakes the asking
/// Participant or the Conductor in the same transaction that closes the grant's Task.
pub(crate) async fn returned(
	access: &mut Access,
	f: &Federation,
	child: &Task,
	owner: &str,
	text: &str,
	version: Option<Uuid>,
) -> Result<()> {
	let Some(asking) = crate::apps::identity::repositories::remote_commands::humans::asking_run(
		&mut **access.tx,
		child.id,
	)
	.await?
	else {
		return Ok(());
	};
	let associated: Option<Uuid> = native::query_scalar(
		&Query::select()
			.column(Alias::new("node_handoff_card_id"))
			.from(Alias::new("tasks"))
			.and_where(Expr::col("id").eq(Expr::value(child.id)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut **access.tx)
	.await?;
	let root = if let Some(card) = associated {
		card
	} else {
		parent_thread(access, child.thread_id)
			.await?
			.unwrap_or(child.thread_id)
	};
	if !lock_open_root(access, root).await? {
		return Ok(());
	}
	let Some(mut state) = saved(access, root).await? else {
		return Ok(());
	};
	// The Home retains the returned result in Task history. Once a stop was
	// requested it does not release another seat or confirm a result.
	if state.state.has_unconfirmed_node_stop(child.id)
		|| state
			.state
			.seen
			.contains_key(&format!("node-stop-confirmed:{}", child.id))
	{
		return Ok(());
	}
	let Some(seat) = state.runtime.node_tasks.get(&child.id).cloned() else {
		return Ok(());
	};
	let key = format!("node-result:{}", child.id);
	let signature = crate::registry::digest(&json!([child.id, owner, text, version]));
	if SubnodeOperationReceipt::replay(
		&mut **access.tx,
		&access.identity.tenant,
		asking,
		&key,
		&signature,
	)
	.await?
	.is_some()
	{
		return Ok(());
	}
	if work_queues::answer_external_node_ask_in_item(&mut state, child.id, &seat, text).await? {
		SubnodeOperationReceipt::save(
			&mut **access.tx,
			&access.identity.tenant,
			asking,
			&key,
			&signature,
			json!({"returned":true}),
		)
		.await?;
		return persist(access, root, &mut state).await;
	}
	let (event, mut notices) = state
		.append(
			&mut **access.tx,
			JournalChange::Routed(Route::Answered {
				request_id: None,
				from: seat,
				node_task: Some(child.id),
				text: text.into(),
			}),
			key.clone(),
			None,
			chrono::Utc::now(),
		)
		.await?;
	let outcome = match &event.change {
		JournalChange::Refused(reason) if *reason == topology::journal::Refusal::SendHeld => {
			send_refusal(reason)
		}
		JournalChange::Refused(reason) => {
			return Err(Error::Conflict(format!(
				"Subnode transition refused: {reason}"
			)));
		}
		_ => json!({"returned":true}),
	};
	if event.send_hold.is_some() {
		notices.pop();
	}
	let return_sequence = event.sequence;
	for (i, mut notice) in notices.into_iter().enumerate() {
		if notice.recipient.is_none()
			&& let Some(version) = version
		{
			notice
				.messages
				.push(TeamNotice::NodeResultVersion { message: version }.into());
		}
		deliver_local(
			access,
			f,
			return_sequence,
			&mut state,
			notice,
			owner,
			NoticeOrigin::System,
			format!("team-notice:{key}:{i}"),
		)
		.await?;
	}

	notify_send_hold(access, f, &mut state, &event).await?;

	SubnodeOperationReceipt::save(
		&mut **access.tx,
		&access.identity.tenant,
		asking,
		&key,
		&signature,
		outcome,
	)
	.await?;
	Ok(())
}

async fn generation_pending(access: &mut Access, task: Uuid) -> Result<bool> {
	native::query_scalar(
		&Query::select()
			.expr(Expr::exists(
				Query::select()
					.expr(Expr::value(1))
					.from(Alias::new("generation_requests"))
					.and_where(Expr::col("task_id").eq(Expr::value(task)))
					.and_where(Expr::col("status").is_in(["QUEUED", "PENDING_APPROVAL", "ACTIVE"]))
					.to_owned(),
			))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut **access.tx)
	.await
}

/// Only the current document grants membership. Pinned Item and draining
/// links must not expose their history to unrelated replacements.
fn link_memberships(state: &Saved) -> BTreeSet<(Uuid, Uuid)> {
	let mut links = BTreeSet::new();
	for spec in &state.document.threads {
		let Some(&thread) = state.runtime.links.get(&spec.id) else {
			continue;
		};
		for seat in &spec.participants {
			if let Some(run) = state
				.runtime
				.members
				.get(seat)
				.and_then(|member| member.run)
			{
				links.insert((run, thread));
			}
		}
	}
	links
}

/// Claim runs before TopologyApplied and RunBound. Replay after both
/// changes, including existing Runs whose seats gained another link.
async fn replay_new_links(
	access: &mut Access,
	state: &Saved,
	previous: &BTreeSet<(Uuid, Uuid)>,
) -> Result<()> {
	let mut joined = BTreeMap::<_, BTreeSet<_>>::new();
	for &(run, thread) in link_memberships(state).difference(previous) {
		joined
			.entry(run)
			.or_default()
			.insert(card_link_audience(thread));
	}
	for (run, audiences) in joined {
		crate::apps::identity::services::run_inputs::admit(&mut **access.tx, run, &audiences)
			.await?;
	}
	Ok(())
}

/// The Audience of a write onto a Card link Thread, outside every Work Queue item. The link's
/// Participants are the queue's declared downstream recipients (ADR 0212), so a Work Queue
/// Delivery or a wave notice posted there reaches exactly them (ADR 0221). Item paths never use
/// this: what is written inside an item is `Audience::Item`.
pub(crate) fn card_link_audience(thread: Uuid) -> aidash_domain::provenance::Audience {
	aidash_domain::provenance::Audience::Thread(thread)
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::apps::identity::services::execution::conductor::work_queues::{
		ItemExecution, ItemParticipant, ItemParticipantKind, ItemParticipantStatus, ItemPhase,
		OpenRequest, OpenRequestKind, WorkQueueRuntime, fixtures,
	};
	use aidash_domain::topology::{
		Topology,
		team::{QueuedSlot, queued_slots},
	};
	use serde_json::json;

	fn queue_with_external_expert_doc() -> Topology {
		serde_json::from_value(json!({
			"participants": [
				{"id": "feeder", "agent": "feeder@1.0.0", "why": "Submits work"},
				{"id": "reader", "agent": "reader@1.0.0", "why": "Reads item"},
				{"id": "expert", "agent": "expert@1.0.0", "why": "Shared external expert"},
				{"id": "collector", "agent": "collector@1.0.0", "why": "Collects completed items"},
			],
			"threads": [
				{
					"id": "intake",
					"why": "Feeder passes items into queue",
					"participants": ["feeder", "reader"],
					"writers": ["feeder"],
					"pass": [["feeder", "reader"]],
					"ask": [],
				},
				{
					"id": "expert_consult",
					"why": "Queue member asks outside expert",
					"participants": ["reader", "expert"],
					"writers": ["reader", "expert"],
					"ask": [["reader", "expert"]],
					"pass": [],
				},
				{
					"id": "out",
					"why": "Queue exit passes to collector",
					"participants": ["reader", "collector"],
					"writers": ["reader"],
					"pass": [["reader", "collector"]],
					"ask": [],
				},
			],
			"load_balancing": [
				{
					"queue": "pages",
					"why": "Keep each page and its review together.",
					"members": ["reader"],
					"completion_criteria": "Extract page.",
				}
			],
			"entry_points": ["feeder"],
			"exit_points": ["collector"],
			"why_entry_exit": "The feeder submits pages and the collector returns results.",
		}))
		.unwrap()
	}

	fn make_member(task: Uuid, run: Uuid, agent_id: &str, version: &str) -> Member {
		Member {
			task,
			run: Some(run),
			pending: vec![],
			allowance: Allowance::default(),
			agent: EntityRef {
				id: agent_id.into(),
				version: version.into(),
			},
			receives_node_inputs: false,
			model: None,
			role_prompt: None,
			returned: false,
			external_agent: None,
		}
	}

	fn make_saved(doc: Topology) -> Saved {
		Saved {
			document: doc,
			revision: 1,
			subnode: None,
			stream: None,
			state: topology::journal::State::default(),
			pending_stop_effects: false,
			runtime: Runtime::default(),
		}
	}

	#[test]
	fn topology_replays_only_new_memberships_in_the_current_links() {
		let mut saved = make_saved(queue_with_external_expert_doc());
		let (old, new, link) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
		saved.runtime.links.insert("out".into(), link);
		saved.runtime.members.insert(
			"collector".into(),
			make_member(Uuid::new_v4(), old, "collector", "1"),
		);
		saved.runtime.members.insert(
			"expert".into(),
			make_member(Uuid::new_v4(), new, "expert", "1"),
		);
		let before = link_memberships(&saved);
		assert_eq!(before, BTreeSet::from([(old, link)]));
		saved
			.document
			.threads
			.iter_mut()
			.find(|t| t.id == "out")
			.unwrap()
			.participants
			.push("expert".into());
		assert_eq!(
			link_memberships(&saved)
				.difference(&before)
				.copied()
				.collect::<Vec<_>>(),
			[(new, link)]
		);
		saved.runtime.members.remove("expert");
		assert_eq!(link_memberships(&saved), before);
	}

	#[test]
	fn admission_retry_preserves_the_request_id_only_for_the_same_run_and_operation() {
		let run = Uuid::new_v4();
		let first = ask_request_id(run, "operation");
		assert_eq!(first, ask_request_id(run, "operation"));
		assert_ne!(first, ask_request_id(run, "next"));
		assert_ne!(first, ask_request_id(Uuid::new_v4(), "operation"));
	}
	#[test]
	fn find_external_item_request_prefers_item_link_and_disambiguates_multiple_requests() {
		let doc = queue_with_external_expert_doc();
		let mut state = make_saved(doc.clone());
		let team_link = Uuid::new_v4();
		let item_link = Uuid::new_v4();
		state
			.runtime
			.links
			.insert("expert_consult".into(), team_link);

		let slot: QueuedSlot = queued_slots(&doc).into_iter().next().unwrap();
		let mut q_rt = WorkQueueRuntime::new("pages", Some(2), slot);

		let reader_task_1 = Uuid::new_v4();
		let reader_run_1 = Uuid::new_v4();
		let mut exec1 = ItemExecution::new("p1", BTreeSet::from(["reader".into()]));
		fixtures::start(&mut exec1, fixtures::pin(&doc));
		exec1.phase = ItemPhase::Running;
		exec1.links.insert("expert_consult".into(), item_link);
		exec1.participants.insert(
			"reader".into(),
			ItemParticipant {
				name: "reader".into(),
				kind: ItemParticipantKind::Agent,
				task: reader_task_1,
				run: Some(reader_run_1),
				status: ItemParticipantStatus::Waiting,
				attempts: 1,
				wait_reason: Some("Waiting for answer from expert".into()),
				role_prompt: None,
				external_agent: None,
			},
		);
		exec1.open_requests.push(OpenRequest {
			request_id: "req-1".into(),
			asker: "reader".into(),
			asker_task: reader_task_1,
			target: "expert".into(),
			thread: "expert_consult".into(),
			kind: OpenRequestKind::ExternalMember,
			child_task_id: None,
			files: None,
		});
		q_rt.executions.insert("p1".into(), exec1);

		// Terminal execution must be ignored even if it still lists an old request.
		let mut exec_done = ItemExecution::new("p0", BTreeSet::from(["reader".into()]));
		fixtures::start(&mut exec_done, fixtures::pin(&doc));
		exec_done.phase = ItemPhase::Completed;
		exec_done.open_requests.push(OpenRequest {
			request_id: "req-0".into(),
			asker: "reader".into(),
			asker_task: Uuid::new_v4(),
			target: "expert".into(),
			thread: "expert_consult".into(),
			kind: OpenRequestKind::ExternalMember,
			child_task_id: None,
			files: None,
		});
		q_rt.executions.insert("p0".into(), exec_done);
		state.runtime.queues.insert("pages".into(), q_rt);

		let single = find_external_item_request(&state, "expert", None)
			.unwrap()
			.expect("single open request matches");
		assert_eq!(single.item, "p1");
		assert_eq!(single.request_id, "req-1");
		assert_eq!(single.link_thread, Some(item_link));
		assert_eq!(single.asker_task, reader_task_1);
		assert_eq!(single.asker_run, Some(reader_run_1));
		assert_eq!(
			single.asker_agent,
			Some(EntityRef {
				id: "reader".into(),
				version: "1.0.0".into(),
			})
		);

		// Add a second active item asking the same expert; falls back to team_link when item has no link.
		let reader_task_2 = Uuid::new_v4();
		let mut exec2 = ItemExecution::new("p2", BTreeSet::from(["reader".into()]));
		fixtures::start(&mut exec2, fixtures::pin(&doc));
		exec2.phase = ItemPhase::Running;
		exec2.open_requests.push(OpenRequest {
			request_id: "req-2".into(),
			asker: "reader".into(),
			asker_task: reader_task_2,
			target: "expert".into(),
			thread: "expert_consult".into(),
			kind: OpenRequestKind::ExternalMember,
			child_task_id: None,
			files: None,
		});
		state
			.runtime
			.queues
			.get_mut("pages")
			.unwrap()
			.executions
			.insert("p2".into(), exec2);

		let err = find_external_item_request(&state, "expert", None)
			.err()
			.expect("ambiguous unkeyed return must refuse");
		assert!(matches!(err, Error::ToolRefused(_)));

		let targeted = find_external_item_request(&state, "expert", Some("req-2"))
			.unwrap()
			.expect("explicit request_id selects p2");
		assert_eq!(targeted.item, "p2");
		assert_eq!(targeted.link_thread, Some(team_link));
	}

	#[test]
	fn draining_member_eligibility_and_caller_settlement_follow_item_and_work_state() {
		let doc = queue_with_external_expert_doc();
		let mut state = make_saved(doc.clone());

		let old_collector_task = Uuid::new_v4();
		let old_collector_run = Uuid::new_v4();
		let new_collector_task = Uuid::new_v4();
		let new_collector_run = Uuid::new_v4();
		let expert_task = Uuid::new_v4();
		let expert_run = Uuid::new_v4();

		state.runtime.members.insert(
			"collector".into(),
			make_member(new_collector_task, new_collector_run, "collector", "2.0.0"),
		);
		state.runtime.draining_members.insert(
			"collector".into(),
			make_member(old_collector_task, old_collector_run, "collector", "1.0.0"),
		);
		state.runtime.draining_members.insert(
			"expert".into(),
			make_member(expert_task, expert_run, "expert", "1.0.0"),
		);

		let slot: QueuedSlot = queued_slots(&doc).into_iter().next().unwrap();
		let mut q_rt = WorkQueueRuntime::new("pages", Some(2), slot);
		let mut exec = ItemExecution::new("p1", BTreeSet::from(["reader".into()]));
		fixtures::start(&mut exec, fixtures::pin(&doc));
		exec.phase = ItemPhase::Running;
		q_rt.executions.insert("p1".into(), exec);
		state.runtime.queues.insert("pages".into(), q_rt);

		// While p1 is still Running and references doc, neither draining member can retire.
		assert!(eligible_draining_members(&state, None).is_empty());
		assert!(!can_settle_draining_caller(
			&state,
			"collector",
			old_collector_task
		));

		// p1 finishes and delivers work to collector; expert is now unreferenced and idle,
		// while collector still holds unfinished work in runtime.work.
		state
			.runtime
			.queues
			.get_mut("pages")
			.unwrap()
			.executions
			.get_mut("p1")
			.unwrap()
			.phase = ItemPhase::Completed;
		state
			.runtime
			.work
			.handoff_to(&doc, "collector", "Reviewed page 1");

		let eligible_without_caller = eligible_draining_members(&state, None);
		assert_eq!(
			eligible_without_caller,
			vec![("expert".to_owned(), expert_task, Some(expert_run))]
		);
		assert!(eligible_draining_members(&state, Some(expert_task)).is_empty());
		assert!(!settle_draining_caller(
			&mut state,
			"collector",
			old_collector_task
		));

		// update_member_returned only updates the draining member matching old_collector_task,
		// leaving the replacement collector in runtime.members untouched.
		update_member_returned(&mut state, "collector", old_collector_task, true);
		assert!(state.runtime.draining_members["collector"].returned);
		assert!(!state.runtime.members["collector"].returned);

		// Once collector finishes its held work, it can settle even if another queue item exists.
		state
			.runtime
			.work
			.answer(&doc, "collector", "Done")
			.unwrap();
		assert!(settle_draining_caller(
			&mut state,
			"collector",
			old_collector_task
		));
		assert!(!state.runtime.draining_members.contains_key("collector"));
	}

	fn attachment(file_id: Uuid) -> ChannelAttachment {
		ChannelAttachment {
			id: file_id,
			tenant: "acme".into(),
			thread: reinhardt::db::associations::ForeignKeyField::new(),
			thread_id: Uuid::new_v4(),
			uploaded_by: "expert".into(),
			idempotency_key: file_id,
			filename: "report.pdf".into(),
			media_type: "application/pdf".into(),
			sha256: "deadbeef".into(),
			size_bytes: 256,
			position: 0,
			content: None,
			object: reinhardt::db::associations::ForeignKeyField::new(),
			object_id: Some(Uuid::new_v4()),
			width: None,
			height: None,
			duration_ms: None,
			wav_object: reinhardt::db::associations::ForeignKeyField::new(),
			wav_object_id: None,
			wav_sha256: None,
			wav_size_bytes: None,
			message_key: None,
			planned_completion: None,
			description: None,
			deliverable_id: None,
		}
	}

	#[test]
	fn append_exchange_summary_preserves_exchanged_attachment_ids() {
		let file_id = Uuid::new_v4();
		let key = "team-notice:run:k:0:files";
		let expected_id = ChannelAttachment::exchanged_id(file_id, key);
		let file = attachment(file_id);
		let mut content = String::from("Reply text");
		append_exchange_summary(&mut content, &[file], key);
		assert!(content.contains("Aidash notice [thread_attachments]"));
		assert!(content.contains(&format!("\"attachment\":\"{expected_id}\"")));
		assert!(content.contains("\"sha256\":\"deadbeef\""));
		assert!(content.contains("\"bytes\":256"));
	}

	fn joined_team(request: Option<&str>, target: Value) -> (Saved, Topology) {
		let entry = if request.is_some() { "lead" } else { "hub" };
		let link = |from: &str, to: &str, ask: bool| {
			let pair = json!([[from, to]]);
			json!({
				"id": format!("{from}-{to}"), "why": "Test route",
				"participants": [from, to], "writers": [from, to],
				"ask": if ask { pair.clone() } else { json!([]) },
				"pass": if ask { json!([]) } else { pair },
			})
		};
		let agent = |id: &str| json!({"id": id, "agent": "worker@1.0.0", "why": "Works"});
		let doc: Topology = serde_json::from_value(json!({
			"participants": [
				agent("lead"), agent("hub"), agent("left"), agent("right"),
				target,
			],
			"threads": [
				link("lead", "hub", true),
				link("hub", "left", false), link("hub", "right", false),
				link("left", "ext", false), link("right", "ext", false),
			],
			"entry_points": [entry], "exit_points": ["lead"], "why_entry_exit": "Test",
		}))
		.unwrap();
		let mut saved = make_saved(doc.clone());
		let work = &mut saved.runtime.work;
		work.handoff(&doc, "start").unwrap();
		if let Some(request) = request {
			work.ask_request(&doc, "lead", "lead-hub", "hub", "q", request)
				.unwrap();
		}
		work.pass(&doc, "hub", "look", None, 1).unwrap();
		(saved, doc)
	}

	#[rstest::rstest]
	#[case::ask(Some("req-1"))]
	#[case::handoff(None)]
	fn joined_agent_keeps_each_pass_exchange_across_journal_reload(#[case] request: Option<&str>) {
		let (mut saved, doc) = joined_team(
			request,
			json!({"id": "ext", "agent": "worker@1.0.0", "why": "Answers"}),
		);
		let [early, late, receiver, link, source, exchange] =
			std::array::from_fn(|_| Uuid::new_v4());
		let files = [attachment(Uuid::new_v4()), attachment(Uuid::new_v4())];
		let original = DeferredExchange {
			author: early,
			receiver,
			link,
			source,
			exchange,
			attachments: files.iter().map(|file| file.id).collect(),
		};
		let work = &mut saved.runtime.work;
		let first = work.pass(&doc, "right", "same", None, 1).unwrap();
		work.record_author(first.added, early);
		assert!(first.notices.is_empty());
		assert!(work.defer_exchange("ext", first.added, false, &original));
		*work = serde_json::from_value(serde_json::to_value(&*work).unwrap()).unwrap();
		let mut last = work.pass(&doc, "left", "same", None, 1).unwrap();
		work.record_author(last.added, late);
		assert_eq!(last.notices.len(), 1);

		let key = "team-notice:run:key:0";
		let parts = by_request(&saved, last.notices.remove(0), key);
		assert_eq!(parts.len(), 2);
		assert_ne!(parts[0].0, parts[1].0);
		assert_eq!(parts[0].1.request.as_deref(), request);
		assert_eq!(parts[1].1.request.as_deref(), request);
		assert_eq!(parts[0].1.author, Some(early));
		assert_eq!(parts[1].1.author, Some(late));
		assert_eq!(parts[0].1.messages.len(), 1);
		assert_eq!(parts[1].1.messages.len(), 1);
		assert_eq!(parts[0].1.messages[0].exchange(), Some(&original));
		assert_eq!(parts[1].1.messages[0].exchange(), None);
		let latter = [attachment(Uuid::new_v4())];
		assert!(matches!(
			part_origins(NoticeOrigin::Exchange(late, &latter, None), key, &parts)[..],
			[
				(NoticeOrigin::Deferred(held), Some(author)),
				(NoticeOrigin::Exchange(sender, [_], None), None),
			] if held == &original && author == early && sender == late
		));
		assert!(matches!(
			part_origins(NoticeOrigin::Run(late), key, &parts)[..],
			[(NoticeOrigin::Deferred(held), _), (NoticeOrigin::Run(_), _)] if held == &original
		));
	}

	#[test]
	fn an_earlier_return_keeps_its_own_files_until_the_last_answer() {
		let (mut saved, doc) = joined_team(
			Some("req-1"),
			json!({"id": "ext", "agent": "worker@1.0.0", "why": "Answers"}),
		);
		let original = DeferredExchange {
			author: Uuid::new_v4(),
			receiver: Uuid::new_v4(),
			link: Uuid::new_v4(),
			source: Uuid::new_v4(),
			exchange: Uuid::new_v4(),
			attachments: vec![Uuid::new_v4()],
		};
		let work = &mut saved.runtime.work;
		let early = work.answer_request(&doc, "left", "req-1", "same").unwrap();
		assert!(early.is_empty());
		assert!(work.defer_exchange("lead", 0, true, &original));
		let mut last = work.answer_request(&doc, "right", "req-1", "same").unwrap();
		assert_eq!(last.len(), 1);
		let key = "team-notice:run:return:0";
		let parts = by_request(&saved, last.remove(0), key);
		let files = [attachment(Uuid::new_v4())];
		let late = Uuid::new_v4();
		assert!(matches!(
			part_origins(NoticeOrigin::Exchange(late, &files, Some(original.link)), key, &parts)[..],
			[
				(NoticeOrigin::Deferred(held), Some(author)),
				(NoticeOrigin::Exchange(sender, [_], Some(link)), None),
			] if held == &original && author == original.author && sender == late && link == original.link
		));
	}

	#[rstest::rstest]
	#[case::an_ask(Some("req-1"), "team-notice:seat-ask:req-1:run:key:0")]
	#[case::a_hand_off(None, "team-notice:run:key:0")]
	fn work_that_reaches_an_external_agent_seat_from_two_runs_names_both_authors(
		#[case] request: Option<&str>,
		#[case] first: &str,
	) {
		let (mut saved, doc) = joined_team(
			request,
			json!({"id": "ext", "external_agent": "claude-ext@1.0.0", "why": "Answers"}),
		);
		let work = &mut saved.runtime.work;
		let authors = [Uuid::from_u128(7), Uuid::from_u128(8)];
		let mut notices = Vec::new();
		for (seat, author) in ["left", "right"].into_iter().zip(authors) {
			let pass = work.pass(&doc, seat, "same", None, 1).unwrap();
			work.record_author(pass.added, author);
			notices.extend(pass.notices);
		}
		assert_eq!(notices.len(), 1);
		let parts = by_request(&saved, notices.remove(0), "team-notice:run:key:0");
		assert_eq!(
			parts
				.iter()
				.map(|(key, part)| (key.as_str(), part.author))
				.collect::<Vec<_>>(),
			[
				(first, Some(authors[0])),
				(format!("{first}:copy-1").as_str(), Some(authors[1])),
			]
		);
		// The files of the releasing Pass go with its own text only.
		let files = [attachment(Uuid::from_u128(1))];
		let key = "team-notice:run:key:0";
		let origins = part_origins(
			NoticeOrigin::Exchange(authors[1], &files, None),
			key,
			&parts,
		);
		assert!(matches!(
			origins[..],
			[
				(NoticeOrigin::Run(author), Some(_)),
				(NoticeOrigin::Exchange(run, [_], None), None),
			] if author == authors[0] && run == authors[1]
		));

		// A later post with the same text is no part of that work. Its writer and its
		// files stay with it.
		let text = parts[0].1.messages[0].clone();
		let post = Notice {
			recipient: Some("ext".into()),
			messages: vec![text.clone()],
			pieces: Vec::new(),
		};
		let parts = by_request(&saved, post, key);
		assert_eq!(parts.len(), 1);
		assert_eq!(parts[0].0, key);
		assert_eq!((&parts[0].1.request, parts[0].1.author), (&None, None));
		let other = Uuid::from_u128(9);
		assert!(matches!(
			part_origins(NoticeOrigin::Exchange(other, &files, None), key, &parts)[..],
			[(NoticeOrigin::Exchange(run, [_], None), None)] if run == other
		));
		let message: aidash_domain::Message = serde_json::from_value(json!({
			"id": Uuid::from_u128(2), "thread_id": Uuid::from_u128(3), "sender": "alice",
			"content": render_texts(std::slice::from_ref(&text)), "idempotency_key": null, "created_at": "2026-12-23T00:00:00Z",
		}))
		.unwrap();
		assert!(matches!(
			part_origins(NoticeOrigin::Requester(&message), key, &parts)[..],
			[(NoticeOrigin::Requester(_), None)]
		));
	}

	#[test]
	fn is_settled_checks_items_pending_nodes_work_and_draining_members() {
		let doc = queue_with_external_expert_doc();
		let mut state = make_saved(doc.clone());
		let slot: QueuedSlot = queued_slots(&doc).into_iter().next().unwrap();
		let mut q_rt = WorkQueueRuntime::new("pages", Some(2), slot);
		q_rt.executions.insert(
			"p1".into(),
			ItemExecution::new("p1", BTreeSet::from(["reader".into()])),
		);
		state.runtime.queues.insert("pages".into(), q_rt);
		assert!(!is_settled(&state));

		state
			.runtime
			.queues
			.get_mut("pages")
			.unwrap()
			.executions
			.get_mut("p1")
			.unwrap()
			.phase = ItemPhase::Completed;
		assert!(is_settled(&state));

		state.runtime.pending_nodes.insert(
			"k".into(),
			work_queues::PendingNode::Notice {
				seat: "expert".into(),
				target: aidash_domain::nodes::NodeAddress::parse(
					"aidash://calm-heron/able-oak-abcd1234",
				)
				.unwrap(),
				content: vec![NoticeText::agent("hi")],
			},
		);
		assert!(!is_settled(&state));
		state.runtime.pending_nodes.clear();

		state.state.pending_nodes.insert(
			"k".into(),
			aidash_domain::topology::journal::PendingNode::Notice {
				seat: "expert".into(),
				target: aidash_domain::nodes::NodeAddress::parse(
					"aidash://calm-heron/able-oak-abcd1234",
				)
				.unwrap(),
				content: vec![NoticeText::agent("hi")],
			},
		);
		assert!(!is_settled(&state));
		state.state.pending_nodes.clear();

		state.runtime.draining_members.insert(
			"collector".into(),
			make_member(Uuid::new_v4(), Uuid::new_v4(), "collector", "1.0.0"),
		);
		state.runtime.work.handoff_to(&doc, "collector", "work");
		assert!(!is_settled(&state));

		state
			.runtime
			.work
			.answer(&doc, "collector", "done")
			.unwrap();
		assert!(is_settled(&state));
	}

	#[test]
	fn a_script_runs_in_the_first_persistent_entry_point_only() {
		let mut doc = queue_with_external_expert_doc();
		doc.participants.push(
			serde_json::from_value(json!({
				"id": "remote", "node": "aidash://calm-heron/able-oak-abcd1234", "why": "Another Node"
			}))
			.unwrap(),
		);
		let mut entries = |ids: &[&str]| {
			doc.entry_points = ids.iter().map(|id| (*id).to_owned()).collect();
			script_entry(&doc).map(str::to_owned)
		};
		assert_eq!(
			entries(&["reader", "remote", "expert", "feeder"]).as_deref(),
			Some("expert")
		);
		// A queued or remote Entry Point has no local member to run the script.
		assert_eq!(entries(&["reader", "remote"]), None);
	}

	#[test]
	fn send_refusal_formats_send_held_and_other_refusals() {
		assert_eq!(
			send_refusal(&topology::journal::Refusal::SendHeld),
			json!({"status":"refused","code":"send_held","reason":"send_held",
				"refusal":{"team":"send_held"}})
		);
		assert_eq!(
			send_refusal(&topology::journal::Refusal::StaleHolder),
			json!({"status":"refused","code":"refused",
				"reason":topology::journal::Refusal::StaleHolder.to_string(),
				"refusal":{"team":"stale_holder"}})
		);
		assert!(
			!topology::journal::Refusal::StaleHolder
				.to_string()
				.contains("StaleHolder")
		);
	}
}
