//! Resolve names under the authority of the person or policy the document names.
use super::{Access, Error, Federation, Participant, Result, Rule, Violation};
use aidash_domain::{nodes::NodeAddress, policy::SubjectKind};
use uuid::Uuid;

pub(crate) struct DraftSeat {
	pub policy: String,
	pub definition: aidash_domain::generation::policy::Draft,
}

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
	match crate::authorization::identity::require_live_subject(
		&mut **access.tx,
		&access.snapshot,
		&subject,
	)
	.await
	{
		Ok(()) => {}
		Err(Error::Forbidden | Error::NotFound(_) | Error::AuthorityRefused(_)) => {
			return Ok(false);
		}
		Err(error) => return Err(error),
	}
	let owner = crate::apps::identity::repositories::visibility::threads::locked_thread_owner(
		&mut **access.tx,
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
	p: &Participant,
	i: usize,
	violations: &mut Vec<Violation>,
) -> Result<Option<aidash_domain::registry::Entry>> {
	let mut template = None;
	let mut issue = |field: &str, code, message| {
		violations.push(Violation::new(
			Rule::NamedEntities,
			code,
			format!("/participants/{i}/{field}"),
			message,
		))
	};
	match p {
		Participant::Person {
			person,
			model,
			tools,
			secrets,
			..
		} => {
			if model.is_some() || !tools.is_empty() || !secrets.is_empty() {
				issue(
					"person",
					"person_authority",
					"People receive questions and approvals under their own authority.",
				);
			}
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
		Participant::Draft { draft, model, .. } => {
			let resource = crate::generation::resource(access, &draft.policy);
			let policy = if access.decide(&resource, "generation.read").await?
				&& access.decide(&resource, "generation.request").await?
			{
				match crate::generation::policy::load(
					&mut access.tx,
					&access.identity.tenant,
					&draft.policy,
					false,
				)
				.await
				{
					Ok(policy) => Some(policy),
					Err(Error::NotFound(_)) => None,
					Err(e) => return Err(e),
				}
			} else {
				None
			};
			if let Some(free) = policy
				.as_ref()
				.filter(|p| p.spec.enabled)
				.and_then(|p| p.spec.free_form.as_ref())
			{
				if model
					.as_deref()
					.is_some_and(|m| super::reference(m).is_none_or(|r| !free.allows(&r)))
				{
					issue(
						"model",
						"draft_model_unavailable",
						"Choose a model allowed by the Generation policy.",
					);
				}
			} else {
				issue(
					"draft/policy",
					"generation_policy_unavailable",
					"Choose an enabled Generation policy that permits writing an Agent.",
				);
			}
			if let Some(policy) = policy {
				let mut entry = policy.spec.template;
				entry.config["instructions"] = serde_json::json!(draft.instructions);
				if let Some(model) = model.as_deref().and_then(super::reference) {
					entry.config["model"] = serde_json::json!(model);
				}
				template = Some(entry);
			}

			if aidash_domain::nonempty(&draft.instructions, "draft instructions").is_err()
				|| draft.instructions.contains('\0')
			{
				issue(
					"draft/instructions",
					"invalid_draft_instructions",
					"Write nonempty instructions of at most 64000 bytes without null characters.",
				);
			}
		}
		Participant::Node {
			model,
			tools,
			secrets,
			..
		} if model.is_some() || !tools.is_empty() || !secrets.is_empty() => issue(
			"node",
			"receiving_authority",
			"The receiving Node chooses its own model, tools and Secrets.",
		),
		Participant::Node { node, .. } => match (NodeAddress::parse(node), live) {
			(Err(_), _) => issue(
				"node",
				"invalid_node",
				"Name the receiving Node by its full Node address.",
			),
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
					match super::nodes::inspect(access, f, run, &target).await {
						Ok(_) => (),
						Err(
							Error::Forbidden
							| Error::Refused(_)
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
		Participant::Agent { .. } => {}
	}
	Ok(template)
}

impl super::WorkerAuthority {
	pub(crate) async fn ask_participant(
		&self,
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
			return Err(Error::Forbidden);
		}
		let lease = self.access.read().await;
		let mut access = Access::under_lease(&lease).await?;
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
		Alias, Expr, ExprTrait, LockType, PostgresQueryBuilder, Query, QueryStatementBuilder,
	};

	let bound = remote_tools::bounding_run(access.tx.as_mut(), run.id).await?;
	if remote_tools::is_admitted(access.tx.as_mut(), bound).await? {
		return Err(Error::Forbidden);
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
	.ok_or(Error::Forbidden)?;
	let value: Option<serde_json::Value> = crate::database::native::query_scalar(
		&Query::select()
			.column(Alias::new("topology"))
			.from(Alias::new("threads"))
			.and_where(Expr::col("id").eq(Expr::value(root)))
			.and_where(Expr::col("conducted").eq(true))
			.lock(LockType::Share)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut **access.tx)
	.await?;
	let value = value.ok_or_else(|| {
		Error::Invalid(
			"No Topology has been applied. Omit participant to ask the requester directly.".into(),
		)
	})?;
	let saved: super::Saved = serde_json::from_value(value)?;
	if bound != run.id {
		let active: Option<Uuid> = crate::database::native::query_scalar(
			&Query::select()
				.column(Alias::new("id"))
				.from(Alias::new("subnodes"))
				.and_where(Expr::col("thread_id").eq(Expr::value(run.thread_id)))
				.and_where(Expr::col("state").eq("active"))
				.lock(LockType::Share)
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(&mut **access.tx)
		.await?;
		let caller = format!("{}@{}", run.agent_id, run.agent_version);
		let permitted = saved.document.participants.iter().any(|seat| {
			let matches_member = if let Some(m) = saved.runtime.members.get(seat.id()) {
				m.run == Some(run.id) && m.task == run.task_id
			} else {
				match seat {
					Participant::Agent { agent, .. } => agent == &caller,
					Participant::Draft { .. } => saved.draft_member.as_ref().is_some_and(|agent| {
						agent.id == run.agent_id && agent.version == run.agent_version
					}),
					_ => false,
				}
			};
			matches_member
				&& saved.document.threads.iter().any(|thread| {
					thread.writers.iter().any(|writer| writer == seat.id())
						&& thread
							.participants
							.iter()
							.any(|recipient| recipient == participant)
				})
		});
		if active.is_none() || active != saved.subnode.map(|s| s.0) || !permitted {
			return Err(Error::Forbidden);
		}
	}
	let Some(Participant::Person { person, .. }) = saved
		.document
		.participants
		.iter()
		.find(|p| p.id() == participant)
	else {
		return Err(Error::Forbidden);
	};
	if !reader(access, root, person).await? {
		return Err(Error::Forbidden);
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
