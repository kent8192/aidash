//! Conductor-owned team state. A root lock covers document replacement,
//! routing, publication and admission to the receivers' input ledgers.
use super::*;
use crate::apps::execution::models::RunInput;
use crate::apps::execution::models::subnodes::SubnodeOperationReceipt;
use crate::apps::workspaces::models::Message;
use aidash_domain::{
	Task,
	role_prompts::{Participant as RoleSeat, Pinned as RolePrompt, Position},
	topology::team::{Notice, Work},
};
use reinhardt::query::LockType;

#[derive(Default, Serialize, Deserialize)]
pub(crate) struct Runtime {
	pub members: BTreeMap<String, Member>,
	#[serde(default)]
	pub node_tasks: BTreeMap<Uuid, String>,
	pub links: BTreeMap<String, Uuid>,
	pub(crate) work: Work,
	conductor: Option<Uuid>,
}

impl Saved {
	pub(super) fn is_team(&self) -> bool {
		!self.runtime.members.is_empty()
			|| (self.subnode.is_none() && self.runtime.conductor.is_some())
	}
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Member {
	pub task: Uuid,
	pub run: Option<Uuid>,
	#[serde(default)]
	pending: Vec<(Uuid, String)>,
	pub allowance: Allowance,
	pub(super) agent: EntityRef,
	#[serde(default)]
	model: Option<TaskModel>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	role_prompt: Option<RolePrompt>,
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

async fn persist(access: &mut Access, root: Uuid, state: &Saved) -> Result<()> {
	native::query(
		&Query::update()
			.table(Alias::new("threads"))
			.value(Alias::new("topology"), serde_json::to_value(state)?)
			.and_where(Expr::col("id").eq(Expr::value(root)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut **access.tx)
	.await?;
	Ok(())
}

async fn lock_open_root(access: &mut Access, root: Uuid) -> Result<bool> {
	Ok(native::query(
		&Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("threads"))
			.and_where(Expr::col("id").eq(Expr::value(root)))
			.and_where(Expr::col("deleted_at").is_null())
			.and_where(Expr::col("closed_at").is_null())
			.and_where(Expr::col("archived_at").is_null())
			.lock(LockType::NoKeyUpdate)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut **access.tx)
	.await?
	.is_some())
}

pub(super) async fn lock_root(access: &mut Access, root: Uuid) -> Result<()> {
	if !lock_open_root(access, root).await? {
		return Err(Error::Conflict("The Card is closed or unavailable.".into()));
	}
	Ok(())
}

async fn link(access: &mut Access, f: &Federation, run: &Run, name: &str) -> Result<Uuid> {
	let id = Uuid::new_v4();
	let tenant = access.identity.tenant.clone();
	let subject = access.identity.subject.clone();
	let scratch = crate::apps::workspaces::repositories::scratch::default_space_id(
		&mut **access.tx,
		&tenant,
		run.node.as_str(),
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
				card_thread_id: Some(run.thread_id),
			},
		)
		.await?;
	f.store
		.record_thread_tenant_in(&mut access.tx, id, &tenant, &subject)
		.await?;
	Ok(id)
}

async fn needs_restart(access: &mut Access, runtime: &Runtime) -> Result<bool> {
	if runtime.members.is_empty() {
		return Ok(false);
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
	Ok(terminal.is_some())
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
) -> Result<Value> {
	let previous = saved(access, run.thread_id).await?;

	if op == "work_handoff" {
		let mut state = previous.ok_or(Error::Forbidden)?;
		if state.runtime.conductor != Some(run.id) || needs_restart(access, &state.runtime).await? {
			return Err(Error::Refused("A team execution ended. Reapply the current document and revision before handing work over again.".into()));
		}
		let text = content(input, "instruction")?;
		let notices = state
			.runtime
			.work
			.handoff(&state.document, text)
			.map_err(refusal)?;
		let dispatch = deliver(access, f, &mut state, run, task, key, notices).await?;
		let result = json!({"team_wait":true,"dispatch":dispatch,"team_tasks":state.runtime.members.values().map(|m|m.task).collect::<Vec<_>>(),"wait_seconds":3600});
		persist(access, run.thread_id, &state).await?;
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
		draft: None,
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
	if let Some(state) = previous {
		runtime = state.runtime;
		runtime
			.work
			.check_replacement(&doc)
			.map_err(|reason| Error::Conflict(reason.into()))?;
		for seat in &state.document.participants {
			if let Participant::Node { id, node, .. } = seat
				&& runtime.work.unfinished(id)
				&& !doc.participants.iter().any(
					|p| matches!(p,Participant::Node{id:next,node:target,..} if next==id && target==node),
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
				&& ((serde_json::to_value(&state.document)? == serde_json::to_value(&doc)?
					&& needs_restart(management.access, &runtime).await?)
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
	let subjects = management.access.subjects.clone();
	let mut members = BTreeMap::new();
	let mut updates = Vec::new();
	let document = serde_json::to_string(&doc)?;
	for (id, t) in team {
		if let Some(mut m) = runtime.members.remove(&id).filter(|m| m.agent == t.agent) {
			m.allowance = t.allowance;
			updates.push(Notice {
				recipient: Some(id.clone()),
				messages: vec![format!(
					"The team changed to revision {}. Your role is {}. The current Topology is {document}.",
					revision + 1,
					t.role
				)],
			});
			members.insert(id, m);
			continue;
		}
		management.access.subjects = subjects.clone();
		let instruction = format!(
			"Your Participant id is {id}. {}\nUse ask for a declared question, pass to hand work on, and work_return to answer. Your Topology is {}.",
			t.role,
			serde_json::to_string(&doc)?
		);
		management.draft = t.draft;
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
			)
			.await?;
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
		if let Some(run) = receiver {
			park(management.access, f, run, role_prompt.clone()).await?;
		} else if management.draft.is_none() {
			return Err(Error::Forbidden);
		}
		members.insert(
			id,
			Member {
				task: child,
				run: receiver,
				pending: vec![],
				agent,
				model: t.model,
				allowance: t.allowance,
				role_prompt,
			},
		);
	}
	management.access.subjects = subjects;
	runtime.members = members;
	let mut links = BTreeMap::new();
	for written in &doc.threads {
		let thread = match runtime.links.remove(&written.id) {
			Some(id) => id,
			None => link(management.access, f, run, &written.id).await?,
		};
		links.insert(written.id.clone(), thread);
	}
	for id in runtime.links.values() {
		native::query(
			&Query::update()
				.table(Alias::new("threads"))
				.value(Alias::new("closed_at"), chrono::Utc::now())
				.and_where(Expr::col("id").eq(Expr::value(*id)))
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut **management.access.tx)
		.await?;
	}
	runtime.links = links;
	runtime.conductor = Some(run.id);
	let result = json!({"revision":revision+1,"violations":[]});
	let mut state = Saved {
		draft_member: None,
		document: doc,
		revision: revision + 1,
		subnode: subnode.map(|s| s.id),
		key: key.into(),
		runtime,
	};
	let sender = run
		.metadata()
		.executor_subject(f.config.deployment.as_str());
	for (i, notice) in updates.into_iter().enumerate() {
		deliver_local(
			management.access,
			f,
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
	persist(management.access, run.thread_id, &state).await?;
	f.store
		.event(
			&mut management.access.tx,
			Some(run.thread_id),
			"topology.updated",
			json!({"run_id":run.id, "links":state.runtime.links, "revision":state.revision,"reasons":reasons,"document":state.document,"runs":state.runtime.members.iter().map(|(id,m)|(id,m.run)).collect::<BTreeMap<_,_>>(),"request":input.get("request")}),
		)
		.await?;
	super::record_receipt(management.access, run, op, input, key, result).await
}

fn refusal(reason: &str) -> Error {
	Error::Refused(reason.into())
}
fn content<'a>(input: &'a Value, key: &str) -> Result<&'a str> {
	input[key]
		.as_str()
		.filter(|s| !s.trim().is_empty())
		.ok_or_else(|| Error::Invalid(format!("A nonempty {key} is required.")))
}

fn participant_position(doc: &Topology, id: &str) -> Position {
	Position::Participant(RoleSeat {
		entry: doc.entry_points.iter().any(|member| member == id),
		exit: doc.exit_points.iter().any(|member| member == id),
		moderator: doc.threads.iter().any(
			|thread| matches!(&thread.wake, Some(topology::Wake::Moderator(member)) if member == id),
		),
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
	deliver(access, f, state, run, task, key, vec![notice]).await?;
	persist(access, run.thread_id, state).await?;
	Ok(json!({"task_id":member_task,"wait_seconds":3600}))
}

async fn deliver(
	access: &mut Access,
	f: &Federation,
	state: &mut Saved,
	sender: &Run,
	root: &Task,
	key: &str,
	notices: Vec<Notice>,
) -> Result<Vec<Value>> {
	let mut dispatch = vec![];
	for (i, notice) in notices.into_iter().enumerate() {
		if let Some(who) = &notice.recipient
			&& let Some(Participant::Node { node, role, .. }) =
				state.document.participants.iter().find(|p| p.id() == who)
		{
			let target = aidash_domain::nodes::NodeAddress::parse(node)?;
			let request = format!("team-node:{}:{key}:{i}", sender.id);
			let (task, model) = nodes::handoff(
				access,
				f,
				sender,
				root,
				&target,
				&request,
				&notice.messages.join("\n\n"),
				role,
				who,
				state.revision,
			)
			.await?;
			state
				.runtime
				.work
				.bind_node(who, task.id)
				.map_err(refusal)?;
			state.runtime.node_tasks.insert(task.id, who.clone());
			dispatch.push(json!({"task_id":task.id,"node":target,"model":model}));
			continue;
		}
		deliver_local(
			access,
			f,
			state,
			notice,
			&sender
				.metadata()
				.executor_subject(f.config.deployment.as_str()),
			NoticeOrigin::Run(sender.id),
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

enum NoticeOrigin<'a> {
	Run(Uuid),
	Requester(&'a aidash_domain::Message),
	System,
}

async fn deliver_local(
	access: &mut Access,
	f: &Federation,
	state: &mut Saved,
	notice: Notice,
	sender: &str,
	origin: NoticeOrigin<'_>,
	key: String,
) -> Result<()> {
	let (id, source) = match &notice.recipient {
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
	let content = notice.messages.join("\n\n");

	let publisher = match origin {
		NoticeOrigin::Run(run) => Some(run),
		_ => None,
	};
	let (message, inserted) =
		Message::append_keyed(&mut **access.tx, source, sender, &content, &key, publisher).await?;
	if inserted && let NoticeOrigin::Requester(original) = origin {
		crate::apps::workspaces::models::ChannelAttachment::copy_message(
			&mut **access.tx,
			original,
			&message,
		)
		.await?;
	}
	if let Some(id) = id {
		admit_notice(access, f, id, &message, &key).await?;
	} else {
		let member = notice
			.recipient
			.and_then(|who| state.runtime.members.get_mut(&who))
			.ok_or(Error::Forbidden)?;
		member.pending.push((message.id, key));
	}
	if let Some(id) = publisher {
		crate::store::Store::insert_output_in(&mut access.tx, id, source, "message", message.id)
			.await?;
	}
	Ok(())
}

pub(super) async fn participate(
	access: &mut Access,
	f: &Federation,
	run: &Run,
	op: &str,
	input: Value,
	key: &str,
) -> Result<Value> {
	let root: Option<Uuid> = native::query_scalar(
		&Query::select()
			.column(Alias::new("card_thread_id"))
			.from(Alias::new("threads"))
			.and_where(Expr::col("id").eq(Expr::value(run.thread_id)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut **access.tx)
	.await?;
	let root = root.ok_or(Error::Forbidden)?;
	lock_root(access, root).await?;
	let mut state = saved(access, root).await?.ok_or(Error::Forbidden)?;
	let sub = native::query(
		&Query::select()
			.columns(["creator_run_id", "leader_agent_id", "leader_agent_version"].map(Alias::new))
			.from(Alias::new("subnodes"))
			.and_where(Expr::col("id").eq(Expr::value(state.subnode.ok_or(Error::Forbidden)?.0)))
			.and_where(Expr::col("thread_id").eq(Expr::value(run.thread_id)))
			.and_where(Expr::col("state").eq("active"))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut **access.tx)
	.await?
	.ok_or(Error::Forbidden)?;
	let who = if state.runtime.members.is_empty() {
		if op != "topology_request"
			|| sub.try_get::<Option<String>>("leader_agent_id")?.as_deref()
				!= Some(run.agent_id.as_str())
			|| sub
				.try_get::<Option<String>>("leader_agent_version")?
				.as_deref() != Some(run.agent_version.as_str())
		{
			return Err(Error::Forbidden);
		}
		state.runtime.conductor = Some(sub.try_get("creator_run_id")?);
		state
			.document
			.participants
			.iter()
			.find(|p| matches!(p, Participant::Agent { .. } | Participant::Draft { .. }))
			.ok_or(Error::Forbidden)?
			.id()
			.to_owned()
	} else {
		state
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
			.ok_or(Error::Forbidden)?
	};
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
	let text = content(
		&input,
		if op == "topology_request" {
			"reason"
		} else {
			"content"
		},
	)?;
	if op == "work_return"
		&& let Some(question) = input.get("question")
	{
		let mut output = nodes::reply(access, run, question, text).await?;
		output["team_wait"] = json!(true);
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
	let written = input["thread"].as_str().unwrap_or("");
	let link = match op {
		"ask" | "write_note" => Some(*state.runtime.links.get(written).ok_or(Error::Forbidden)?),
		_ if input.get("thread").is_some() => return Err(Error::Forbidden),
		_ => None,
	};
	let mut posts = BTreeMap::<Uuid, Vec<String>>::new();
	if op == "work_return" {
		for (written, askers) in state.runtime.work.return_links(&who) {
			let id = *state.runtime.links.get(&written).ok_or(Error::Forbidden)?;
			posts.insert(id, askers.into_iter().collect());
		}
	}
	if op == "pass" {
		for to in state.runtime.work.pass_targets(&state.document, &who) {
			let written = state
				.document
				.threads
				.iter()
				.find(|l| l.pass.iter().any(|[a, b]| a == &who && b == &to))
				.ok_or(Error::Forbidden)?;
			let id = *state
				.runtime
				.links
				.get(&written.id)
				.ok_or(Error::Forbidden)?;
			posts.entry(id).or_default().push(to);
		}
	}
	let request = if op == "topology_request" {
		let (message, _) = Message::append_keyed(
			&mut **access.tx,
			run.thread_id,
			&run.metadata()
				.executor_subject(f.config.deployment.as_str()),
			text,
			&format!("team-request:{key}"),
			Some(run.id),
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
		Some(message.id)
	} else {
		None
	};
	let mut notices = match op {
		"ask" => state
			.runtime
			.work
			.ask(&state.document, &who, written, content(&input, "to")?, text)
			.map_err(refusal)?,
		"pass" => state
			.runtime
			.work
			.pass(&state.document, &who, text)
			.map_err(refusal)?,
		"work_return" => state
			.runtime
			.work
			.answer(&state.document, &who, text)
			.map_err(refusal)?,
		"write_note" => {
			let thread = state
				.document
				.threads
				.iter()
				.find(|l| l.id == written)
				.ok_or(Error::Forbidden)?;
			let named: Vec<String> =
				serde_json::from_value(input.get("named").cloned().unwrap_or_else(|| json!([])))?;
			aidash_domain::topology::team::note_recipients(thread, &who, &named)
				.map_err(refusal)?
				.into_iter()
				.map(|id| Notice {
					recipient: Some(id),
					messages: vec![text.into()],
				})
				.collect()
		}
		"topology_request" => vec![Notice {
			recipient: None,
			messages: vec![format!(
				"Topology Request {} from {who}: {text}",
				request.ok_or(Error::Forbidden)?
			)],
		}],
		_ => return Err(Error::Forbidden),
	};
	if let Some(link) = link {
		let recipients = if op == "ask" {
			vec![content(&input, "to")?.into()]
		} else {
			notices.iter().filter_map(|n| n.recipient.clone()).collect()
		};
		posts.insert(link, recipients);
	}
	// Work has its own destination. Other board readers receive the post as
	// a note, without acquiring another copy or changing the return address.
	if matches!(op, "ask" | "work_return") {
		for (id, members) in &mut posts {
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
	for (thread, members) in posts {
		let (message, _) = Message::append_keyed(
			&mut **access.tx,
			thread,
			&run.metadata()
				.executor_subject(f.config.deployment.as_str()),
			text,
			&format!("team-post:{key}:{thread}"),
			Some(run.id),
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
		for member in members {
			let Some(receiver) = state.runtime.members.get(&member).and_then(|m| m.run) else {
				continue;
			};
			crate::apps::identity::models::AuthorizationRunRead::record_sources(
				&mut **access.tx,
				receiver,
				thread,
				&[("message".into(), message.id)],
			)
			.await?;
		}
	}
	if op == "write_note" {
		notices.retain(|n| {
			n.recipient
				.as_ref()
				.is_none_or(|id| state.runtime.members.contains_key(id))
		});
	}
	let task = crate::apps::workspaces::repositories::conducted::latest_root(access, root)
		.await?
		.ok_or(Error::Forbidden)?;
	let dispatch = deliver(access, f, &mut state, run, &task, &key, notices).await?;
	// A request asks the Conductor to decide; the asking Participant must not
	// finish its task first, because that completion would wake the Conductor
	// ahead of the request's notice.
	let result = if matches!(op, "ask" | "pass" | "work_return" | "topology_request") {
		json!({"team_wait":true,"wait_seconds":3600,"dispatch":dispatch})
	} else {
		json!({"sent":true})
	};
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
	persist(access, root, &state).await?;
	if matches!(op, "ask" | "pass" | "work_return") {
		record_work(access, f, &state, run, &format!("{who}: {op}")).await?;
	}
	Ok(result)
}

/// Lock a nested Thread's Card before its link, in the same order as replacement.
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
		lock_root(access, root).await?;
	}
	Ok(root)
}

pub(crate) async fn requester_note(
	access: &mut Access,
	f: &Federation,
	root: Uuid,
	message: &aidash_domain::Message,
) -> Result<bool> {
	let Some(mut state) = saved(access, root).await? else {
		return Ok(false);
	};
	let Some((name, _)) = state
		.runtime
		.links
		.iter()
		.find(|(_, id)| **id == message.thread_id)
	else {
		return Ok(false);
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
	let mentions: std::collections::BTreeSet<_> = message
		.content
		.split(|c: char| !c.is_alphanumeric() && !matches!(c, '@' | '-' | '_'))
		.filter_map(|word| word.strip_prefix('@'))
		.collect();
	let recipients = match &link.wake {
		None | Some(topology::Wake::All) => link.participants.clone(),
		Some(topology::Wake::Moderator(id)) => vec![id.clone()],
		Some(topology::Wake::Named) => link
			.participants
			.iter()
			.filter(|id| mentions.contains(id.as_str()))
			.cloned()
			.collect(),
	};
	for id in &recipients {
		if !state.runtime.members.contains_key(id) {
			continue;
		}
		deliver_local(
			access,
			f,
			&mut state,
			Notice {
				recipient: Some(id.clone()),
				messages: vec![message.content.clone()],
			},
			&message.sender,
			NoticeOrigin::Requester(message),
			format!("team-person:{}:{id}", message.id),
		)
		.await?;
		if let Some(receiver) = state.runtime.members.get(id).and_then(|m| m.run) {
			crate::apps::identity::models::AuthorizationRunRead::record_sources(
				&mut **access.tx,
				receiver,
				message.thread_id,
				&[("message".into(), message.id)],
			)
			.await?;
		}
	}
	persist(access, root, &state).await?;
	Ok(!recipients.is_empty())
}

pub(crate) async fn request_message(
	access: &mut Access,
	card: Uuid,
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
	if message.thread_id != card {
		let child: Option<Uuid> = native::query_scalar(
			&Query::select()
				.column(Alias::new("id"))
				.from(Alias::new("threads"))
				.and_where(Expr::col("id").eq(Expr::value(message.thread_id)))
				.and_where(Expr::col("card_thread_id").eq(Expr::value(card)))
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
	// The inherited lease normally reaches only the Card. Check this request
	// in its verified child Thread while retaining message and provenance checks.
	let context = access.context.clone();
	if message.thread_id != card {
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
	lock_root(access, root).await?;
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
	park(access, f, id, member.role_prompt.clone()).await?;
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
	persist(access, root, &state).await
}

/// A Node can only be asked or be an Exit Point. Its return wakes the asking
/// Participant or the Conductor in the same transaction that closes the grant's Task.
pub(crate) async fn returned(
	access: &mut Access,
	f: &Federation,
	child: &Task,
	owner: &str,
	text: &str,
) -> Result<()> {
	let Some(asking) = crate::apps::identity::repositories::remote_commands::humans::asking_run(
		&mut **access.tx,
		child.id,
	)
	.await?
	else {
		return Ok(());
	};
	let parent: Option<Uuid> = native::query_scalar(
		&Query::select()
			.column(Alias::new("card_thread_id"))
			.from(Alias::new("threads"))
			.and_where(Expr::col("id").eq(Expr::value(child.thread_id)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut **access.tx)
	.await?;
	let root = parent.unwrap_or(child.thread_id);
	if !lock_open_root(access, root).await? {
		return Ok(());
	}
	let Some(mut state) = saved(access, root).await? else {
		return Ok(());
	};
	let Some(seat) = state.runtime.node_tasks.get(&child.id).cloned() else {
		return Ok(());
	};
	let key = format!("node-result:{}", child.id);
	let signature = crate::registry::digest(&json!([child.id, owner, text]));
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
	let notices = state
		.runtime
		.work
		.answer_node(&state.document, &seat, child.id, text)
		.map_err(refusal)?;
	for (i, notice) in notices.into_iter().enumerate() {
		deliver_local(
			access,
			f,
			&mut state,
			notice,
			owner,
			NoticeOrigin::System,
			format!("team-notice:{key}:{i}"),
		)
		.await?;
	}

	SubnodeOperationReceipt::save(
		&mut **access.tx,
		&access.identity.tenant,
		asking,
		&key,
		&signature,
		json!({"returned":true}),
	)
	.await?;
	persist(access, root, &state).await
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
