//! Conductor tools execute under the requester's live lease. The Root Task row
//! serializes Goal edits, team revisions and the creation of Entry Point work.
#[path = "conductor/nodes.rs"]
mod nodes;
#[path = "conductor/participants.rs"]
pub(crate) mod participants;
#[path = "conductor/plan.rs"]
pub(crate) mod plan;

#[path = "conductor/teams.rs"]
pub(crate) mod teams;
use super::{Access, WorkerAuthority};
use crate::{
	Error, Result,
	apps::{
		identity::repositories::subnodes::{
			Creation, Management, binding_authority, usable_tool_bindings,
		},
		registry::repositories::bindings,
		workspaces::repositories::goals,
	},
	authorization::catalog,
	database::native,
	federation::Federation,
};
use aidash_application::{ports::subnodes::ManageScope, subnodes::Create};
use aidash_domain::{
	Run, TaskModel,
	registry::{AgentConfig, EntityRef},
	subnodes::{Allowance, SubnodeId},
	topology::{self, Participant, Rule, Topology, Violation},
};
use reinhardt::query::{
	Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use uuid::Uuid;

#[derive(Serialize, Deserialize)]
pub(crate) struct Saved {
	pub document: Topology,
	pub revision: i64,
	pub subnode: Option<SubnodeId>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	draft_member: Option<EntityRef>,
	key: String,
	#[serde(default)]
	pub runtime: teams::Runtime,
}

pub(crate) async fn saved(access: &mut Access, thread: Uuid) -> Result<Option<Saved>> {
	let value: Option<Value> = native::query_scalar(
		&Query::select()
			.column(Alias::new("topology"))
			.from(Alias::new("threads"))
			.and_where(Expr::col("id").eq(Expr::value(thread)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut **access.tx)
	.await?;
	Ok(value.map(serde_json::from_value).transpose()?)
}

fn reference(text: &str) -> Option<EntityRef> {
	let (id, version) = text.rsplit_once('@')?;
	(!id.is_empty() && !version.is_empty()).then(|| EntityRef {
		id: id.into(),
		version: version.into(),
	})
}

struct Team {
	agent: EntityRef,
	model: Option<TaskModel>,
	allowance: Allowance,
	role: String,
	draft: Option<participants::DraftSeat>,
}

pub(crate) async fn require_handoff_reads(
	access: &mut Access,
	source: &aidash_domain::RunMetadata,
	receiver: &EntityRef,
	node: &str,
	task: &aidash_domain::Task,
) -> Result<()> {
	let subject = aidash_domain::agent_subject(node, &receiver.id, &receiver.version);
	let mut chain = access.subjects.clone();
	if chain.last() != Some(&subject) {
		chain.push(subject);
	}
	check_handoff_visibility(access, source, receiver, task, chain, None).await
}

/// Check the receiving Run's admitted chain rather than passing the sender's
/// Agent authority through a Participant handoff.
pub(super) async fn recipient_subjects(access: &mut Access, run: Uuid) -> Result<Vec<String>> {
	let row = native::query(
		&Query::select()
			.columns(["root_subject", "credential_id", "subject_chain"].map(Alias::new))
			.from(Alias::new("authorization_execution"))
			.and_where(Expr::col("run_id").eq(Expr::value(run)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut **access.tx)
	.await?
	.ok_or(Error::Forbidden)?;
	let owner: String = row.try_get("root_subject")?;
	let credential: Uuid = row.try_get("credential_id")?;
	if owner != access.identity.subject || credential != access.identity.credential_id {
		return Err(Error::Forbidden);
	}
	Ok(row.try_get("subject_chain")?)
}

async fn check_handoff_visibility(
	access: &mut Access,
	source: &aidash_domain::RunMetadata,
	receiver: &EntityRef,
	task: &aidash_domain::Task,
	chain: Vec<String>,
	link: Option<Uuid>,
) -> Result<()> {
	use aidash_application::authorization::visibility::provenance::ReadBlock;

	let identity = access.identity.clone();
	let mut view = access.publisher_view(identity, chain).await?;
	// This read-only proof checks the sender's recorded sources under the
	// recipient's chain. The sender's Thread is part of that walk only.
	let mut threads = teams::delivery_proof_threads(&mut view, source.thread_id).await?;
	threads.extend(link);
	view.context = json!({
		"thread_id":task.thread_id, "task_id":task.id, "subnode_read_threads":threads
	});
	let mark = view.call_mark();
	let source_thread = view.thread(source.thread_id).await?;
	if let Some(link) = link {
		let thread = view.thread(link).await?;
		if !view.decide(&thread, "thread.read").await? {
			return Err(Error::Refused(format!(
				"Cannot hand work to {}@{}: the recipient cannot read the exchange Thread.",
				receiver.id, receiver.version
			)));
		}
	}
	let visible = if view.decide(&source_thread, "thread.read").await? {
		match view.run_reads_visible(source.id).await {
			Err(Error::Forbidden) => false,
			other => other?,
		}
	} else {
		false
	};
	if visible {
		return Ok(());
	}
	if let unavailable @ Error::NodeUnreachable { .. } = view.named_since(mark, Error::Forbidden) {
		return Err(unavailable);
	}
	let dependency = match view.read_block.as_ref() {
		Some(ReadBlock::Definition(reference)) => format!(
			"the Registry definition {}@{}",
			reference.id, reference.version
		),
		Some(ReadBlock::Source { kind, .. }) => format!("a recorded {kind}"),
		Some(ReadBlock::RemoteRead) => "a federated read dependency".into(),
		Some(ReadBlock::SemanticRead) => "a semantic read dependency".into(),
		None => "a recorded read dependency".into(),
	};
	Err(Error::Refused(format!(
		"Cannot hand work to {}@{}: the recipient cannot read {dependency}.",
		receiver.id, receiver.version
	)))
}

pub(crate) const SUPPORTED: topology::Support<'static> = topology::STAGE_THREE;

async fn check(
	access: &mut Access,
	store: &crate::store::Store,
	doc: &Topology,
	live: participants::Live<'_>,
	previous: Option<&Saved>,
) -> Result<(Vec<Violation>, BTreeMap<String, Team>)> {
	let mut violations = topology::validate(doc, &SUPPORTED);
	let mut team = BTreeMap::new();
	for (i, p) in doc.participants.iter().enumerate() {
		let template = participants::check(access, live, p, i, &mut violations).await?;
		for (field, values) in [("tools", p.tools()), ("secrets", p.secrets())] {
			if !values.is_empty() {
				violations.push(Violation::new(
					Rule::Authority,
					"participant_capability_declaration",
					format!("/participants/{i}/{field}"),
					"The Agent's bindings and the requester's authority determine capabilities.",
				));
			}
		}
		let (agent_ref, model, role, draft) = match p {
			Participant::Agent {
				agent, model, role, ..
			} => (reference(agent), model, role, None),
			Participant::Draft {
				id,
				draft,
				model,
				role,
				..
			} => {
				let Some(entry) = &template else { continue };
				let unchanged = previous.filter(|s| {
					s.document.participants.iter().any(|old| {
						let Participant::Draft {
							id: old_id,
							draft: previous,
							model: old_model,
							..
						} = old
						else {
							return false;
						};
						old_id == id
							&& previous.policy == draft.policy
							&& previous.instructions == draft.instructions
							&& old_model == model
					})
				});
				let member = unchanged
					.and_then(|s| {
						s.runtime
							.members
							.get(id)
							.map(|m| &m.agent)
							.or(s.draft_member.as_ref())
					})
					.filter(|m| m.version == entry.version)
					.cloned()
					.unwrap_or_else(|| EntityRef {
						id: format!("generated-{}", Uuid::new_v4().simple()),
						version: entry.version.clone(),
					});
				let selected = participants::DraftSeat {
					policy: draft.policy.clone(),
					definition: aidash_domain::generation::policy::Draft {
						name: None,
						instructions: draft.instructions.clone(),
						model: model.as_deref().and_then(reference),
						components: vec![],
					},
				};
				(Some(member), model, role, Some(selected))
			}
			_ => continue,
		};
		let base = format!("/participants/{i}");
		let mut issue = |rule, code, field: &str, msg: &str| {
			violations.push(Violation::new(rule, code, format!("{base}/{field}"), msg))
		};
		let entry = if template.is_some() {
			template
		} else if let Some(agent) = &agent_ref {
			match catalog::entry(access, agent, "agent.execute").await {
				Ok(entry)
					if entry.kind == "agent" && entry.id != aidash_domain::tool::conductor::ID =>
				{
					Some(entry)
				}
				Ok(_)
				| Err(
					Error::NotFound(_)
					| Error::Forbidden
					| Error::AuthorityRefused(_)
					| Error::Refused(_),
				) => None,
				Err(e) => return Err(e),
			}
		} else {
			None
		};
		if entry.is_none() {
			issue(
				Rule::NamedEntities,
				"agent_unavailable",
				"agent",
				"Choose an approved Agent version on this Node.",
			);
		}
		let pinned = entry
			.as_ref()
			.and_then(|e| e.config.get("model"))
			.filter(|v| !v.is_null());
		if pinned.is_some() && model.is_some() && draft.is_none() {
			issue(
				Rule::Models,
				"agent_model_already_set",
				"model",
				"Omit the model because the Agent version already specifies it.",
			);
		}
		let selection = model.as_deref().and_then(reference).map(|model| TaskModel {
			model,
			reasoning_effort: None,
		});
		if selection.is_none() && (model.is_some() || pinned.is_none()) {
			issue(
				Rule::Models,
				"model_required",
				"model",
				"Name an approved model as id@version.",
			);
		}
		let actual_model: Option<EntityRef> = match pinned {
			Some(pinned) => Some(serde_json::from_value(pinned.clone())?),
			None => selection.as_ref().map(|selection| selection.model.clone()),
		};
		if let Some(reference) = actual_model {
			match catalog::entry(access, &reference, "registry.read").await {
				Ok(model) if model.kind == "model" => {}
				Ok(_)
				| Err(
					Error::NotFound(_)
					| Error::Forbidden
					| Error::AuthorityRefused(_)
					| Error::Refused(_),
				) => {
					issue(
						Rule::Models,
						"model_unavailable",
						"model",
						"The model must be approved on this Node.",
					);
				}
				Err(error) => return Err(error),
			}
		}
		if let (Some(agent), Some(selection)) = (&entry, &selection) {
			let subjects = access.subjects.clone();
			if let Err(e) =
				bindings::check_task_model(store, false, access, agent, Some(selection), &subjects)
					.await
			{
				match e {
					Error::TaskModel(_)
					| Error::Forbidden
					| Error::Refused(_)
					| Error::NotFound(_)
					| Error::AuthorityRefused(_) => issue(
						Rule::Models,
						"model_unavailable",
						"model",
						"Choose an approved, usable model.",
					),
					e => return Err(e),
				}
			}
		}
		let mut allowed = Allowance::default();
		if let Some(entry) = entry {
			let deployment = access.node_id.clone();
			let configured = store.provider_credentials.is_some();
			let snapshot = if draft.is_some() {
				match bindings::preview(access.tx.as_mut(), &deployment, &entry, configured).await {
					Ok(snapshot) => snapshot,
					// A Draft may name a model the policy does not allow. The
					// model check above reports it; do not turn the whole check
					// into a failure that hides the violations already found.
					Err(aidash_application::Error::NotFound(_)) => {
						issue(
							Rule::Models,
							"model_unavailable",
							"model",
							"The model must be approved on this Node.",
						);
						continue;
					}
					Err(error) => return Err(error.into()),
				}
			} else {
				bindings::snapshot_mode(
					&mut access.tx,
					&deployment,
					&entry,
					false,
					false,
					configured,
					None,
				)
				.await?
			};
			let config = AgentConfig::from_snapshot(&snapshot)?;
			if !snapshot.agent_plugins.is_empty() {
				issue(
					Rule::Authority,
					"unbounded_member",
					"agent",
					"Choose an Agent whose bindings can be limited by a Subnode.",
				);
			}
			let usable = usable_tool_bindings(access, &snapshot, &config).await?;
			allowed = binding_authority(&usable, &config)?;
		}
		allowed
			.tools
			.retain(|tool| !aidash_domain::topology::team::prohibited_tool(tool));
		let mut secrets = std::collections::BTreeSet::new();
		for secret in allowed.secrets {
			let resource = access.resource("secret", &secret, json!({"name":secret}));
			if access.decide(&resource, "secret.use").await? {
				secrets.insert(secret);
			}
		}
		allowed.secrets = secrets;
		if let Some(agent) = agent_ref {
			team.insert(
				p.id().to_owned(),
				Team {
					agent,
					model: selection,
					allowance: allowed,
					role: role.clone(),
					draft,
				},
			);
		}
	}
	Ok((violations, team))
}

/// Build the fixed one-Agent team from the caller's currently usable bindings.
pub(crate) async fn agent_document(
	access: &mut Access,
	_f: &Federation,
	agent: &EntityRef,
	selection: Option<&TaskModel>,
	reason: &str,
) -> Result<Topology> {
	let entry = catalog::entry(access, agent, "agent.execute").await?;
	if entry.kind != "agent" {
		return Err(Error::Invalid("Expected an Agent.".into()));
	}
	let model = selection
		.filter(|_| entry.config.get("model").is_none_or(Value::is_null))
		.map(|s| format!("{}@{}", s.model.id, s.model.version));
	Ok(serde_json::from_value(json!({
		"participants":[{"id":"worker","agent":format!("{}@{}",agent.id,agent.version),"role":reason,
			"model":model,"why":reason}],
		"shape":{"one":"worker","why":reason},"threads":[],
		"entry_points":["worker"],"exit_points":["worker"],"why_entry_exit":reason
	}))?)
}

pub(crate) async fn approved_document(
	access: &mut Access,
	reference: &EntityRef,
) -> Result<Topology> {
	let entry = catalog::entry(access, reference, "registry.read").await?;
	if entry.kind != "topology" {
		return Err(Error::Invalid("Choose a saved Topology version.".into()));
	}
	Ok(serde_json::from_value(entry.config)?)
}

pub(crate) const FIXED_CONFIGURATOR: &str = "tenant_configurator";

pub(crate) async fn install_configurator(
	access: &mut Access,
	f: &Federation,
	task: &aidash_domain::Task,
) -> Result<()> {
	use aidash_application::registry::system::configurator::{ID, VERSION};
	let agent = EntityRef {
		id: ID.into(),
		version: VERSION.into(),
	};
	let doc = agent_document(
		access,
		f,
		&agent,
		task.task_model.as_ref(),
		"The Tenant Configurator carries out the administrator's settings request.",
	)
	.await?;
	let run =
		crate::apps::execution::capabilities::services::endpoints::run_of_task(access, task.id)
			.await?;
	let applied = team_operation(
		access,
		f,
		&run,
		task,
		TeamCall::Tool("topology_apply"),
		json!({"document":serde_json::to_string(&doc)?}),
		FIXED_CONFIGURATOR,
	)
	.await?;
	if applied.get("revision").is_none() {
		return Err(Error::Refused(applied.to_string()));
	}
	set_participant_mode(
		access,
		run.thread_id,
		aidash_domain::approval_rules::ApprovalMode::Bypass,
	)
	.await?;
	native::query(
		&Query::update()
			.table(Alias::new("threads"))
			.value(Alias::new("saved_topology"), json!(FIXED_CONFIGURATOR))
			.and_where(Expr::col("id").eq(Expr::value(run.thread_id)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut **access.tx)
	.await?;
	Ok(())
}

pub(crate) async fn set_participant_mode(
	access: &mut Access,
	root: Uuid,
	mode: aidash_domain::approval_rules::ApprovalMode,
) -> Result<()> {
	use crate::apps::identity::repositories::approval_preferences;
	let state = saved(access, root).await?.ok_or(Error::Forbidden)?;
	let mut threads = std::collections::BTreeSet::new();
	if state.runtime.members.is_empty() {
		if let Some(subnode) = state.subnode {
			let thread: Uuid = native::query_scalar(
				&Query::select()
					.column(Alias::new("thread_id"))
					.from(Alias::new("subnodes"))
					.and_where(Expr::col("id").eq(Expr::value(subnode.0)))
					.to_string(PostgresQueryBuilder),
			)
			.scalar_one(&mut **access.tx)
			.await?;
			threads.insert(thread);
		} else {
			threads.insert(root);
		}
	} else {
		for member in state.runtime.members.values() {
			let task = goals::task(&mut **access.tx, member.task, false).await?;
			threads.insert(task.thread_id);
		}
	}

	let identity = &access.identity;
	approval_preferences::lock_owner(&mut *access.tx, &identity.tenant, &identity.subject).await?;
	for thread in threads {
		approval_preferences::set_thread_mode(
			&mut *access.tx,
			&identity.tenant,
			&identity.subject,
			thread,
			Some(mode),
		)
		.await?;
	}
	Ok(())
}

pub(crate) async fn validated_document(
	access: &mut Access,
	store: &crate::store::Store,
	reference: &EntityRef,
) -> Result<Topology> {
	let doc = approved_document(access, reference).await?;
	let (errors, _) = check(access, store, &doc, None, None).await?;
	if errors.is_empty() {
		Ok(doc)
	} else {
		Err(Error::Invalid(json!(errors).to_string()))
	}
}

pub(crate) async fn pin(
	access: &mut Access,
	f: &Federation,
	thread: Uuid,
	reference: &EntityRef,
) -> Result<Topology> {
	let doc = validated_document(access, &f.store, reference).await?;
	native::query(
		&Query::update()
			.table(Alias::new("threads"))
			.value(
				Alias::new("saved_topology"),
				serde_json::to_value(reference)?,
			)
			.and_where(Expr::col("id").eq(Expr::value(thread)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut **access.tx)
	.await?;
	Ok(doc)
}

impl WorkerAuthority {
	pub(crate) async fn receiving_card(&self, admission: Uuid) -> Result<aidash_domain::Task> {
		let mut access = self.access.write().await;
		Self::visible_receiving_root(&mut access, admission).await
	}

	async fn visible_receiving_root(
		access: &mut Access,
		admission: Uuid,
	) -> Result<aidash_domain::Task> {
		let root =
			crate::apps::workspaces::repositories::conducted::received_root(access, admission)
				.await?
				.ok_or(Error::Forbidden)?;
		access.require_thread(root.thread_id, "thread.read").await?;
		Ok(root)
	}

	pub(crate) async fn complete_receiving_card(
		&self,
		f: &Federation,
		run: &aidash_domain::RunMetadata,
		key: &str,
		completion: &aidash_domain::deliverable::Completion,
		abandon: &[Uuid],
	) -> Result<()> {
		let mut access = self.access.write().await;
		let root = Self::visible_receiving_root(&mut access, run.id).await?;
		// Same-Deployment peers share Message IDs, but each Thread owns its
		// own Completion Message.
		let mut private = completion.clone();
		private.message_id = Uuid::new_v5(&root.id, completion.message_id.as_bytes());
		let owner = run.executor_subject(f.config.deployment.as_str());
		let tx = access.tx.try_native_mut()?;
		// Closing the Card upgrades its Thread lock. Use the connection that
		// already holds the authorization lock and roll back on a conflict.
		let savepoint = "receiving_card_completion";
		tx.savepoint(savepoint).await?;
		let result = f
			.store
			.complete_in(
				tx,
				root.id,
				&owner,
				key,
				&private,
				crate::store::Publication::by(run.id, false),
				None,
				abandon,
			)
			.await;
		if result.is_err() {
			tx.rollback_to_savepoint(savepoint).await?;
		}
		tx.release_savepoint(savepoint).await?;
		result?;
		// Make the receiver's result durable before the Home callback. A
		// retry uses the same completion key and returns the existing row.
		access.suspend().await?;
		let (fresh, _) = crate::authorization::peer::admission::worker_lease(f, run)
			.await
			.map_err(super::authority_gone_after_effect)?
			.ok_or(Error::Forbidden)?;
		*access = fresh;
		Ok(())
	}

	pub(crate) async fn handoff_answer(
		&self,
		run: &aidash_domain::RunMetadata,
		id: Uuid,
	) -> Result<Option<String>> {
		if run.agent_id != aidash_domain::tool::conductor::ID {
			return Err(Error::Forbidden);
		}
		let mut access = self.access.write().await;
		let task = goals::task(&mut **access.tx, id, false).await?;
		let origin: Option<Uuid> = native::query_scalar(
			&Query::select()
				.column(Alias::new("source_run_id"))
				.from(Alias::new("authorization_task_origins"))
				.and_where(Expr::col("task_id").eq(Expr::value(id)))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(&mut **access.tx)
		.await?;
		if origin != Some(run.id) || !access.task_visible(&task).await? {
			return Ok(None);
		}
		crate::apps::workspaces::repositories::topology::visible_return(&mut access, &task).await
	}
	pub(crate) async fn conduct(
		&self,
		f: &Federation,
		run: &Run,
		op: &str,
		input: Value,
		key: &str,
	) -> Result<Value> {
		let participant = aidash_domain::topology::team::TOOLS.contains(&op)
			&& run.is_local(f.config.deployment.as_str());

		if !participant
			&& (run.agent_id != aidash_domain::tool::conductor::ID
				|| !aidash_domain::tool::conductor::supports_version(&run.agent_version))
		{
			return Err(Error::Forbidden);
		}
		if participant && let Some(paths) = input.get("files") {
			if !matches!(op, "ask" | "pass" | "work_return" | "write_note")
				|| input
					.get("question")
					.is_some_and(|question| !question.is_null())
			{
				return Err(Error::Invalid(
					"Files can only be attached to local team work.".into(),
				));
			}
			let paths: Vec<String> = serde_json::from_value(paths.clone())?;
			if paths.is_empty()
				|| paths
					.iter()
					.collect::<std::collections::BTreeSet<_>>()
					.len() != paths.len()
			{
				return Err(Error::Invalid(
					"Choose one or more distinct file paths.".into(),
				));
			}
			self.completion_attachments_for(
				&f.store,
				run,
				None,
				teams::file_exchange_id(run.id, key, &input),
				&paths,
			)
			.await?;
		}
		let mut lease = self.access.write().await;
		lease.set_node(run.node.clone());
		// As for task_assign, pin the requester-visible Catalog before the
		// nested tool transaction inherits its lock and admission set.
		catalog::list_in(&mut lease, &Default::default()).await?;
		let mut access = Access::under_lease(&lease).await?;
		let received;
		let local = if run.is_local(f.config.deployment.as_str()) {
			run
		} else {
			if !aidash_domain::tool::conductor::TEAM_TOOLS.contains(&op) {
				return Err(Error::Forbidden);
			}
			let root = crate::apps::workspaces::repositories::conducted::received_root(
				&mut access,
				run.id,
			)
			.await?
			.ok_or(Error::Forbidden)?;
			received = {
				let mut copy = run.clone();
				copy.task_id = root.id;
				copy.thread_id = root.thread_id;
				copy
			};
			&received
		};
		let result = if participant {
			teams::participate(&mut access, f, local, op, input, key).await
		} else {
			invoke(&mut access, f, local, op, input, key).await
		};
		let mut output = access.finish(result).await?;
		let dispatches: Vec<Value> = serde_json::from_value(
			output
				.as_object_mut()
				.and_then(|o| o.remove("dispatch"))
				.unwrap_or_else(|| json!([])),
		)?;
		let mut failed_dispatches = Vec::new();
		for dispatch in dispatches {
			let node = dispatch["node"].as_str().ok_or(Error::Forbidden)?;
			let model = serde_json::from_value(dispatch["model"].clone())?;
			let child = serde_json::from_value(dispatch["task_id"].clone())?;
			if run.is_local(f.config.deployment.as_str()) {
				drop(lease);
				let delegated = self
					.delegate_selected(f, run, child, node, &nodes::executor(), Some(&model))
					.await;
				match delegated {
					Err(
						error @ (Error::NodeUnreachable { .. } | Error::RemoteExecutionRefused(_)),
					) if op == "task_plan_apply" => {
						let unknown = matches!(
							&error,
							Error::NodeUnreachable {
								after_effect: true,
								..
							}
						);
						failed_dispatches.push(json!({
							"task_id":child,"node":node,"message":error.to_string(),"effects_unknown":unknown
						}));
					}
					other => {
						other?;
					}
				}
				lease = self.access.write().await;
			} else {
				let repository = crate::apps::identity::repositories::home_execution::Repository {
					runtime: f.clone(),
					actor: Some(crate::authorization::identity::Actor::Subject(
						lease.identity.clone(),
					)),
					worker: None,
					chain: Some(lease.subjects.clone()),
				};
				lease.suspend().await?;
				let result = aidash_application::authorization::home::delegate_with_model(
					&repository,
					child,
					node,
					&nodes::executor(),
					true,
					Some(&model),
				)
				.await;
				let (fresh, _) =
					crate::authorization::peer::admission::worker_lease(f, &run.metadata())
						.await
						.map_err(super::authority_gone_after_effect)?
						.ok_or(Error::Forbidden)?;
				*lease = fresh;
				result?;
			}
		}
		if !failed_dispatches.is_empty() {
			output["dispatch_failures"] = json!(failed_dispatches);
			output["team_wait"] = json!(false);
			if let Some(output) = output.as_object_mut() {
				output.remove("wait_seconds");
			}
		}
		Ok(output)
	}
}

async fn prior_has_pending_draft(
	manager: &mut Management<'_>,
	old: &aidash_domain::subnodes::Subnode,
	state: Option<&Saved>,
) -> Result<bool> {
	if state.is_none_or(|s| s.draft_member.is_none()) {
		return Ok(false);
	}
	native::query_scalar(
		&Query::select()
			.expr(Expr::exists(
				Query::select()
					.expr(Expr::value(1))
					.from(Alias::new("generation_requests"))
					.and_where(Expr::col("thread_id").eq(Expr::value(old.thread_id)))
					.and_where(Expr::col("status").is_in(["QUEUED", "PENDING_APPROVAL", "ACTIVE"]))
					.to_owned(),
			))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut **manager.access.tx)
	.await
}

async fn invoke(
	access: &mut Access,
	f: &Federation,
	run: &Run,
	op: &str,
	input: Value,
	key: &str,
) -> Result<Value> {
	let thread = access.thread(run.thread_id).await?;
	if thread.attributes["conducted"] != true
		|| thread.attributes["owner"] != access.identity.subject
		|| (run.is_local(f.config.deployment.as_str())
			&& !access
				.subjects
				.iter()
				.any(|subject| subject == &access.identity.subject))
	{
		return Err(Error::Forbidden);
	}
	access.require(&thread, "thread.read").await?;
	let read_only = matches!(op, "topology_check" | "task_plan_read");
	if !read_only {
		teams::lock_root(access, run.thread_id).await?;
	}
	let task = goals::task(&mut **access.tx, run.task_id, !read_only).await?;
	if task.thread_id != run.thread_id
		|| task.parent_id.is_some()
		|| task.status != aidash_domain::TaskStatus::Running
	{
		return Err(Error::Forbidden);
	}
	if op == "topology_check" && input["task_plan"] == true {
		return check_task_plan(access, f, run, input["document"].as_str().unwrap_or("")).await;
	}
	if op == "topology_search" {
		let query = input["query"]
			.as_str()
			.ok_or_else(|| Error::Invalid("A search query is required.".into()))?;
		let search = aidash_domain::registry::Search {
			kind: Some("topology".into()),
			query: Some(query.into()),
			..Default::default()
		};
		let entries = catalog::list_in(access, &search).await?;
		let total = entries.len();
		let results = entries
			.into_iter()
			.take(20)
			.map(|entry| {
				json!({
					"id":entry.id, "version":entry.version, "name":entry.name, "description":entry.description,
					"why_entry_exit":entry.config["why_entry_exit"]
				})
			})
			.collect::<Vec<_>>();
		return Ok(json!({"topologies":results,"total":total}));
	}
	let mut selected: Option<Value> = native::query_scalar(
		&Query::select()
			.column(Alias::new("saved_topology"))
			.from(Alias::new("threads"))
			.and_where(Expr::col("id").eq(Expr::value(run.thread_id)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut **access.tx)
	.await?;
	if selected.as_ref().and_then(Value::as_str) == Some(FIXED_CONFIGURATOR)
		&& op == "topology_apply"
	{
		return Err(Error::Refused(
			"The Tenant Configurator has a fixed Topology.".into(),
		));
	}
	if op == "goal_propose" {
		let goal = input["goal"]
			.as_str()
			.ok_or_else(|| Error::Invalid("A Goal is required".into()))?;
		if let Some(choice) = input.get("saved_topology").filter(|value| !value.is_null()) {
			if let Some(existing) = &selected {
				if existing != choice {
					return Err(Error::Refused(
						"The requester already chose this Thread's Topology.".into(),
					));
				}
			} else {
				let reference: EntityRef = serde_json::from_value(choice.clone())?;
				pin(access, f, run.thread_id, &reference).await?;
				selected = Some(serde_json::to_value(reference)?);
			}
		}
		let (detail, _) = goals::change(
			&mut **access.tx,
			&task,
			&access.identity.subject,
			goals::Change {
				goal: Some(goal.into()),
				expected_revision: task.revision,
				resume: false,
			},
		)
		.await?;
		if let Some(reference) = selected {
			let mut output = if reference.as_str() == Some(FIXED_CONFIGURATOR) {
				handoff_goal(access, f, run, &task, goal, key, task.task_model.as_ref()).await?
			} else {
				let document =
					approved_document(access, &serde_json::from_value(reference)?).await?;
				let task = goals::task(&mut **access.tx, task.id, false).await?;
				handoff_document(access, f, run, &task, &document, Handoff::Work(goal), key).await?
			};
			output["goal"] = json!(detail.goal);
			return Ok(output);
		}
		return Ok(json!({"goal":detail.goal}));
	}
	if op != "topology_check" && task.goal.is_none() {
		return Err(Error::Refused(
			"Agree the Goal with the requester first.".into(),
		));
	}

	if matches!(op, "task_plan_apply" | "task_plan_observe") && selected.is_some() {
		return Err(Error::Refused(
			"This Task uses a Topology chosen by the requester.".into(),
		));
	}
	match op {
		"task_plan_apply" => return plan::apply(access, f, run, input, key).await,
		"task_plan_read" => return plan::view(access, run.thread_id).await,
		"task_plan_confirm" => return plan::confirm(access, run, input).await,
		"task_plan_reject" => return plan::reject(access, run, input).await,
		"task_plan_observe" => return plan::observe(access, run, input, key).await,
		_ => {}
	}

	team_operation(access, f, run, &task, TeamCall::Tool(op), input, key).await
}

async fn check_task_plan(
	access: &mut Access,
	f: &Federation,
	run: &Run,
	document: &str,
) -> Result<Value> {
	let plan = match topology::task_plan::decode(document) {
		Ok(plan) => plan,
		Err(violation) => return Ok(json!({"violations":[violation]})),
	};
	let mut violations = topology::task_plan::validate(&plan);
	for (index, task) in plan.tasks.iter().enumerate() {
		if let Some(topology) = &task.topology {
			let (errors, _) = check(access, &f.store, topology, Some((f, run)), None).await?;
			violations.extend(errors.into_iter().map(|mut violation| {
				violation.path = format!("/tasks/{index}/topology{}", violation.path);
				violation
			}));
		}
	}
	Ok(json!({"violations":violations}))
}

pub(crate) enum Handoff<'a> {
	Work(&'a str),
	Duty {
		goal: &'a str,
		script: Option<aidash_domain::duties::scripts::Role>,
		agent_model: Option<&'a TaskModel>,
	},
}

pub(crate) async fn handoff_document(
	access: &mut Access,
	f: &Federation,
	run: &Run,
	task: &aidash_domain::Task,
	document: &Topology,
	handoff: Handoff<'_>,
	key: &str,
) -> Result<Value> {
	let state = saved(access, run.thread_id).await?;
	let matches = state
		.as_ref()
		.map(|state| serde_json::to_value(&state.document))
		.transpose()?
		== Some(serde_json::to_value(document)?);
	if !matches {
		let mut input = json!({"document":serde_json::to_string(document)?});
		if let Some(state) = state {
			input["revision"] = json!(state.revision);
		}
		let applied = team_operation(
			access,
			f,
			run,
			task,
			TeamCall::Tool("topology_apply"),
			input,
			&format!("{key}:apply"),
		)
		.await?;
		if applied.get("revision").is_none() {
			return Err(Error::Refused(applied.to_string()));
		}
	}
	let (goal, agent_model) = match handoff {
		Handoff::Work(goal) => (goal, None),
		Handoff::Duty {
			goal,
			script: None,
			agent_model,
		} => (goal, agent_model),
		Handoff::Duty {
			goal,
			script: Some(_),
			agent_model,
		} => {
			let mut state = saved(access, run.thread_id)
				.await?
				.ok_or(Error::Forbidden)?;
			if !state.runtime.members.is_empty() {
				return teams::start_script(access, f, &mut state, run, task, key).await;
			}
			(goal, agent_model)
		}
	};
	handoff_goal(access, f, run, task, goal, key, agent_model).await
}

async fn handoff_goal(
	access: &mut Access,
	f: &Federation,
	run: &Run,
	task: &aidash_domain::Task,
	goal: &str,
	key: &str,
	agent_model: Option<&TaskModel>,
) -> Result<Value> {
	let handoff_key = format!("{key}:handoff");
	let instruction = format!("{}\n\nGoal: {}", task.description, goal);
	team_operation(
		access,
		f,
		run,
		task,
		TeamCall::Handoff(agent_model),
		json!({"instruction":instruction}),
		&handoff_key,
	)
	.await
}

enum TeamCall<'a> {
	Tool(&'a str),
	Handoff(Option<&'a TaskModel>),
}

async fn team_operation(
	access: &mut Access,
	f: &Federation,
	run: &Run,
	task: &aidash_domain::Task,
	call: TeamCall<'_>,
	input: Value,
	key: &str,
) -> Result<Value> {
	let (op, agent_model) = match call {
		TeamCall::Tool(op) => (op, None),
		TeamCall::Handoff(model) => ("work_handoff", model),
	};

	if matches!(op, "topology_apply" | "work_handoff") {
		let signature = crate::registry::digest(&json!([run.id, op, input]));
		if let Some(result) =
			crate::apps::execution::models::subnodes::SubnodeOperationReceipt::replay(
				&mut **access.tx,
				&access.identity.tenant,
				run.id,
				key,
				&signature,
			)
			.await?
		{
			return Ok(result);
		}
	}
	if op == "work_handoff"
		&& let Some(question) = input.get("question").filter(|value| !value.is_null())
	{
		let mut output = nodes::reply(
			access,
			run,
			question,
			input["instruction"].as_str().ok_or(Error::Forbidden)?,
		)
		.await?;
		if let Some(state) = saved(access, run.thread_id).await?
			&& state.is_team()
		{
			output["team_tasks"] = json!(
				state
					.runtime
					.members
					.values()
					.map(|m| m.task)
					.collect::<Vec<_>>()
			);
			output["team_wait"] = json!(true);
		}
		return record_receipt(access, run, op, &input, key, output).await;
	}
	let saved = saved(access, run.thread_id).await?;
	let doc = if op == "work_handoff" {
		let state = saved
			.as_ref()
			.ok_or_else(|| Error::Refused("Create the team before handing work over.".into()))?;
		state.document.clone()
	} else {
		match topology::decode(input["document"].as_str().unwrap_or("")) {
			Ok(doc) => doc,
			Err(errors) => return Ok(json!({"violations":errors})),
		}
	};

	// Stage-one receipts issued before team operation receipts existed kept the last key on the Card.
	if op == "topology_apply"
		&& let Some(old) = &saved
		&& old.key == key
	{
		if serde_json::to_value(&doc)? != serde_json::to_value(&old.document)? {
			return Err(Error::Conflict(
				"The Topology call key was reused with another document.".into(),
			));
		}
		return Ok(json!({"revision":old.revision,"violations":[]}));
	}
	let (violations, team) = check(access, &f.store, &doc, Some((f, run)), saved.as_ref()).await?;
	if op == "topology_check" || !violations.is_empty() {
		return Ok(json!({"violations":violations}));
	}
	if op == "topology_apply"
		&& let Some(old) = &saved
	{
		if input["revision"].as_i64() != Some(old.revision) {
			return Err(Error::Conflict("The Topology revision changed.".into()));
		}
		if serde_json::to_value(&doc)? != serde_json::to_value(&old.document)? {
			if let Some(path) = topology::team::stale_reason(&old.document, &doc) {
				return Err(Error::Refused(format!("Write a new why for {path}.")));
			}
			let request = input["request"]
				.as_str()
				.and_then(|v| v.parse::<Uuid>().ok())
				.ok_or_else(|| {
					Error::Refused("Name the Topology Request message behind this change.".into())
				})?;
			if teams::request_message(access, run.thread_id, request)
				.await?
				.is_none()
			{
				return Err(Error::Refused(
					"The Topology Request is unavailable in this Card.".into(),
				));
			}
		}
	}
	let workers: Vec<_> = doc
		.participants
		.iter()
		.filter(|p| !matches!(p, Participant::Person { .. }))
		.collect();
	if let [Participant::Node { id, node, role, .. }] = workers.as_slice()
		&& saved.as_ref().is_none_or(|s| !s.is_team())
	{
		if op == "work_handoff" {
			let target = aidash_domain::nodes::NodeAddress::parse(node)?;
			let instruction = input["instruction"]
				.as_str()
				.ok_or_else(|| Error::Invalid("A work instruction is required".into()))?;
			let revision = saved.as_ref().ok_or(Error::Forbidden)?.revision;
			let (child, selection) = nodes::handoff(
				access,
				f,
				run,
				task,
				&target,
				key,
				instruction,
				role,
				id,
				revision,
				&[],
			)
			.await?;
			let result = json!({"task_id":child.id,"wait_seconds":3600,"dispatch":[{"task_id":child.id,"node":target,"model":selection}]});
			return record_receipt(access, run, op, &input, key, result).await;
		}
		if op != "topology_apply" {
			return Err(Error::Forbidden);
		}
		if let Some(old) = saved.as_ref().and_then(|s| s.subnode) {
			let mut manager = Management {
				access,
				federation: f,
				draft: None,
				creator_authority: Allowance::default(),
				candidate_authority: None,
				message_limit: 0,
			};
			let prior = manager.lock(old).await?.ok_or(Error::Forbidden)?;
			if manager
				.member_has_active_work(&prior, prior.leader.as_ref().ok_or(Error::Forbidden)?)
				.await? || prior_has_pending_draft(&mut manager, &prior, saved.as_ref()).await?
			{
				return Err(Error::Conflict(
					"A Participant with unfinished work cannot be removed.".into(),
				));
			}
			aidash_application::subnodes::dissolve(&mut manager, &run.metadata(), old).await?;
		}
		nodes::require_idle_on_change(access, task, saved.as_ref(), &doc).await?;
		let result = nodes::apply(access, f, run, saved.as_ref(), &input, doc, key).await?;
		return record_receipt(access, run, op, &input, key, result).await;
	}
	nodes::require_idle_on_change(access, task, saved.as_ref(), &doc).await?;
	if doc
		.participants
		.iter()
		.filter(|seat| !matches!(seat, Participant::Person { .. }))
		.count()
		> 1 || saved.as_ref().is_some_and(|s| s.is_team())
	{
		return teams::conduct(access, f, run, task, doc, team, op, &input, key, &[]).await;
	}
	let team = team.into_values().next().ok_or(Error::Forbidden)?;
	let draft_member = team.draft.as_ref().map(|_| team.agent.clone());
	let mut management = Management {
		draft: team.draft,
		access,
		federation: f,
		creator_authority: team.allowance.clone(),
		candidate_authority: Some(team.allowance.clone()),
		message_limit: 0,
	};
	if op == "work_handoff" {
		let state = saved.ok_or(Error::Forbidden)?;
		let instruction = input["instruction"]
			.as_str()
			.ok_or_else(|| Error::Invalid("A work instruction is required".into()))?;
		let request = format!("{}\n\n{}", team.role, instruction);
		let child = aidash_application::subnodes::task(
			&mut management,
			&run.metadata(),
			state.subnode.ok_or(Error::Forbidden)?,
			key,
			&task.title,
			&request,
			None,
			agent_model.cloned().or(team.model),
		)
		.await?;
		let result = json!({"task_id":child,"wait_seconds":3600});
		return record_receipt(management.access, run, op, &input, key, result).await;
	}
	if op != "topology_apply" {
		return Err(Error::Forbidden);
	}
	let mut retained = None;
	let revision = match saved {
		Some(ref state)
			if state.subnode.is_none() && input["revision"].as_i64() == Some(state.revision) =>
		{
			state.revision + 1
		}
		Some(ref state) if input["revision"].as_i64() == Some(state.revision) => {
			let old_id = state.subnode.ok_or(Error::Forbidden)?;
			let old = management.lock(old_id).await?.ok_or(Error::Forbidden)?;
			let same_member = old.leader.as_ref() == Some(&team.agent)
				&& state.document.entry_points == doc.entry_points;
			if old.state == aidash_domain::subnodes::State::Active && same_member {
				let node = management.access.node_resource(&run.node).await?;
				management
					.access
					.require(
						&node,
						aidash_domain::identity::tenant_administration::SUBNODE_CREATE,
					)
					.await?;
				native::query(
					&Query::update()
						.table(Alias::new("subnodes"))
						.value(
							Alias::new("allowance"),
							serde_json::to_value(&team.allowance)?,
						)
						.and_where(Expr::col("id").eq(Expr::value(old_id.0)))
						.to_string(PostgresQueryBuilder),
				)
				.execute(&mut **management.access.tx)
				.await?;
				retained = Some(old_id);
			} else if old.state == aidash_domain::subnodes::State::Active {
				let pending_draft =
					prior_has_pending_draft(&mut management, &old, Some(state)).await?;
				if pending_draft
					|| management
						.member_has_active_work(&old, old.leader.as_ref().ok_or(Error::Forbidden)?)
						.await?
				{
					return Err(Error::Conflict(
						"A Participant with unfinished work cannot be removed.".into(),
					));
				}
				aidash_application::subnodes::dissolve(&mut management, &run.metadata(), old_id)
					.await?;
			}
			state.revision + 1
		}
		None if input.get("revision").is_none() || input["revision"].as_i64() == Some(0) => 1,
		_ => {
			return Err(Error::Conflict(
				"The Topology revision changed; read it before applying.".into(),
			));
		}
	};
	let subnode = if let Some(id) = retained {
		id
	} else {
		let input = Create {
			leader: Some(team.agent.clone()),
			members: vec![team.agent.clone()],
			allowance: team.allowance.clone(),
			title: Some(task.title.clone()),
		};
		let node_address = format!("{}/{}", management.access.node_id, run.node);
		let member = format!("{}@{}", team.agent.id, team.agent.version);
		let mut creation = Creation {
			access: &mut *management.access,
			federation: f,
			node_address,
			card_thread_id: None,
			creator_authority: team.allowance.clone(),
			members: [(member, team.allowance)].into(),
		};
		aidash_application::subnodes::create(&mut creation, &run.metadata(), key, &input)
			.await?
			.id
	};
	let reasons = topology::team::change_reasons(saved.as_ref().map(|s| &s.document), &doc);
	let value = Saved {
		draft_member,
		document: doc,
		revision,
		subnode: Some(subnode),
		key: key.into(),
		runtime: Default::default(),
	};
	native::query(
		&Query::update()
			.table(Alias::new("threads"))
			.value(Alias::new("topology"), serde_json::to_value(&value)?)
			.and_where(Expr::col("id").eq(Expr::value(run.thread_id)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut **management.access.tx)
	.await?;
	f.store
		.event(
			&mut management.access.tx,
			Some(run.thread_id),
			"topology.updated",
			json!({"run_id":run.id, "subnode":value.subnode, "revision":revision,"reasons":reasons,"document":value.document,"request":input.get("request")}),
		)
		.await?;
	record_receipt(
		management.access,
		run,
		op,
		&input,
		key,
		json!({"revision":revision,"violations":[]}),
	)
	.await
}

async fn record_receipt(
	access: &mut Access,
	run: &Run,
	operation: &str,
	input: &Value,
	key: &str,
	result: Value,
) -> Result<Value> {
	crate::apps::execution::models::subnodes::SubnodeOperationReceipt::save(
		&mut **access.tx,
		&access.identity.tenant,
		run.id,
		key,
		&crate::registry::digest(&json!([run.id, operation, input])),
		result.clone(),
	)
	.await?;
	Ok(result)
}
