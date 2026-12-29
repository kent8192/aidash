//! Resolve names under the authority of the person or policy the document names.
use super::{Access, Error, Federation, Participant, Result, Rule, Violation};
use aidash_domain::coordination::call::CallRefusal;
use aidash_domain::{nodes::NodeAddress, policy::SubjectKind};
use uuid::Uuid;

struct PersonRead<'a> {
	access: &'a mut Access,
	subject: String,
	environment: serde_json::Value,
}

#[async_trait::async_trait]
impl aidash_application::authorization::threads::ThreadReadPolicy for PersonRead<'_> {
	fn reader(&self) -> (&str, &str) {
		(&self.access.identity.tenant, &self.subject)
	}
	fn read_policy(&self) -> &aidash_application::authorization::Snapshot {
		&self.access.snapshot
	}
	fn read_environment(&self) -> &serde_json::Value {
		&self.environment
	}
	fn person(&self) -> bool {
		true
	}
	async fn node_for_read(
		&mut self,
		id: Uuid,
	) -> aidash_application::Result<aidash_domain::policy::Resource> {
		let node = self.access.thread_node(id).await?;
		Ok(self.access.node_resource(&node).await?)
	}
}

async fn reader(access: &mut Access, thread: Uuid, person: &str) -> Result<bool> {
	let subject = if person == "requester" {
		access.identity.subject.clone()
	} else {
		person.to_owned()
	};
	if access
		.snapshot
		.bundle
		.subjects
		.get(&subject)
		.is_none_or(|s| !s.enabled || s.kind != SubjectKind::User)
	{
		return Ok(false);
	}
	reads_thread(access, thread, subject).await
}

/// Whether this subject can open the Thread itself, whatever the calling Run or
/// Agent may do.
pub(crate) async fn reads_thread(
	access: &mut Access,
	thread: Uuid,
	subject: String,
) -> Result<bool> {
	match crate::authorization::identity::require_live_subject(
		&mut **access.tx,
		&access.snapshot,
		&subject,
	)
	.await
	{
		Ok(()) => {}
		Err(Error::ForbiddenBecause(_) | Error::NotFound(_) | Error::AuthorityRefused(_)) => {
			return Ok(false);
		}
		Err(error) => return Err(error),
	}
	let owner = crate::apps::identity::repositories::visibility::threads::locked_thread_owner(
		&mut access.tx,
		&access.identity.tenant,
		thread,
		&subject,
	)
	.await?;
	let environment = serde_json::json!({"node_id":access.node_id, "transport":"api"});
	let mut reader = PersonRead {
		access,
		subject,
		environment,
	};
	let (allowed, decisions) = aidash_application::authorization::threads::read_decisions(
		&mut reader,
		thread,
		"thread.read",
		owner.as_ref(),
	)
	.await?;
	reader.access.record(&decisions).await?;
	Ok(allowed)
}

/// The Federation and Run a document is being applied under. A saved
/// Topology is checked with none, so the checks that need a live Thread (who
/// can read it, which Nodes consent) wait for the moment it is applied.
pub(super) type Live<'a> = Option<(&'a Federation, &'a aidash_domain::Run)>;

pub(super) async fn check(
	access: &mut Access,
	live: Live<'_>,
	p: &mut Participant,
	i: usize,
	violations: &mut Vec<Violation>,
) -> Result<()> {
	let mut issue = |field: &str, code, message| {
		violations.push(Violation::new(
			Rule::NamedEntities,
			code,
			format!("/participants/{i}/{field}"),
			message,
		))
	};
	match p {
		Participant::Person { person, .. } => {
			if let Some((f, run)) = live {
				if !run.is_local(f.config.deployment.as_str()) {
					issue(
						"person",
						"node_question_recipient",
						"The receiving Conductor asks the Participant who handed it the work.",
					);
				} else if !reader(access, run.thread_id, person).await? {
					issue(
						"person",
						"person_unavailable",
						"Choose a person who can already read this Thread.",
					);
				}
			}
		}
		Participant::Node { node, agent, .. } => match (NodeAddress::parse(node), live) {
			(Err(_), _) => issue(
				"node",
				"invalid_node",
				"Name the receiving Node by its full Node address.",
			),
			(Ok(_), _)
				if agent.as_deref().is_some_and(|name| {
					aidash_domain::registry::EntityRef::parse_short(name).is_none()
				}) =>
			{
				issue(
					"agent",
					"invalid_agent_reference",
					"Name an Agent, optionally with @version.",
				);
			}
			(Ok(_), None) => {}
			(Ok(address), Some((f, run)))
				if address == f.config.deployment.node(run.node.clone()) =>
			{
				issue(
					"node",
					"node_cycle",
					"Work cannot return to a Node it has passed through.",
				)
			}
			(Ok(target), Some((f, run))) => {
				let prior = super::nodes::arrival(access, run.thread_id).await?;
				if prior.is_some_and(|r| r.path.contains(&target)) {
					issue(
						"node",
						"node_cycle",
						"Work cannot return to a Node it has passed through.",
					);
				} else {
					let selected = agent
						.as_deref()
						.and_then(aidash_domain::registry::EntityRef::parse_short);
					let result =
						super::nodes::inspect(access, f, run, &target, selected.as_ref()).await;
					match result {
						Ok(inspection) if selected.is_some() => {
							let exact = inspection.binding_snapshot.agent.local();
							if super::super::super::peer::discovery::visible_agent(
								f,
								access,
								run.node.clone(),
								&target,
								&exact,
							)
							.await?
							{
								*agent = Some(super::format_reference(&exact));
							} else {
								issue(
									"agent",
									"node_agent_unavailable",
									"Choose an Agent visible and usable on this Node.",
								);
							}
						}
						Ok(_) => (),
						Err(
							Error::ForbiddenBecause(_)
							| Error::TaskModel(_)
							| Error::Refused(_)
							| Error::ToolRefused(_)
							| Error::AuthorityRefused(_)
							| Error::RemoteExecutionRefused(_)
							| Error::NodeUnreachable { .. }
							| Error::FederationDisabled
							| Error::NotFound(_),
						) if selected.is_some() => issue(
							"agent",
							"node_agent_unavailable",
							"Choose an Agent visible and usable on this Node.",
						),
						Err(
							Error::ForbiddenBecause(_)
							| Error::Refused(_)
							| Error::ToolRefused(_)
							| Error::AuthorityRefused(_)
							| Error::RemoteExecutionRefused(_)
							| Error::NodeUnreachable { .. }
							| Error::FederationDisabled
							| Error::NotFound(_),
						) => issue(
							"node",
							"node_consent_required",
							"Choose a Node that consents to receive this work.",
						),
						Err(e) => return Err(e),
					}
				}
			}
		},
		Participant::Agent { .. } | Participant::ExternalAgent { .. } => {}
	}
	Ok(())
}

impl super::WorkerAuthority {
	#[allow(clippy::too_many_arguments)] // The outside-transaction capability joins existing parameters.
	pub(crate) async fn ask_participant(
		&self,
		outside: &mut aidash_application::OutsideTx,
		f: &Federation,
		run: &aidash_domain::Run,
		participant: &str,
		kind: &str,
		prompt: &str,
		key: &str,
	) -> Result<aidash_domain::HumanRequest> {
		if !run.is_local(f.config.deployment.as_str())
			|| !matches!(
				kind,
				"QUESTION" | "INFORMATION_REQUEST" | "APPROVAL_REQUIRED" | "CONFIRMATION"
			) {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::LocalRunOnly,
			));
		}
		let mut access = self.under_lease(outside).await?;
		let result = ask(&mut access, run, participant, kind, prompt, key).await;
		access.finish(result).await
	}
}

async fn ask(
	access: &mut Access,
	run: &aidash_domain::Run,
	participant: &str,
	kind: &str,
	prompt: &str,
	key: &str,
) -> Result<aidash_domain::HumanRequest> {
	use crate::apps::execution::{
		models::HumanRequest as Record,
		repositories::{operations::remote_tools, subnodes},
		services::human_interaction,
	};
	use reinhardt::query::{
		Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
	};

	let bound = remote_tools::bounding_run(access.tx.as_mut(), run.id).await?;
	if remote_tools::is_admitted(access.tx.as_mut(), bound).await? {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::LocalRunOnly,
		));
	}
	let root: Uuid = crate::database::native::query_scalar(
		&Query::select()
			.column(Alias::new("thread_id"))
			.from(Alias::new("task_executions"))
			.and_where(Expr::col("id").eq(Expr::value(bound)))
			.and_where(Expr::col("agent_id").eq(aidash_domain::tool::conductor::ID))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **access.tx)
	.await?
	.ok_or(Error::ForbiddenBecause(
		aidash_domain::ForbiddenReason::NotGranted,
	))?;
	let saved = super::saved(access, root)
		.await?
		.ok_or_else(|| Error::ToolRefused(CallRefusal::NoTopologyToAskFrom.refused()))?;
	if bound != run.id {
		let active: Option<Uuid> =
			match subnodes::of_thread(access.tx.as_mut(), run.thread_id).await? {
				Some(subnode) => {
					crate::database::lock_order::scalar_optional(
						&mut **access.tx,
						crate::database::lock_order::LockResource::Subnodes,
						vec![crate::database::lock_order::LockKey::Uuid(subnode)],
						crate::database::lock_order::LockMode::Share,
						None,
						// orm-query-exception: `lock_order` adds the row lock to this query
						Query::select()
							.column(Alias::new("id"))
							.from(Alias::new("subnodes"))
							.and_where(Expr::col("id").eq(Expr::value(subnode)))
							.and_where(Expr::col("state").eq("active"))
							.to_owned(),
					)
					.await?
				}
				None => None,
			};
		let caller = format!("{}@{}", run.agent_id, run.agent_version);
		let doc = super::work_queues::pinned_document_for_task(&saved, run.task_id);
		let queue_participant =
			super::work_queues::participant_for_task(&saved.runtime, run.task_id);
		let permitted = doc.participants.iter().any(|seat| {
			let matches_member = if let Some(m) = saved
				.runtime
				.members
				.get(seat.id())
				.or_else(|| saved.runtime.draining_members.get(seat.id()))
			{
				m.run == Some(run.id) && m.task == run.task_id
			} else if let Some(qp) = queue_participant.as_deref() {
				qp == seat.id()
			} else {
				match seat {
					Participant::Agent { agent, .. } => agent == &caller,
					Participant::ExternalAgent { external_agent, .. } => external_agent == &caller,
					_ => false,
				}
			};
			matches_member
				&& doc.threads.iter().any(|thread| {
					thread.writers.iter().any(|writer| writer == seat.id())
						&& thread
							.participants
							.iter()
							.any(|recipient| recipient == participant)
				})
		});
		if active.is_none() || active != saved.subnode.map(|s| s.0) || !permitted {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotGranted,
			));
		}
	}
	let Some(Participant::Person { person, .. }) = saved
		.document
		.participants
		.iter()
		.find(|p| p.id() == participant)
	else {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotVisible,
		));
	};
	if !reader(access, root, person).await? {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted,
		));
	}
	let subject: &str = if person == "requester" {
		&access.identity.subject
	} else {
		person
	};
	subnodes::require_writable(access.tx.as_mut(), run.thread_id).await?;
	human_interaction::validate_request(kind, prompt, run.id)?;
	let (request, created) = Record::admit(
		access.tx.as_mut(),
		root,
		run.id,
		kind,
		prompt,
		key,
		Some(subject),
	)
	.await?;
	human_interaction::validate_replay(&request, run, kind, prompt)?;
	if request.thread_id != root {
		return Err(Error::Conflict("Question belongs to another Card.".into()));
	}
	if created {
		crate::apps::execution::models::event_records::append_run(
			access.tx.as_mut(),
			run.id,
			Some(root),
			"human.requested",
			serde_json::json!(request),
		)
		.await?;
	} else if Record::recipient(access.tx.as_mut(), request.id)
		.await?
		.as_deref()
		!= Some(subject)
	{
		return Err(Error::Conflict("Question recipient changed.".into()));
	}
	Ok(request)
}
