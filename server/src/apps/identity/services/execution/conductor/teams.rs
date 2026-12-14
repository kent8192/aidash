//! Apply Subnode Journal decisions and deliver their notices to the recipients.
use super::*;
use crate::apps::execution::models::RunInput;
use crate::apps::execution::models::subnodes::SubnodeOperationReceipt;
use crate::apps::workspaces::models::{ChannelAttachment, Message};
use aidash_domain::topology::journal::{
	AppliedTopology, Change as JournalChange, ParticipantBinding, Route,
};
use aidash_domain::{
	Task,
	federation::execution::node_handoff::ConfirmedInput,
	role_prompts::{Participant as RoleSeat, Pinned as RolePrompt, Position},
	topology::team::{Notice, Work},
};

#[derive(Default, Serialize, Deserialize)]
pub(crate) struct Runtime {
	pub members: BTreeMap<String, Member>,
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
	#[serde(default)]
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
	/// The member returned its work and waits to be asked again. Cleared when
	/// it receives a notice. A settled team completes such members (ADR 0195).
	#[serde(default)]
	pub(super) returned: bool,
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

pub(super) async fn root_is_open(access: &mut Access, root: Uuid) -> Result<bool> {
	Ok(native::query(
		&Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("threads"))
			.and_where(Expr::col("id").eq(Expr::value(root)))
			.and_where(Expr::col("deleted_at").is_null())
			.and_where(Expr::col("closed_at").is_null())
			.and_where(Expr::col("archived_at").is_null())
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut **access.tx)
	.await?
	.is_some())
}

pub(super) async fn parent_thread(access: &mut Access, thread: Uuid) -> Result<Option<Uuid>> {
	native::query_scalar::<Option<Uuid>>(
		&Query::select()
			.column(Alias::new("card_thread_id"))
			.from(Alias::new("threads"))
			.and_where(Expr::col("id").eq(Expr::value(thread)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **access.tx)
	.await
	.map(Option::flatten)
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

/// Resolve the admitted Conductor for a local Entry Point to which the host
/// handed confirmed inputs. A sibling, replacement or arbitrary Subnode Run
/// never inherits this read path from the shared Node.
pub(crate) async fn node_input_admission(
	access: &mut Access,
	run: &aidash_domain::RunMetadata,
) -> Result<Option<Uuid>> {
	let Some(card) = parent_thread(access, run.thread_id).await? else {
		return Ok(None);
	};
	let Some(state) = saved(access, card).await? else {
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
	let received =
		crate::apps::workspaces::repositories::conducted::received_root(access, admission).await?;
	Ok(received
		.filter(|root| root.thread_id == card)
		.map(|_| admission))
}

pub(crate) async fn require_open_root(access: &mut Access, root: Uuid) -> Result<()> {
	if !root_is_open(access, root).await? {
		return Err(Error::Conflict("The Card is closed or unavailable.".into()));
	}
	Ok(())
}

async fn link(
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
			},
		)
		.await?;
	f.store
		.record_thread_tenant_in(&mut access.tx, id, &tenant, &subject)
		.await?;
	Ok(id)
}

/// End a Participant's Task that a Topology change replaced or removed (#1384
/// decision 5). Cancelling the Run alone left the Task RUNNING, so it never
/// Folded, never pruned and kept its volume. A completed Task keeps its status.
pub(super) async fn end_replaced_task(access: &mut Access, f: &Federation, id: Uuid) -> Result<()> {
	let task: aidash_domain::Task = crate::database::query_as(
		&Query::select()
			.column(reinhardt::query::ColumnRef::Asterisk)
			.from(Alias::new("tasks"))
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(&mut **access.tx)
	.await?;
	if task.status.is_terminal() {
		return Ok(());
	}
	let owner = task
		.owner
		.clone()
		.unwrap_or_else(|| task.created_by.clone());
	f.store
		.transition_in(
			access.tx.native_mut(),
			task.id,
			task.revision,
			&owner,
			aidash_domain::TaskStatus::Cancelled,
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
pub(super) async fn conduct(
	access: &mut Access,
	f: &Federation,
	run: &Run,
	task: &Task,
	doc: Topology,
	team: BTreeMap<String, Team>,
	op: &str,
	input: &Value,
	key: &str,
	node_inputs: &[ConfirmedInput],
) -> Result<Value> {
	let previous = saved(access, task.thread_id).await?;
	// A document names a model only as id@version. A Participant on the Card's
	// model runs with the Card's reasoning effort, so a Duty's chosen effort
	// still reaches its worker (#1384).
	let team: BTreeMap<String, Team> = team
		.into_iter()
		.map(|(id, mut t)| {
			if let (Some(model), Some(card)) = (t.model.as_mut(), task.task_model.as_ref())
				&& model.model == card.model
			{
				model.reasoning_effort = card.reasoning_effort;
			}
			(id, t)
		})
		.collect();

	if op == "work_handoff" {
		let mut state = previous.ok_or(Error::Forbidden)?;
		if state.runtime.conductor != Some(run.id) {
			return Err(Error::Refused(format!(
				"The team on Thread {} belongs to another Conductor Run. Reapply its current document (revision {}) before handing work over.",
				task.thread_id, state.revision
			)));
		}
		if let Some(member) = ended_member(access, &state.runtime).await? {
			// Name the team: a Conductor that also runs Task Plan entries
			// otherwise reads this as a refusal for the entry it just applied
			// and rebuilds its plan (#1409).
			return Err(Error::Refused(format!(
				"The team placed directly on Thread {} has an ended member, `{member}`. Reapply that Thread's current document (revision {}) before handing work over to it. Task Plan entries are separate: their members and Work Queue items start with task_plan_apply and need no work_handoff.",
				task.thread_id, state.revision
			)));
		}
		let text = content(input, "instruction")?;
		let received = if run.is_local(f.config.deployment.as_str()) {
			None
		} else {
			nodes::arrival(access, task.thread_id).await?
		};
		let queued_members = work_queues::queued_member_ids(&state.runtime);
		let has_non_queued_entry = state
			.document
			.entry_points
			.iter()
			.any(|id| !queued_members.contains(id));
		let queue_tasks =
			work_queues::handoff_sources(access, f, &mut state, run, task, text, key).await?;
		let dispatch = if has_non_queued_entry {
			let mut notices: Vec<Notice> = state
				.change(
					&mut **access.tx,
					JournalChange::Routed(Route::HandedOff { text: text.into() }),
					format!("{}:{key}:handoff", run.id),
				)
				.await?
				.into_iter()
				.filter(|n| {
					n.recipient
						.as_ref()
						.is_none_or(|id| !queued_members.contains(id))
				})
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
						super::require_handoff_reads(
							access,
							&run.metadata(),
							&member.agent,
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
							use std::fmt::Write as _;
							let mut text = format!("Confirmed input Message {}", result.message);
							for file in &result.attachments {
								let _ = write!(
									text,
									"\n- Attachment {} SHA-256 {}",
									file.id, file.sha256
								);
							}
							notice.messages.push(text);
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
		let mut team_tasks: Vec<Uuid> = state.runtime.members.values().map(|m| m.task).collect();
		team_tasks.extend(queue_tasks);
		let result = json!({"team_wait":true,"dispatch":dispatch,"team_tasks":team_tasks,"wait_seconds":3600});
		record_work(access, f, &state, run, "Work handed to the Entry Points").await?;
		return super::record_receipt(access, run, op, input, key, result).await;
	}
	if op != "topology_apply" {
		return Err(Error::Forbidden);
	}
	let revision = previous.as_ref().map_or(0, |s| s.revision);
	if input.get("revision").and_then(Value::as_i64).unwrap_or(0) != revision {
		return Err(Error::Conflict("The Topology revision changed.".into()));
	}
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
						agent: t.agent.clone(),
						model: t.model.clone(),
						allowance: t.allowance.clone(),
						role_prompt: run.context.role_prompt.as_ref().map(|p| {
							RolePrompt::new(p.requester(), participant_position(&doc, id))
						}),
					},
				)
			})
			.collect();
	let participants: BTreeMap<_, _> = team
		.values()
		.map(|t| {
			(
				format!("{}@{}", t.agent.id, t.agent.version),
				t.agent.clone(),
			)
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
			let mut old = management.lock(old_id).await?.ok_or(Error::Forbidden)?;
			if old.state == aidash_domain::subnodes::State::Active
				&& old.leader.is_none()
				&& ((same_document && ended_member(management.access, &runtime).await?.is_some())
					|| old.creator_run_id != run.id)
			{
				management
					.dissolve(&old, aidash_domain::subnodes::EndReason::Dissolved)
					.await?;
				old.state = aidash_domain::subnodes::State::Dissolved;
			}
			if old.state == aidash_domain::subnodes::State::Active {
				let mut removed = Vec::new();
				for (id, member) in &runtime.members {
					if team
						.get(id)
						.is_some_and(|new| new.agent == member.agent && new.model == member.model)
					{
						continue;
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
					if let Some(member) = runtime.members.remove(&id)
						&& let Some(member_run) = member.run
					{
						f.store
							.control_in(
								&mut management.access.tx,
								member_run,
								aidash_domain::RunControlAction::Cancel,
							)
							.await?;
					}
				}
				if old.leader.is_none() {
					for member in &old.members {
						if !participants
							.values()
							.any(|a| a.id == member.agent_id && a.version == member.agent_version)
						{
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
		run.thread_id,
	)
	.await?;
	work_queues::sync_queues(&doc, &limits, &mut runtime)?;
	let queued_members = work_queues::queued_member_ids(&runtime);
	runtime.allowances = team
		.iter()
		.map(|(id, t)| (id.clone(), t.allowance.clone()))
		.collect();
	runtime.models = team
		.iter()
		.filter_map(|(id, t)| Some((id.clone(), t.model.clone()?)))
		.collect();
	let subjects = management.access.subjects.clone();
	let mut members = BTreeMap::new();
	let mut updates = Vec::new();
	let document = serde_json::to_string(&doc)?;
	for (id, t) in team {
		if queued_members.contains(&id) {
			if let Some(old_member) = runtime.members.remove(&id)
				&& let Some(old_run) = old_member.run
			{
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
			.filter(|m| m.agent == t.agent && m.model == t.model)
		{
			m.allowance = t.allowance;
			updates.push(Notice {
				recipient: Some(id.clone()),
				messages: vec![format!(
					"The team changed to revision {}. The current Topology is {document}.",
					revision + 1,
				)],
			});
			members.insert(id, m);
			continue;
		}
		// An External Agent works only as a Work Queue worker. A hand-over to a
		// member seat goes through the recipient read check, which an External
		// Agent's subject never passes, so it is refused by name here (#1384).
		if t.external {
			return Err(Error::Refused(format!(
				"{id} is an External Agent, which can only work as a Work Queue worker. Put it in a Work Queue or name an Agent."
			)));
		}
		management.access.subjects = subjects.clone();
		let instruction = format!(
			"Your Participant id is {id}.\nUse ask for a declared question, pass to hand work on, and work_return to answer. Your Topology is {document}."
		);
		let (child, agent) = management
			.task_for(
				subnode.as_ref().ok_or(Error::Forbidden)?,
				&t.agent,
				&run.metadata(),
				&format!("{key}:{id}"),
				&id,
				&instruction,
				None,
				t.model.clone(),
				None,
			)
			.await?;
		if let Some(&old) = replaced.get(&id)
			&& old != child
		{
			use crate::apps::execution::repositories::task_pods;
			if let Some(notice) =
				task_pods::inspection::restart_notice(&f.store, &mut **management.access.tx, old)
					.await?
			{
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
			return Err(Error::Forbidden);
		};
		park(management.access, f, run, role_prompt.clone()).await?;
		members.insert(
			id,
			Member {
				task: child,
				run: receiver,
				pending: vec![],
				agent,
				model: t.model,
				receives_node_inputs: false,
				allowance: t.allowance,
				role_prompt,
				returned: false,
			},
		);
	}
	management.access.subjects = subjects;
	// Every replaced Task that no member keeps ends now; its Layer either went
	// to the replacement above or is released after its prune (#1384).
	for (_, old) in replaced {
		if !members.values().any(|m: &Member| m.task == old) {
			end_replaced_task(management.access, f, old).await?;
		}
	}
	runtime.members = members;
	let mut links = BTreeMap::new();
	for written in &doc.threads {
		let thread = match runtime.links.remove(&written.id) {
			Some(id) => id,
			None => link(management.access, f, run, task.thread_id, &written.id).await?,
		};
		links.insert(written.id.clone(), thread);
	}
	for id in runtime.links.values() {
		// A link the new document drops becomes read-only from now on:
		// `conducted::read_only` refuses every write to a closed nested Thread,
		// and its Card's archive and deletion carry it. Keep the first drop time.
		native::query(
			&Query::update()
				.table(Alias::new("threads"))
				.value(Alias::new("closed_at"), chrono::Utc::now())
				.and_where(Expr::col("id").eq(Expr::value(*id)))
				.and_where(Expr::col("closed_at").is_null())
				.and_where(Expr::col("deleted_at").is_null())
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut **management.access.tx)
		.await?;
	}
	runtime.links = links;
	runtime.conductor = Some(run.id);
	let instructions = serde_json::from_value::<Option<_>>(input["playbook_instructions"].clone())?
		.unwrap_or(pending_instructions);
	runtime.started_at.get_or_insert_with(chrono::Utc::now);
	let mut result = json!({"revision":revision+1,"violations":[]});
	if !layer_notices.is_empty() {
		result["task_layers"] = json!(layer_notices);
	}
	let mut state = Saved {
		document: doc,
		revision: revision + 1,
		subnode: subnode.map(|s| s.id),
		stream: Some(super::journal::stream(&mut **management.access.tx, task.thread_id).await?),
		state: prior_state,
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
		if state.state.work.unfinished(&id) {
			state
				.change(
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
			json!({"run_id":run.id, "links":state.runtime.links, "revision":state.revision,"reasons":reasons,"document":state.document,"runs":state.runtime.members.iter().map(|(id,m)|(id,m.run)).collect::<BTreeMap<_,_>>(),"request":input.get("request")}),
		)
		.await?;
	super::record_receipt(management.access, run, op, input, key, result).await
}

fn content<'a>(input: &'a Value, key: &str) -> Result<&'a str> {
	input[key]
		.as_str()
		.filter(|s| !s.trim().is_empty())
		.ok_or_else(|| Error::Invalid(format!("A nonempty {key} is required.")))
}

fn participant_position(doc: &Topology, id: &str) -> Position {
	let moderator = doc.threads.iter().any(
		|thread| matches!(&thread.wake, Some(topology::Wake::Moderator(member)) if member == id),
	);
	let board = doc.threads.iter().any(|thread| {
		(thread.participants.len() >= 3 || thread.wake.is_some())
			&& thread.participants.iter().any(|member| member == id)
			&& !matches!(&thread.wake, Some(topology::Wake::Moderator(member)) if member == id)
	});
	Position::Participant(RoleSeat {
		entry: doc.entry_points.iter().any(|member| member == id),
		exit: doc.exit_points.iter().any(|member| member == id),
		moderator,
		board,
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
	let mut run = RunInput::locked_run(&mut **access.tx, id).await?;
	run.state = waiting;
	run.recovery.team_wait = true;
	run.context.role_prompt = role_prompt;
	let observed = RunInput::for_run(&mut **access.tx, id)
		.await?
		.last()
		.map_or(run.observed_input_seq, |i| i.seq);
	native::query(
		&Query::update()
			.table(Alias::new("task_executions"))
			.value(Alias::new("phase"), "WAITING")
			.value(Alias::new("observed_input_seq"), observed)
			.value(Alias::new("pending"), run.stored_pending()?)
			.value(Alias::new("context"), serde_json::to_value(&run.context)?)
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut **access.tx)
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

/// A Router or Watcher has exactly one script invocation. The Duty's business
/// event reaches all Entry Points after the Router decides to start work.
pub(super) async fn start_script(
	access: &mut Access,
	f: &Federation,
	state: &mut Saved,
	run: &Run,
	task: &Task,
	key: &str,
) -> Result<Value> {
	let description = task.description.as_str();
	let entry = state
		.document
		.entry_points
		.first()
		.ok_or(Error::Forbidden)?;
	let member_task = state
		.runtime
		.members
		.get(entry)
		.ok_or(Error::Forbidden)?
		.task;
	let notice = Notice {
		recipient: Some(entry.clone()),
		messages: vec![description.to_owned()],
	};
	deliver(access, f, state, run, task, key, vec![notice], None, &[]).await?;
	Ok(json!({"task_id":member_task,"wait_seconds":3600}))
}

struct FileExchange {
	conductor: bool,
	recipients: BTreeMap<String, Uuid>,
	files: Vec<ChannelAttachment>,
}

/// Recheck the precise result records at every receiving Entry Point before launch.
pub(super) async fn require_entry_inputs(
	access: &mut Access,
	f: &Federation,
	state: &Saved,
	messages: &[aidash_domain::Message],
) -> Result<()> {
	if messages.is_empty() {
		return Ok(());
	}
	for id in &state.document.entry_points {
		if state
			.document
			.participants
			.iter()
			.any(|seat| matches!(seat, Participant::Node { id: node, .. } if node == id))
		{
			// The Node grant pins and rechecks its own copy of the input references.
			continue;
		}
		let member = state.runtime.members.get(id).ok_or(Error::Forbidden)?;
		let run = member.run.ok_or(Error::Forbidden)?;
		let receiver = goals::task(&mut **access.tx, member.task, false).await?;
		let chain = super::recipient_subjects(access, run).await?;
		let identity = access.identity.clone();
		let mut reader = access.publisher_view(identity, chain).await?;
		reader.context = json!({"thread_id":receiver.thread_id,"task_id":receiver.id});
		for message in messages {
			reader.context["subnode_read_threads"] =
				json!(delivery_proof_threads(&mut reader, message.thread_id).await?);
			let source = reader.thread(message.thread_id).await?;
			if !reader.decide(&source, "thread.read").await?
				|| !reader.message_visible(message).await?
			{
				return Err(Error::Refused(format!(
					"Entry Point {id} cannot read confirmed result {}.",
					message.id
				)));
			}
			admit_notice(
				&mut reader,
				f,
				run,
				message,
				&RunInput::plan_input_key(message.id),
			)
			.await?;
		}
	}
	Ok(())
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
		notice.messages.push(format!(
			"Playbook instruction for seat {who}\n\n{instruction}"
		));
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
	for (i, mut notice) in notices.into_iter().enumerate() {
		if let Some(queue) =
			work_queues::enqueue_pass(&mut access.tx, state, &notice, sender.task_id).await?
		{
			work_queues::dispatch_queue_batch(access, f, state, sender, &queue, key).await?;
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
						.ok_or(Error::Forbidden)
				})
				.transpose()?;
			let request = format!("team-node:{}:{key}:{i}", sender.id);
			let (task, model) = nodes::handoff(
				access,
				f,
				sender,
				root,
				&target,
				&request,
				&notice.messages.join("\n\n"),
				who,
				state.revision,
				node_inputs,
				state.cause_at(route_sequence),
				agent.as_ref(),
			)
			.await?;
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
			dispatch.push(json!({"task_id":task.id,"node":target,"model":model,"agent":agent.unwrap_or_else(nodes::executor)}));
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

/// Nothing is left to do in the team: no participant holds unfinished work and
/// its Work Queues are settled. A Running Task Plan entry reads Finished then.
pub(super) fn is_settled(state: &Saved) -> bool {
	state.state.finished()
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
	let mut ended = Vec::new();
	let returned: Vec<(Uuid, Option<Uuid>)> = state
		.runtime
		.members
		.values()
		.filter(|member| member.returned && Some(member.task) != caller)
		.map(|member| (member.task, member.run))
		.collect();
	for (id, run) in returned {
		let task = goals::task(&mut **tx, id, false).await?;
		if task.status.is_terminal() {
			continue;
		}
		let Some(owner) = task.owner.clone() else {
			continue;
		};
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
			crate::store::Publication::by(run.unwrap_or(id), false),
			None,
			&[],
		))
		.await;
		if result.is_err() {
			tx.rollback_to_savepoint(savepoint).await?;
		}
		tx.release_savepoint(savepoint).await?;
		if let Err(error) = result {
			if crate::apps::execution::models::subnode_journal::batch::conflicted(&error) {
				return Err(error);
			}
			continue;
		}
		if let Some(name) = state
			.runtime
			.members
			.iter()
			.find_map(|(name, m)| (m.task == id).then(|| name.clone()))
		{
			state
				.change(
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
		if let Some(run) = run {
			let current = RunInput::locked_run(&mut **tx, run).await?;
			if !current.metadata().phase.is_terminal()
				&& current.control != aidash_domain::RunControl::Cancelled
			{
				store
					.control_in(tx, run, aidash_domain::RunControlAction::Cancel)
					.await?;
			}
		}
	}
	Ok(ended)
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
	complete_returned_members(store, tx, &mut state, None).await?;
	Ok(())
}

#[derive(Clone, Copy)]
enum NoticeOrigin<'a> {
	Run(Uuid),
	Exchange(Uuid, &'a [ChannelAttachment], Option<Uuid>),
	Requester(&'a aidash_domain::Message),
	System,
}

pub(super) async fn deliver_queue_notice(
	store: &crate::store::Store,
	tx: &mut crate::database::native::Transaction,
	state: &mut Saved,
	root: Uuid,
	mut notice: Notice,
	key: String,
) -> Result<()> {
	instruct_seat(tx, state, &mut notice).await?;
	let content = notice.messages.join("\n\n");
	let Some(who) = notice.recipient else {
		let conductor = state.runtime.conductor.ok_or(Error::Forbidden)?;
		return work_queues::deliver_notice_in(
			store,
			tx,
			root,
			conductor,
			&content,
			key,
			state.cause(),
		)
		.await;
	};
	if let Some(Participant::Node { node, .. }) =
		state.document.participants.iter().find(|p| p.id() == who)
	{
		// Settlement has only the store transaction. Reserve these pieces
		// until the post-commit dispatcher has the creator's live authority.
		let delivery = work_queues::PendingNode::Notice {
			seat: who,
			target: aidash_domain::nodes::NodeAddress::parse(node)?,
			content,
		};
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
	let member = state.runtime.members.get(&who).ok_or(Error::Forbidden)?;
	let receives_node_inputs = member.receives_node_inputs;
	let thread = goals::task(&mut **tx, member.task, false).await?.thread_id;
	let pending = if let Some(run) = member.run {
		work_queues::deliver_notice_in(
			store,
			tx,
			thread,
			run,
			&content,
			key.clone(),
			state.cause(),
		)
		.await?;
		None
	} else {
		let (message, _) = Message::append_caused(
			&mut **tx,
			thread,
			"system",
			&content,
			&key,
			None,
			state.cause(),
		)
		.await?;
		Some((message.id, key.clone()))
	};
	state
		.change(
			&mut **tx,
			JournalChange::Woken {
				participant: who.clone(),
				pending,
				receives_node_inputs,
			},
			format!("wake:{key}"),
		)
		.await?;
	let member = state
		.runtime
		.members
		.get_mut(&who)
		.ok_or(Error::Forbidden)?;
	member.returned = false;
	member
		.pending
		.clone_from(&state.state.members[&who].pending);
	Ok(())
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
	// New input ends a member's wait after `work_return`.
	if let Some(member) = notice
		.recipient
		.as_ref()
		.and_then(|who| state.runtime.members.get_mut(who))
	{
		member.returned = false;
	}
	let (id, mut source) = match &notice.recipient {
		Some(who) => {
			let member = state.runtime.members.get(who).ok_or(Error::Forbidden)?;
			let task = goals::task(&mut **access.tx, member.task, false).await?;
			(member.run, task.thread_id)
		}
		None => {
			let id = state.runtime.conductor.ok_or(Error::Forbidden)?;
			let run = RunInput::locked_run(&mut **access.tx, id).await?;
			// An admitted Conductor uses its private receiving Card here.
			let source = if run.is_local(f.config.deployment.as_str()) {
				run.thread_id
			} else {
				crate::apps::workspaces::repositories::conducted::received_root(access, id)
					.await?
					.ok_or(Error::Forbidden)?
					.thread_id
			};
			(Some(id), source)
		}
	};
	let mut content = notice.messages.join("\n\n");
	let mut key = key;
	if let NoticeOrigin::Exchange(_, files, link) = origin {
		if let Some(link) = link {
			source = link;
		}
		key.push_str(aidash_domain::run_input::TEAM_FILE_EXCHANGE_SUFFIX);
		content.push_str("\n\nThread Attachments:");
		for file in files {
			use std::fmt::Write as _;
			let attachment = ChannelAttachment::exchanged_id(file.id, &key);
			let _ = write!(
				content,
				"\n- {:?} · attachment {attachment} · SHA-256 {} ({} bytes)",
				file.filename, file.sha256, file.size_bytes
			);
		}
	}

	let publisher = match origin {
		NoticeOrigin::Run(run) | NoticeOrigin::Exchange(run, ..) => Some(run),
		_ => None,
	};
	let (message, inserted) = Message::append_caused(
		&mut **access.tx,
		source,
		sender,
		&content,
		&key,
		publisher,
		state.cause_at(causing_sequence),
	)
	.await?;
	if inserted && let NoticeOrigin::Requester(original) = origin {
		crate::apps::workspaces::models::ChannelAttachment::copy_message(
			&mut **access.tx,
			original,
			&message,
		)
		.await?;
	}
	if inserted && let NoticeOrigin::Exchange(_, files, _) = origin {
		ChannelAttachment::copy_exchange(&mut **access.tx, files, &message, &key).await?;
	}
	if let Some(id) = id {
		admit_notice(access, f, id, &message, &key).await?;
	}
	if let Some(participant) = notice.recipient {
		let m = state
			.runtime
			.members
			.get_mut(&participant)
			.ok_or(Error::Forbidden)?;
		let pending = id.is_none().then(|| (message.id, key.clone()));
		if let Some(item) = &pending {
			m.pending.push(item.clone());
		}
		let receives_node_inputs = m.receives_node_inputs;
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
	if let Some(id) = publisher {
		crate::store::Store::insert_output_in(&mut access.tx, id, source, "message", message.id)
			.await?;
	}
	Ok(())
}

async fn notify_send_hold(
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

pub(super) fn send_refusal(reason: &topology::journal::Refusal) -> Value {
	if *reason == topology::journal::Refusal::SendHeld {
		json!({"status":"refused","code":"send_held","reason":"send_held"})
	} else {
		json!({"status":"refused","code":"refused","reason":format!("{reason:?}")})
	}
}

pub(super) async fn participate(
	access: &mut Access,
	f: &Federation,
	run: &Run,
	op: &str,
	input: Value,
	key: &str,
) -> Result<Value> {
	let root = parent_thread(access, run.thread_id)
		.await?
		.ok_or(Error::Forbidden)?;
	let plan_root = parent_thread(access, root).await?;
	if let Some(plan_root) = plan_root {
		require_open_root(access, plan_root).await?;
	}
	require_open_root(access, root).await?;
	let fresh = RunInput::locked_run(&mut **access.tx, run.id).await?;
	if fresh.phase().is_terminal() || fresh.control != aidash_domain::RunControl::Active {
		return Err(Error::Conflict(
			"The Participant's Run no longer accepts work.".into(),
		));
	}
	let mut state = saved(access, root).await?.ok_or(Error::Forbidden)?;
	// Only a member of the Topology's live Subnode, in its Thread, may act.
	native::query(
		&Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("subnodes"))
			.and_where(Expr::col("id").eq(Expr::value(state.subnode.ok_or(Error::Forbidden)?.0)))
			.and_where(Expr::col("thread_id").eq(Expr::value(run.thread_id)))
			.and_where(Expr::col("state").eq("active"))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut **access.tx)
	.await?
	.ok_or(Error::Forbidden)?;
	let who = if let Some(id) = state
		.runtime
		.members
		.iter()
		.find(|(_, m)| {
			m.run == Some(run.id)
				&& m.task == run.task_id
				&& m.agent.id == run.agent_id
				&& m.agent.version == run.agent_version
		})
		.map(|(id, _)| id.clone())
	{
		id
	} else {
		work_queues::participant_for_task(&state.runtime, run.task_id).ok_or(Error::Forbidden)?
	};
	if op == "work_return"
		&& work_queues::participant_for_task(&state.runtime, run.task_id).is_some()
	{
		return Err(Error::Forbidden);
	}
	let file_exchange = input
		.get("files")
		.map(|_| file_exchange_id(run.id, key, &input));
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
	if op == "queue_enqueue" {
		let output =
			work_queues::enqueue(access, f, &mut state, run, root, &who, &input, &key).await?;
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
		return Err(Error::Invalid(
			"Name the result to confirm while work continues.".into(),
		));
	}
	if op == "work_return"
		&& let Some(question) = input.get("question").filter(|value| !value.is_null())
	{
		let target = question["task"]
			.as_str()
			.and_then(|id| Uuid::parse_str(id).ok())
			.ok_or_else(|| Error::Invalid("question.task must name the Node Task".into()))?;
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
			output["team_wait"] = json!(true);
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
		let plan_root = plan_root.ok_or(Error::Forbidden)?;
		let proposal = Uuid::new_v5(&run.id, format!("plan-proposal:{key}").as_bytes());
		let sender = run.executor_subject(f.config.deployment.as_str());
		let reviewer = state.runtime.conductor.ok_or(Error::Forbidden)?;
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
					}),
					key.clone(),
					Some(run.task_id),
					chrono::Utc::now(),
				)
				.await?;
			if let JournalChange::Refused(reason) = &event.change {
				review = send_refusal(reason);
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
			review["team_wait"] = json!(true);
			review["wait_seconds"] = json!(3600);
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
		_ if input.get("thread").is_some() => return Err(Error::Forbidden),
		_ => None,
	};
	let mut posts = BTreeMap::<Uuid, Vec<String>>::new();
	let mut return_threads = std::collections::BTreeSet::new();
	let mut returned_work = op == "work_return" && !continue_work;
	if returned_work {
		for (written, askers) in state.runtime.work.return_links(&who) {
			let id = *state.runtime.links.get(&written).ok_or(Error::Forbidden)?;
			return_threads.insert(id);
			posts.insert(id, askers.into_iter().collect());
		}
	}
	let mut pass_work = None;
	let mut ceiling_notices = Vec::new();
	let request_key = format!("team-request:{key}");
	let request =
		(op == "topology_request").then(|| Message::keyed_id(run.thread_id, &request_key));
	let route = match op {
		"ask" => Route::Asked {
			from: who.clone(),
			thread: written.into(),
			to: content(&input, "to")?.into(),
			text: text.into(),
		},
		"pass" => {
			let choice = input
				.get("loop")
				.map(|choice| {
					serde_json::from_value(choice.clone()).map_err(|_| {
						Error::Invalid("Choose loop: \"continue\" or \"break\".".into())
					})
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
					return Err(Error::Refused(
						"Write Work Queue outputs in the item's assigned directory.".into(),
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
		"work_return" if !state.runtime.work.unfinished(&who) => Route::NoteRead {
			participant: who.clone(),
			result: state
				.document
				.exit_points
				.contains(&who)
				.then(|| text.into()),
		},
		"work_return" => Route::Answered {
			from: who.clone(),
			node_task: None,
			text: text.into(),
		},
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
			message: request.ok_or(Error::Forbidden)?,
			reason: text.into(),
		},
		_ => return Err(Error::Forbidden),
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
			let notice = format!(
				"The ask from {who} to {to} on {written} would deadlock with outstanding work.",
				to = content(&input, "to")?
			);
			deliver_local(
				access,
				f,
				event.sequence,
				&mut state,
				Notice {
					recipient: None,
					messages: vec![notice.clone()],
				},
				&run.executor_subject(f.config.deployment.as_str()),
				NoticeOrigin::Run(run.id),
				format!(
					"{}deadlock:{key}",
					aidash_domain::run_input::TEAM_NOTICE_PREFIX
				),
			)
			.await?;
			output = json!({"status":"refused","code":"circular_wait","reason":notice});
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
		let pass = prior
			.pass(&state.document, &who, text, choice, max_rounds)
			.map_err(|reason| Error::Refused(reason.into()))?;
		for (thread, recipients) in pass.destinations {
			let id = *state.runtime.links.get(&thread).ok_or(Error::Forbidden)?;
			posts.insert(id, recipients.into_iter().collect());
		}
		if let Some(links) = pass.returned_links {
			returned_work = true;
			for (thread, askers) in links {
				let id = *state.runtime.links.get(&thread).ok_or(Error::Forbidden)?;
				return_threads.insert(id);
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
				.ok_or(Error::Forbidden)?;
			let notice = stop.message();
			let (message, _) = Message::append_caused(
				&mut **access.tx,
				thread,
				&run.executor_subject(f.config.deployment.as_str()),
				&notice,
				&format!("team-round-ceiling:{key}:{i}"),
				Some(run.id),
				state.cause(),
			)
			.await?;
			crate::store::Store::insert_output_in(
				&mut access.tx,
				run.id,
				thread,
				"message",
				message.id,
			)
			.await?;
			ceiling_notices.push(Notice {
				recipient: None,
				messages: vec![notice],
			});
		}
	}
	if let Some(expected) = request {
		let (message, _) = Message::append_caused(
			&mut **access.tx,
			run.thread_id,
			&run.metadata()
				.executor_subject(f.config.deployment.as_str()),
			text,
			&request_key,
			Some(run.id),
			state.cause(),
		)
		.await?;
		f.store
			.record_output_in(
				&mut access.tx,
				Some(run.id),
				run.thread_id,
				"message",
				message.id,
			)
			.await?;
		debug_assert_eq!(message.id, expected);
	}
	if let Some(link) = link {
		let recipients = if op == "ask" {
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
			.ok_or(Error::Forbidden)?;
		if !thread.writers.contains(&who) {
			if !return_threads.contains(id) {
				return Err(Error::Forbidden);
			}
			relay_threads.insert(*id);
		}
	}
	let task = crate::apps::workspaces::repositories::conducted::latest_root(access, root)
		.await?
		.ok_or(Error::Forbidden)?;
	let mut exchange = None;
	let mut archive = None;
	let mut confirmed = None;
	let mut dispatch = Vec::new();
	let named_result = input
		.get("result")
		.map(|result| {
			result
				.as_str()
				.filter(|name| !name.trim().is_empty())
				.ok_or_else(|| Error::Invalid("Name the confirmed result.".into()))
		})
		.transpose()?;
	let exit_return = op == "work_return" && state.document.exit_points.contains(&who);
	if named_result.is_some() && (!exit_return || plan_root.is_none()) {
		return Err(Error::Refused(
			"Only a planned Task's Exit Point can confirm a result.".into(),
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
			return Err(Error::Refused(
				"The file exchange requires a local recipient on a declared relationship.".into(),
			));
		}
		for (recipient, thread) in &recipients {
			// An exchange publishes attachments under the sending Run.
			if file_exchange.is_some() && relay_threads.contains(thread) {
				return Err(Error::Refused(
                    "Only a Thread writer can attach files to this reply. Return the answer without files.".into(),
                ));
			}
			let member = state
				.runtime
				.members
				.get(recipient)
				.filter(|member| member.run.is_some())
				.ok_or_else(|| {
					Error::Refused(format!("The file recipient {recipient} has no local Run."))
				})?;
			let receiver = goals::task(&mut **access.tx, member.task, false).await?;
			let chain =
				super::recipient_subjects(access, member.run.ok_or(Error::Forbidden)?).await?;
			let context = std::mem::replace(
				&mut access.context,
				json!({"thread_id":thread,"task_id":run.task_id}),
			);
			let can_publish = async {
				let link = access.thread(*thread).await?;
				access.require(&link, "message.create").await
			}
			.await;
			access.context = context;
			can_publish?;
			super::check_handoff_visibility(
				access,
				&run.metadata(),
				&member.agent,
				&receiver,
				chain,
				Some(*thread),
			)
			.await?;
		}
		access
			.require_thread(run.thread_id, "message.create")
			.await?;
		let sender = run.executor_subject(f.config.deployment.as_str());
		let publication_key = if file_exchange.is_some() {
			format!("team-file-source:{key}")
		} else {
			format!("team-result:{key}")
		};
		let (message, _) = Message::append_caused(
			&mut **access.tx,
			run.thread_id,
			&sender,
			text,
			&publication_key,
			Some(run.id),
			state.cause(),
		)
		.await?;
		crate::store::Store::insert_output_in(
			&mut access.tx,
			run.id,
			run.thread_id,
			"message",
			message.id,
		)
		.await?;
		if let Some(id) = file_exchange {
			let paths: Vec<String> = serde_json::from_value(input["files"].clone())?;
			let ids = paths
				.iter()
				.map(|path| Uuid::new_v5(&id, path.as_bytes()))
				.collect::<Vec<_>>();
			let files = ChannelAttachment::attach_exchange(
				&mut **access.tx,
				&message,
				id,
				&ids,
				&f.store.capacity,
			)
			.await?;
			let root_task = if let Some(plan_root) = plan_root {
				crate::apps::workspaces::repositories::conducted::latest_root(access, plan_root)
					.await?
					.ok_or(Error::Forbidden)?
					.id
			} else {
				task.id
			};
			crate::apps::drives::jobs::archive_exchange(
				access, run, root_task, id, &message, &files,
			)
			.await?;
			archive = Some(id);
			exchange = Some(FileExchange {
				conductor: to_conductor,
				recipients,
				files,
			});
		}
		if let (Some(name), Some(plan_root)) = (named_result, plan_root) {
			dispatch =
				super::plan::confirm_exit(access, f, plan_root, root, &who, name, &message).await?;
			let text = format!(
				"Exit Point {who} confirmed result {name}. Thread {} Message {}.",
				run.thread_id, message.id
			);
			if let Some(notice) = notices.iter_mut().find(|notice| notice.recipient.is_none()) {
				notice.messages.push(text);
			} else {
				if let Some(exchange) = &mut exchange {
					exchange.conductor = true;
				}
				notices.push(Notice {
					recipient: None,
					messages: vec![text],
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
					&& state.runtime.members.contains_key(&reader)
					&& !members.contains(&reader)
				{
					members.push(reader.clone());
					if !notices
						.iter()
						.any(|n| n.recipient.as_ref() == Some(&reader))
					{
						notices.push(Notice {
							recipient: Some(reader),
							messages: vec![format!("Board note from {who}: {text}")],
						});
					}
				}
			}
		}
	}
	for thread in posts.into_keys() {
		let post_key = format!("team-post:{key}:{thread}");
		if relay_threads.contains(&thread) {
			let answer = format!("Answer relayed from {who} (Run {}):\n\n{text}", run.id);
			Message::append_caused(
				&mut **access.tx,
				thread,
				"system",
				&answer,
				&post_key,
				None,
				state.cause(),
			)
			.await?;
			continue;
		}
		let (message, _) = Message::append_caused(
			&mut **access.tx,
			thread,
			&run.metadata()
				.executor_subject(f.config.deployment.as_str()),
			text,
			&post_key,
			Some(run.id),
			state.cause(),
		)
		.await?;
		crate::store::Store::insert_output_in(
			&mut access.tx,
			run.id,
			thread,
			"message",
			message.id,
		)
		.await?;
	}
	if op == "write_note" {
		notices.retain(|n| {
			n.recipient
				.as_ref()
				.is_none_or(|id| state.runtime.members.contains_key(id))
		});
	}
	if let Some(cycle) = state.runtime.work.wait_cycle() {
		notices.push(Notice {
			recipient: None,
			messages: vec![format!(
				"The current work waits in a cycle: {}.",
				cycle.join(" → ")
			)],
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
	let mut team_settled = false;
	if op == "work_return" || returned_work {
		state.runtime.last_change_at = Some(chrono::Utc::now());
		if returned_work && let Some(member) = state.runtime.members.get_mut(&who) {
			member.returned = true;
		}
		if returned_work && plan_root.is_some() && is_settled(&state) {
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
	// A request asks the Conductor to decide; the asking Participant must not
	// finish its task first, because that completion would wake the Conductor
	// ahead of the request's notice.
	let mut result = if team_settled {
		json!({"sent":true,"team_settled":true,"dispatch":dispatch})
	} else if !continue_work && matches!(op, "ask" | "pass" | "work_return" | "topology_request") {
		json!({"team_wait":true,"wait_seconds":3600,"dispatch":dispatch})
	} else {
		json!({"sent":true,"dispatch":dispatch})
	};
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
	if matches!(op, "ask" | "pass" | "work_return") {
		record_work(access, f, &state, run, &format!("{who}: {op}")).await?;
	}
	Ok(result)
}

/// Return a nested Thread's open parent.
pub(crate) async fn link_root(access: &mut Access, thread: Uuid) -> Result<Option<Uuid>> {
	let root: Option<Uuid> = native::query_scalar(
		&Query::select()
			.column(Alias::new("card_thread_id"))
			.from(Alias::new("threads"))
			.and_where(Expr::col("id").eq(Expr::value(thread)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **access.tx)
	.await?
	.flatten();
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
		.ok_or(Error::Forbidden)?;
	if resource.attributes["owner"] != access.identity.subject {
		access.require(&resource, "thread.read").await?;
		let writer=state.document.participants.iter().any(|seat|matches!(seat, Participant::Person{id,person,..} if person==&access.identity.subject && link.writers.contains(id)));
		if !writer {
			return Err(Error::Forbidden);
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
	let (event, mut notices) = state
		.append(
			&mut **access.tx,
			JournalChange::Routed(Route::PersonNote {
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
		let recipient = notice.recipient.as_ref().ok_or(Error::Forbidden)?;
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
		&Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("events"))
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
async fn admit_notice(
	access: &mut Access,
	f: &Federation,
	run: Uuid,
	message: &aidash_domain::Message,
	key: &str,
) -> Result<()> {
	let receiver = RunInput::locked_run(&mut **access.tx, run).await?;
	let limit = match f.run_message_limit(&receiver).await {
		// Applying a saved team and handing it work can admit the receiver
		// in this transaction, before other connections can read its Run.
		Err(Error::NotFound(_)) => {
			let tenant = aidash_domain::tenancy::TenantName::new(access.identity.tenant.clone())?;
			f.new_run_message_limit(&receiver, &tenant).await?
		}
		result => result?,
	};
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
	require_open_root(access, root).await?;
	let Some(mut state) = saved(access, root).await? else {
		return Ok(());
	};
	let Some((_, member)) = state
		.runtime
		.members
		.iter_mut()
		.find(|(_, m)| m.task == task)
	else {
		return Ok(());
	};
	if &member.agent != agent {
		return Err(Error::Forbidden);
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
			Err(Error::Forbidden)
		};
	}
	if state.runtime.stopped.is_some() {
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
		.ok_or(Error::Forbidden)?;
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
	Ok(())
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
	if !root_is_open(access, root).await? {
		return Ok(());
	}
	// The Home retains the returned result in Task history. Once a stop was
	// requested it does not release another seat or confirm a result.
	if super::plan::node_stops::requested(&mut **access.tx, child.id).await? {
		return Ok(());
	}

	let Some(mut state) = saved(access, root).await? else {
		return Ok(());
	};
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
	let (event, mut notices) = state
		.append(
			&mut **access.tx,
			JournalChange::Routed(Route::Answered {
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
				"Subnode transition refused: {reason:?}"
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
				.push(format!("Node result version is Message {version}."));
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
