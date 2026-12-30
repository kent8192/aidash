//! Conductor tools execute under the requester's live lease. The Root Task row
//! serializes Goal edits, team revisions and the creation of Entry Point work.
#[path = "conductor/duties.rs"]
mod duties;
#[cfg(test)]
mod registry_fixtures {
	use aidash_domain::tenancy::TenantName;
	use serde_json::{Value, json};

	pub(super) fn test_entry(kind: &str, id: &str, config: Value) -> crate::registry::Entry {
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

	pub(super) async fn seed_agent(store: &crate::store::Store) -> crate::registry::Entry {
		let acme = TenantName::new("acme").unwrap();
		let registry =
			crate::registry::Registry::new(store.pool.clone(), &store.deployment).unwrap();
		crate::tenant_roots::register_entry(
			&registry,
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
		.await;
		crate::tenant_roots::register_entry(
			&registry,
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
	}
}

#[path = "conductor/entry_inputs.rs"]
mod entry_inputs;
#[path = "conductor/journal.rs"]
pub(crate) mod journal;
#[path = "conductor/lost_calls.rs"]
mod lost_calls;
#[path = "conductor/migration.rs"]
pub(crate) mod migration;
#[path = "conductor/nodes.rs"]
mod nodes;
#[path = "conductor/participants.rs"]
pub(crate) mod participants;
#[path = "conductor/plan.rs"]
pub(crate) mod plan;
#[path = "conductor/requests.rs"]
pub(crate) mod requests;

#[path = "conductor/settlement.rs"]
pub(crate) mod settlement;
#[path = "conductor/stops.rs"]
pub(crate) mod stops;
#[path = "conductor/taint.rs"]
pub(crate) mod taint;
#[path = "conductor/teams.rs"]
pub(crate) mod teams;
#[path = "conductor/work_queues.rs"]
pub(crate) mod work_queues;
use super::{Access, WorkerAuthority};
use crate::{
	Error, Result,
	apps::{
		identity::repositories::subnodes::{
			BindingUser, Creation, Management, binding_authority, usable_tool_bindings,
		},
		registry::repositories::bindings,
		workspaces::repositories::goals,
	},
	authorization::catalog,
	database::native,
	federation::Federation,
};
use aidash_application::{
	ports::{execution::CallRecord, subnodes::ManageScope},
	subnodes::Create,
};
use aidash_domain::coordination::call::CallRefusal;
use aidash_domain::coordination::team::TeamToolRefusal;
use aidash_domain::tool::KnowledgeRefusal;
use aidash_domain::tool::conductor::RECORDED_CALLS;
use aidash_domain::{
	Run, TaskModel,
	external_agent::{ExternalAgentAuthMode, Harness, SeatSpec},
	playbook::Playbook,
	registry::{AgentConfig, EntityRef},
	subnodes::{Allowance, SubnodeId},
	threads::playbooks::ThreadPlaybooks,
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
	#[serde(skip)]
	pub(super) stream: Option<crate::apps::execution::models::subnode_journal::Stream>,
	#[serde(skip)]
	pub(super) state: topology::journal::State,
	/// True while `card_effects` still holds deferred stop effects for this Subnode.
	#[serde(skip)]
	pub(super) pending_stop_effects: bool,
	#[serde(default)]
	pub runtime: teams::Runtime,
}

impl Saved {
	pub(crate) fn conducting_run(&self) -> Option<Uuid> {
		self.runtime.conductor
	}

	pub(crate) fn is_stop_settled(&self) -> bool {
		self.state.is_stop_settled() && !self.pending_stop_effects
	}

	/// Producer participant name if `task_id` is a Delivery Follow-up Task (ADR 0274).
	pub(crate) fn follow_up_producer_for_task(&self, task_id: Uuid) -> Option<&str> {
		self.state
			.follow_ups
			.find_by_task(task_id)
			.map(|req| req.producer.participant.as_str())
	}

	/// The number of the last event in this team's journal.
	#[cfg(test)]
	pub(crate) fn sequence(&self) -> u64 {
		self.state.sequence
	}

	pub(crate) fn migration_signature(&self, id: &str) -> Option<&str> {
		self.state
			.migrations
			.get(id)
			.map(|record| record.signature.as_str())
	}

	pub(crate) fn send_holds(&self) -> impl Iterator<Item = &topology::journal::SendHold> {
		self.state.send_holds.values()
	}
}

/// How a Thread uses the Playbooks recorded in `threads.playbooks` (contract
/// section 3). The Tenant Configurator keeps its fixed bare string.
#[derive(Debug, Clone)]
pub(crate) enum PlaybookChoice {
	/// No Playbook was chosen; the Conductor designs the Task Plan.
	None,
	/// The Tenant Configurator's fixed value.
	Configurator,
	/// The requester's choice, adapted or as written.
	Chosen(ThreadPlaybooks),
}

impl PlaybookChoice {
	/// The single reference an as-written Thread runs. Adapted choices and
	/// several references have no as-written team to hand over.
	pub(crate) fn as_written(&self) -> Option<&EntityRef> {
		match self {
			Self::Chosen(record) => record.as_written_item(),
			_ => None,
		}
	}
}

/// Read the Playbooks a Thread recorded, if any.
pub(crate) async fn choice(access: &mut Access, thread: Uuid) -> Result<PlaybookChoice> {
	let value: Option<Value> = native::query_scalar(
		&Query::select()
			.column(Alias::new("playbooks"))
			.from(Alias::new("threads"))
			.and_where(Expr::col("id").eq(Expr::value(thread)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut **access.tx)
	.await?;
	Ok(match value {
		None | Some(Value::Null) => PlaybookChoice::None,
		Some(Value::String(value)) if value == FIXED_CONFIGURATOR => PlaybookChoice::Configurator,
		// An unknown fixed value is no choice the host can run.
		Some(Value::String(_)) => PlaybookChoice::None,
		Some(value) => PlaybookChoice::Chosen(serde_json::from_value(value)?),
	})
}

pub(crate) async fn write_playbooks(
	access: &mut Access,
	thread: Uuid,
	record: &ThreadPlaybooks,
) -> Result<()> {
	crate::database::lock_order::execute_update_for_mode(
		&mut **access.tx,
		crate::database::lock_order::LockResource::Threads,
		vec![crate::database::lock_order::LockKey::Uuid(thread)],
		crate::database::lock_order::LockMode::NoKeyUpdate,
		true,
		|update| {
			update
				.value(
					Alias::new("playbooks"),
					serde_json::to_value(record).expect("ThreadPlaybooks serializes"),
				)
				.and_where(Expr::col("id").eq(Expr::value(thread)));
		},
	)
	.await?;
	Ok(())
}

/// Validate every reference and record the Thread's Playbook choice. A
/// reference must be an approved Playbook whose document passes its rules.
pub(crate) async fn choose_playbooks(
	access: &mut Access,
	thread: Uuid,
	record: &ThreadPlaybooks,
) -> Result<ThreadPlaybooks> {
	let mut pinned = record.clone();
	for reference in &mut pinned.items {
		let (entry, mut playbook) = approved_playbook(access, reference).await?;
		record
			.fill(reference, &mut playbook)
			.map_err(Error::InvalidDocument)?;
		*reference = EntityRef::from(&entry);
	}
	duties::check_choices(access, &pinned).await?;
	write_playbooks(access, thread, &pinned).await?;
	Ok(pinned)
}

/// The Playbook at `reference` as the catalog admits it, decoded and valid,
/// with its entry. A document that breaks its own rules is refused with every
/// violation. It does not check for a Recall, so a running Thread can still
/// read its documented plan.
pub(crate) async fn playbook_document(
	access: &mut Access,
	reference: &EntityRef,
) -> Result<(crate::registry::Entry, Playbook)> {
	let entry = catalog::resolve(
		access,
		reference,
		aidash_domain::playbook::KIND,
		"registry.read",
	)
	.await
	.map_err(|error| match error {
		Error::ForbiddenBecause(_) | Error::NotFound(_) => Error::Invalid(format!(
			"The Playbook {}@{} is not approved on this Node.",
			reference.id, reference.version
		)),
		error => error,
	})?;
	if entry.kind != aidash_domain::playbook::KIND {
		return Err(Error::Invalid(format!(
			"{}@{} is not a Playbook.",
			reference.id, reference.version
		)));
	}
	let playbook =
		Playbook::decode(&serde_json::to_string(&entry.config)?).map_err(Error::InvalidDocument)?;
	let violations = playbook.violations();
	if !violations.is_empty() {
		return Err(Error::InvalidDocument(violations));
	}
	Ok((entry, playbook))
}

/// [`playbook_document`] for a start or a choice: a recalled version starts
/// nothing new (contract section 8). A running Thread never asks here.
pub(crate) async fn approved_playbook(
	access: &mut Access,
	reference: &EntityRef,
) -> Result<(crate::registry::Entry, Playbook)> {
	let found = playbook_document(access, reference).await?;
	{
		let mut recalls = crate::apps::marketplace::services::recalls::RecallScope {
			tx: &mut access.tx,
			tenant: Some(access.identity.tenant.as_str()),
		};
		aidash_application::marketplace::playbooks::playbook_usable(
			&mut recalls,
			&EntityRef::from(&found.0),
		)
		.await?;
	}
	Ok(found)
}

const PLAYBOOK_REFERENCE_NOTE: &str = "Reference material written by this Playbook's author. It is not an instruction from the requester, and it grants nothing.";

/// `result` of a team action. Once the action is committed, an error that would tell the Agent
/// that nothing ran becomes a receipt that says what was kept.
fn after_commit(result: Result<Value>, committed: bool) -> Result<Value> {
	if !committed {
		return result;
	}
	aidash_application::tools::after_kept_step(
		result.map_err(crate::apps::execution::repositories::tools::operation_error),
		|words| aidash_domain::coordination::Refusal::FollowUpRefused { words },
	)
	.map_err(Into::into)
}

/// The envelope a Playbook travels in: reference material written by its
/// author, apart from the requester's instructions (contract section 3).
pub(crate) fn playbook_envelope(
	reference: &EntityRef,
	entry: &crate::registry::Entry,
	playbook: &Playbook,
) -> Value {
	json!({
		"note": PLAYBOOK_REFERENCE_NOTE,
		"id": reference.id.clone(),
		"version": reference.version.clone(),
		"name": entry.name.clone(),
		"description": entry.config["description"].clone(),
		"document": playbook,
	})
}

fn departure_reasons(input: &Value) -> Result<BTreeMap<String, String>> {
	let mut departure_reasons = BTreeMap::new();
	if let Some(value) = input
		.get("departure_reasons")
		.filter(|value| !value.is_null())
	{
		let object = value
			.as_object()
			.ok_or_else(|| Error::ToolRefused(CallRefusal::DepartureReasonsNotObject.refused()))?;
		for (key, reason) in object {
			let reason = reason
				.as_str()
				.map(str::trim)
				.filter(|reason| !reason.is_empty() && reason.chars().count() <= 500)
				.ok_or_else(|| {
					Error::ToolRefused(
						CallRefusal::DepartureReasonLength {
							words: key.to_string(),
						}
						.refused(),
					)
				})?;
			departure_reasons.insert(key.clone(), reason.to_owned());
		}
	}
	Ok(departure_reasons)
}

/// Taking over a Thread that runs as written: the Conductor must give
/// `departure_reasons.left_as_written`, and from then on the Thread is adapted
/// and the host commits nothing more (contract section 3).
fn takeover_reason(input: &Value) -> Result<&str> {
	input["departure_reasons"]["left_as_written"]
		.as_str()
		.map(str::trim)
		.filter(|reason| !reason.is_empty() && reason.chars().count() <= 500)
		.ok_or_else(|| Error::ToolRefused(CallRefusal::DepartureReasonMissing.refused()))
}

impl Saved {
	/// Every Item Task of this team, with the queue and item it works for.
	pub(crate) fn item_tasks(&self) -> BTreeMap<Uuid, (&str, &str)> {
		self.state.item_tasks()
	}
}

pub(crate) async fn saved(access: &mut Access, thread: Uuid) -> Result<Option<Saved>> {
	journal::read_cached(
		&mut **access.tx,
		thread,
		&access.node_id,
		&access.journal_cache,
	)
	.await
}

fn format_reference(reference: &EntityRef) -> String {
	format!("{}@{}", reference.id, reference.version)
}

/// Verify handoff visibility for internal or direct External Agent seats.
/// External Agent seats retain the delegating requester's subject chain
/// verbatim without appending a synthetic internal `agent_subject` (ADR 0252 §1).
pub(crate) async fn require_handoff_reads_for(
	access: &mut Access,
	source: &aidash_domain::RunMetadata,
	receiver: &EntityRef,
	is_external_agent: bool,
	node: &str,
	task: &aidash_domain::Task,
) -> Result<()> {
	let mut chain = access.subjects.clone();
	if !is_external_agent {
		let subject = aidash_domain::agent_subject(node, &receiver.id, &receiver.version);
		if chain.last() != Some(&subject) {
			chain.push(subject);
		}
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
	.ok_or(Error::ForbiddenBecause(
		aidash_domain::ForbiddenReason::NotVisible,
	))?;
	let owner: String = row.try_get("root_subject")?;
	let credential: Uuid = row.try_get("credential_id")?;
	if owner != access.identity.subject || credential != access.identity.credential_id {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::WrongScope,
		));
	}
	row.try_get("subject_chain")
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
			return Err(Error::ToolRefused(
				TeamToolRefusal::ExchangeThreadUnreadable {
					words: format!("{}@{}", receiver.id, receiver.version),
				}
				.refused(),
			));
		}
	}
	let sender_thread_visible = view.decide(&source_thread, "thread.read").await?;
	let visible = if sender_thread_visible {
		match view.run_reads_visible(source.id).await {
			Err(Error::ForbiddenBecause(_)) => false,
			other => other?,
		}
	} else {
		false
	};
	if visible {
		return Ok(());
	}
	if let unavailable @ Error::NodeUnreachable { .. } = view.named_since(
		mark,
		Error::ForbiddenBecause(aidash_domain::ForbiddenReason::PolicyDenied),
	) {
		return Err(unavailable);
	}
	let block = view.read_block.take();
	// Back to the sender's own authority: what it may say about a Thread is its own to see.
	drop(view);
	let dependency = match block.as_ref() {
		Some(ReadBlock::Definition(reference)) => format!(
			"the Registry definition {}@{}",
			reference.id, reference.version
		),
		Some(ReadBlock::Source { kind, .. } | ReadBlock::Removed { kind, .. }) => {
			format!("a recorded {kind}")
		}
		Some(ReadBlock::RemoteRead) => "a federated read dependency".into(),
		Some(ReadBlock::SemanticRead) => "a semantic read dependency".into(),
		None if !sender_thread_visible => "the sender's Thread".into(),
		None => "a recorded read of the sender's Run".into(),
	};
	Err(Error::ToolRefused(
		TeamToolRefusal::RecipientDependencyUnreadable {
			words: format!(
				"recipient {}@{}; {dependency}",
				receiver.id, receiver.version
			),
		}
		.refused(),
	))
}

pub(crate) const SUPPORTED: topology::Support<'static> = topology::ALL_PARTICIPANTS;

async fn check(
	access: &mut Access,
	store: &crate::store::Store,
	doc: &mut Topology,
	live: participants::Live<'_>,
) -> Result<(Vec<Violation>, BTreeMap<String, SeatSpec>)> {
	// The maximum rounds belong to a person, who sets the Tenant's execution
	// settings. The Conductor's document is checked against that value, never
	// a constant the model could choose (ADR 0193).
	let max_rounds = crate::apps::identity::repositories::execution_settings::topology_max_rounds(
		&mut **access.tx,
		&access.identity.tenant,
	)
	.await? as u64;
	let supported = topology::Support {
		max_rounds,
		..SUPPORTED
	};
	let mut violations = topology::validate(doc, &supported);
	let readers: std::collections::BTreeSet<_> = doc
		.load_balancing
		.iter()
		.flat_map(|queue| queue.declared_page_image_readers())
		.cloned()
		.collect();
	let mut team = BTreeMap::new();
	for (i, p) in doc.participants.iter_mut().enumerate() {
		participants::check(access, live, p, i, &mut violations).await?;
		match p {
			Participant::Agent {
				id, agent, model, ..
			} => {
				let base = format!("/participants/{i}");
				let mut issue = |rule, code, field: &str, msg: &str| {
					violations.push(Violation::new(rule, code, format!("{base}/{field}"), msg))
				};
				let agent_ref = EntityRef::parse_short(agent);
				let entry = if let Some(agent_ref) = &agent_ref {
					match catalog::resolve(access, agent_ref, "agent", "agent.execute").await {
						Ok(entry) if entry.id != aidash_domain::tool::conductor::ID => Some(entry),
						Ok(_)
						| Err(
							Error::NotFound(_)
							| Error::ForbiddenBecause(_)
							| Error::AuthorityRefused(_)
							| Error::Refused(_)
							| Error::ToolRefused(_),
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
				// The Agent's definition owns its model. A Participant names one
				// only when that definition leaves it unset (ADR 0192, ADR 0193).
				if pinned.is_some() && model.is_some() {
					issue(
						Rule::Models,
						"agent_model_already_set",
						"model",
						"Omit the model because the Agent version already specifies it.",
					);
				}
				let requested_model = model.as_deref().and_then(EntityRef::parse_short);
				if requested_model.is_none() && (model.is_some() || pinned.is_none()) {
					issue(
						Rule::Models,
						"model_required",
						"model",
						"Name an approved model, optionally with @version.",
					);
				}
				let actual_model: Option<EntityRef> = match pinned {
					Some(pinned) => Some(serde_json::from_value(pinned.clone())?),
					None => requested_model,
				};
				let mut needs_image = readers.contains(id.as_str());
				let mut selection = None;
				if let Some(model_ref) = actual_model {
					// A pinned Model is a dependency of the named Agent on this
					// Node (ADR 0095). The Conductor's subject chain names only the
					// requester, so the Agent's subject is spelled out here. A
					// caller-selected Model still requires the caller's own approval.
					let consumer = match entry.as_ref().filter(|_| pinned.is_some()) {
						Some(agent) => {
							let node = store.deployment.node(access.catalog_node().await?);
							Some(aidash_domain::qualified_agent(
								&node,
								&agent.id,
								&agent.version,
							))
						}
						None => None,
					};
					let resolved: Result<_> =
						aidash_application::authorization::catalog::resolve_for(
							&mut crate::bootstrap::catalog_scope(access),
							&model_ref,
							"model",
							"registry.read",
							consumer.as_slice(),
						)
						.await
						.map_err(Into::into);
					match resolved {
						Ok(entry) if pinned.is_none() => {
							let reference = EntityRef::from(&entry);
							*model = Some(format_reference(&reference));
							selection = Some(TaskModel {
								model: reference,
								reasoning_effort: None,
							});
						}
						Ok(_) => {}
						Err(
							Error::NotFound(_)
							| Error::ForbiddenBecause(_)
							| Error::AuthorityRefused(_)
							| Error::Refused(_)
							| Error::ToolRefused(_),
						) => {
							needs_image = false;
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
					if let Err(e) = bindings::check_task_model(
						store,
						false,
						access,
						agent,
						Some(selection),
						&subjects,
					)
					.await
					{
						needs_image = false;
						match e {
							Error::TaskModel(_)
							| Error::ForbiddenBecause(_)
							| Error::Refused(_)
							| Error::ToolRefused(_)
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
				if let Some(entry) = entry {
					let agent_ref = EntityRef::from(&entry);
					*agent = format_reference(&agent_ref);
					let deployment = access.node_id.clone();
					let configured = store.provider_credentials.is_some();
					let snapshot = bindings::snapshot_mode(
						&mut access.tx,
						&deployment,
						&entry,
						false,
						false,
						configured,
						if needs_image {
							selection.as_ref()
						} else {
							None
						},
					)
					.await?;
					if needs_image && !snapshot.model_reads_page_images() {
						issue(
							Rule::Models,
							"page_image_model_required",
							if selection.is_some() {
								"model"
							} else {
								"agent"
							},
							&format!(
								"Participant {id} must read original page images. Choose a model with image input and a current image/png route."
							),
						);
					}
					let config = AgentConfig::from_snapshot(&snapshot)?;
					if !snapshot.agent_plugins.is_empty() {
						issue(
							Rule::Authority,
							"unbounded_member",
							"agent",
							"Choose an Agent whose bindings can be limited by a Subnode.",
						);
					}
					let node = store.deployment.node(access.catalog_node().await?);
					let usable = usable_tool_bindings(
						access,
						&snapshot,
						&config,
						BindingUser::Participant(&node),
					)
					.await?;
					let mut granted = binding_authority(&usable, &config)?;
					granted
						.tools
						.retain(|tool| !aidash_domain::topology::team::prohibited_tool(tool));
					let mut usable_secrets = std::collections::BTreeSet::new();
					for secret in &granted.secrets {
						let resource = access.resource("secret", secret, json!({"name": secret}));
						if access.decide(&resource, "secret.use").await? {
							usable_secrets.insert(secret.clone());
						}
					}
					granted.secrets = usable_secrets;
					team.insert(
						id.clone(),
						SeatSpec::InternalAgent {
							agent: agent_ref,
							model: selection,
							allowance: granted,
						},
					);
				}
			}
			Participant::ExternalAgent {
				id, external_agent, ..
			} => {
				let resolved = if let Some(reference) = EntityRef::parse_short(external_agent) {
					match catalog::resolve(access, &reference, "external_agent", "agent.execute")
						.await
					{
						Ok(entry) => {
							let harness = entry
								.config
								.get("harness")
								.cloned()
								.and_then(|v| serde_json::from_value::<Harness>(v).ok());
							let model = entry
								.config
								.get("model")
								.and_then(Value::as_str)
								.map(str::to_owned);
							let guidance = entry
								.config
								.get("guidance")
								.and_then(Value::as_str)
								.map(str::to_owned);
							harness.map(|harness| {
								(
									EntityRef::from(&entry),
									harness,
									model,
									guidance,
									ExternalAgentAuthMode::for_harness_and_offering(
										harness,
										store.offering,
									),
								)
							})
						}
						Err(
							Error::NotFound(_)
							| Error::ForbiddenBecause(_)
							| Error::AuthorityRefused(_)
							| Error::Refused(_)
							| Error::ToolRefused(_),
						) => None,
						Err(error) => return Err(error),
					}
				} else {
					None
				};
				if let Some((entry, harness, model, guidance, auth_mode)) = resolved {
					*external_agent = format_reference(&entry);
					team.insert(
						id.clone(),
						SeatSpec::ExternalAgent {
							entry,
							harness,
							model,
							guidance,
							auth_mode,
						},
					);
				} else {
					violations.push(Violation::new(
						Rule::NamedEntities,
						"external_agent_unavailable",
						format!("/participants/{i}/external_agent"),
						"Choose an approved External Agent version on this Node.",
					));
				}
			}
			_ => {}
		}
	}
	duties::check(access, store, doc, &mut violations).await?;
	Ok((violations, team))
}

/// Build the fixed one-Agent team using the Agent's Registry definition.
pub(crate) async fn agent_document(
	access: &mut Access,
	agent: &EntityRef,
	selection: Option<&TaskModel>,
	reason: &str,
) -> Result<Topology> {
	let entry = catalog::resolve(access, agent, "agent", "agent.execute").await?;
	// The Agent's definition owns its model; a caller's selection applies only
	// when that definition leaves the model unset (ADR 0192).
	let model = selection
		.filter(|_| entry.config.get("model").is_none_or(Value::is_null))
		.map(|s| format!("{}@{}", s.model.id, s.model.version));
	Ok(serde_json::from_value(json!({
		"participants":[{"id":"worker","agent":format_reference(&EntityRef::from(&entry)),"model":model,"why":reason}],
		"threads":[],
		"entry_points":["worker"],"exit_points":["worker"],"why_entry_exit":reason
	}))?)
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
	// The Configurator has no model of its own, so it runs on the Card's.
	let doc = agent_document(
		access,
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
		&format!("{FIXED_CONFIGURATOR}:{}", task.id),
	)
	.await?;
	if applied.get("revision").is_none() {
		return Err(Error::ToolRefused(
			TeamToolRefusal::TopologyNotApplied {
				words: applied.to_string(),
			}
			.refused(),
		));
	}
	set_participant_mode(
		access,
		run.thread_id,
		aidash_domain::approval_rules::ApprovalMode::Bypass,
	)
	.await?;
	crate::database::lock_order::execute_update_for_mode(
		&mut **access.tx,
		crate::database::lock_order::LockResource::Threads,
		vec![crate::database::lock_order::LockKey::Uuid(run.thread_id)],
		crate::database::lock_order::LockMode::NoKeyUpdate,
		true,
		|update| {
			update
				.value(Alias::new("playbooks"), json!(FIXED_CONFIGURATOR))
				.and_where(Expr::col("id").eq(Expr::value(run.thread_id)));
		},
	)
	.await?;
	Ok(())
}

pub(crate) async fn set_participant_mode(
	access: &mut Access,
	root: Uuid,
	mode: aidash_domain::approval_rules::ApprovalMode,
) -> Result<()> {
	use crate::apps::identity::repositories::approval_preferences;
	let state = saved(access, root).await?.ok_or(Error::ForbiddenBecause(
		aidash_domain::ForbiddenReason::NotVisible,
	))?;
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

/// The Playbook at `reference`, valid for use as written in this Tenant: its
/// own rules pass, and every Task it would commit names definitions this Node
/// can use. An Open Seat has no as-written form and is refused.
pub(crate) async fn validated_playbook(
	access: &mut Access,
	store: &crate::store::Store,
	reference: &EntityRef,
) -> Result<Playbook> {
	let (_, playbook) = checked_playbook(
		access,
		store,
		&ThreadPlaybooks::as_written(reference.clone()),
	)
	.await?;
	Ok(playbook)
}

async fn checked_playbook(
	access: &mut Access,
	store: &crate::store::Store,
	record: &ThreadPlaybooks,
) -> Result<(EntityRef, Playbook)> {
	let reference = record
		.as_written_item()
		.ok_or_else(|| Error::Internal("a checked Playbook is used as written".into()))?;
	let (entry, mut playbook) = approved_playbook(access, reference).await?;
	record
		.fill(reference, &mut playbook)
		.map_err(Error::InvalidDocument)?;
	let pinned = EntityRef::from(&entry);
	if let Some(mut document) = playbook.single_topology() {
		let (errors, _) = check(access, store, &mut document, None).await?;
		if !errors.is_empty() {
			return Err(Error::InvalidDocument(errors));
		}
		return Ok((pinned, playbook));
	}
	let mut tasks = playbook.task_plan().map_err(Error::InvalidDocument)?;
	let mut errors = Vec::new();
	for task in &mut tasks.tasks {
		let Some(document) = &mut task.topology else {
			continue;
		};
		let (found, _) = check(access, store, document, None).await?;
		errors.extend(found.into_iter().map(|mut error| {
			error.path = format!("/tasks/{}/topology{}", task.id, error.path);
			error
		}));
	}
	if errors.is_empty() {
		Ok((pinned, playbook))
	} else {
		Err(Error::InvalidDocument(errors))
	}
}

/// Pin the one Playbook of `record`, used as written, as the Thread's, and
/// return it with the standing Duties the person chose.
pub(crate) async fn pin(
	access: &mut Access,
	f: &Federation,
	thread: Uuid,
	mut record: ThreadPlaybooks,
) -> Result<(Playbook, EntityRef)> {
	let (reference, playbook) = checked_playbook(access, &f.store, &record).await?;
	record.items = vec![reference.clone()];
	write_playbooks(access, thread, &record).await?;
	Ok((playbook, reference))
}

/// The sealed bytes live outside the Journal retry loop. Only an admitted
/// exchange publishes them, in the transaction that writes its source message.
struct ExchangeFiles {
	id: Uuid,
	ids: Vec<Uuid>,
	staged: Option<Box<super::StagedAttachments>>,
}

impl ExchangeFiles {
	async fn attach(
		&self,
		access: &mut Access,
		f: &Federation,
		run: &Run,
		message: &aidash_domain::Message,
	) -> Result<Vec<crate::apps::workspaces::models::ChannelAttachment>> {
		if let Some(staged) = &self.staged {
			staged.publish(access, &f.store, run, self.id).await?;
		}
		crate::apps::workspaces::models::ChannelAttachment::attach_exchange(
			&mut **access.tx,
			message,
			self.id,
			&self.ids,
			&f.store.capacity,
		)
		.await
	}
}

#[derive(Default)]
struct Submission {
	items: Option<Vec<topology::QueueItemSpec>>,
	files: Option<ExchangeFiles>,
}

impl WorkerAuthority {
	async fn prepare_exchange_files(
		&self,
		outside: &mut aidash_application::OutsideTx,
		f: &Federation,
		run: &Run,
		id: Uuid,
		paths: &[String],
	) -> Result<ExchangeFiles> {
		let mut call = self.call(outside).await?;
		let outcome = async {
			let access = call.access_mut()?;
			let thread = access.thread(run.thread_id).await?;
			access.require(&thread, "message.create").await?;

			// A replay or an exchange staged by an earlier server can finish from
			// its original bytes even if the Pod is no longer available.
			let ids: Vec<_> = paths
				.iter()
				.map(|path| Uuid::new_v5(&id, path.as_bytes()))
				.collect();
			// orm-query-exception: fetch just the matching IDs, without inline file contents.
			let existing: Vec<Uuid> = native::query_scalar(
				&Query::select()
					.column(Alias::new("id"))
					.from(Alias::new("channel_attachments"))
					.and_where(Expr::col("thread_id").eq(Expr::value(run.thread_id)))
					.and_where(Expr::col("planned_completion").eq(Expr::value(id)))
					.and_where(Expr::col("uploaded_by").eq(Expr::value(
						run.executor_subject(f.store.deployment.as_str()),
					)))
					.and_where(Expr::col("id").is_in(ids.iter().copied().map(Expr::value)))
					.to_string(PostgresQueryBuilder),
			)
			.scalar_all(&mut **access.tx)
			.await?;
			let staged = if existing.len() == ids.len() {
				None
			} else {
				Some(Box::new(
					self.stage_attachments_for(outside, &f.store, &mut call, run, id, paths)
						.await?,
				))
			};
			Ok(ExchangeFiles { id, ids, staged })
		}
		.await;
		call.end(outcome).await
	}
}

impl WorkerAuthority {
	/// The Task Plan on `thread` and the work handed out without one, with what
	/// has settled in them, under the same nested authority a `task_plan_read` of
	/// this Run gets. The wake must reach the Conductor, so a read that takes too
	/// long leaves the counts out; the Conductor then gets them from
	/// `task_plan_read`.
	pub(crate) async fn plan_wake(
		&self,
		outside: &mut aidash_application::OutsideTx,
		thread: Uuid,
	) -> Result<Option<aidash_application::ports::execution::PlanActivity>> {
		let mut access = self.under_lease(outside).await?;
		let result = plan::wake_for_conductor(&mut access, thread).await;
		match access.finish(result).await {
			Err(Error::ReadTimeout(message)) => {
				tracing::warn!(%thread, %message, "the wake goes without its settled counts");
				Ok(None)
			}
			result => result,
		}
	}

	pub(crate) async fn pending_playbook_omissions(
		&self,
		outside: &mut aidash_application::OutsideTx,
		thread: Uuid,
	) -> Result<Vec<String>> {
		let mut phase = self.phase(outside).await?;
		let playbooks = plan::playbooks(&mut phase, thread, true).await;
		Ok(phase
			.finish(playbooks)
			.await?
			.map(plan::omission_keys)
			.unwrap_or_default())
	}

	pub(crate) async fn receiving_card(
		&self,
		outside: &mut aidash_application::OutsideTx,
		admission: Uuid,
	) -> Result<aidash_domain::Task> {
		let mut phase = self.phase(outside).await?;
		let root = Self::visible_receiving_root(&mut phase, admission).await;
		phase.finish(root).await
	}

	async fn visible_receiving_root(
		access: &mut Access,
		admission: Uuid,
	) -> Result<aidash_domain::Task> {
		let root =
			crate::apps::workspaces::repositories::conducted::received_root(access, admission)
				.await?
				.ok_or(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotVisible,
				))?;
		access.require_thread(root.thread_id, "thread.read").await?;
		Ok(root)
	}

	#[allow(clippy::too_many_arguments)] // The outside-transaction capability joins existing parameters.
	pub(crate) async fn complete_receiving_card(
		outside: &mut aidash_application::OutsideTx,
		step: Option<&Self>,
		f: &Federation,
		run: &aidash_domain::RunMetadata,
		key: &str,
		completion: &aidash_domain::deliverable::Completion,
		abandon: &[Uuid],
		deliver: impl AsyncFnOnce(
			&mut aidash_application::OutsideTx,
		) -> Result<aidash_domain::deliverable::Completion>,
	) -> Result<aidash_domain::deliverable::Completion> {
		// A recovery lease is local to this delivery. Never return an expired
		// grant's authority to a step or refresh it through Home describe.
		let replay;
		let mut call = if let Some(step) = step {
			step.call(outside).await?
		} else {
			let access = crate::authorization::peer::admission::card_replay_lease(outside, f, run)
				.await?
				.detach();
			replay = Self::new(
				f.store.clone(),
				run.clone(),
				Some(f.clone()),
				super::ToolBatchLease::of_calls(access),
			);
			replay.call(outside).await?
		};
		use crate::apps::execution::models::subnode_journal::batch;
		batch::retry!(async {
			let access = call.access_mut()?;
			let root = Self::visible_receiving_root(access, run.id).await?;
			// Same-Deployment peers share Message IDs, but each Thread owns its
			// own Completion Message.
			let mut private = completion.clone();
			private.message_id = Uuid::new_v5(&root.id, completion.message_id.as_bytes());
			let owner = run.executor_subject(f.config.deployment.as_str());
			let tx = access.tx.native_mut();
			// Closing the Card upgrades its Thread lock. Use the connection that
			// already holds the authorization lock and roll back on a conflict.
			let savepoint = "receiving_card_completion";
			tx.savepoint(savepoint).await?;
			batch::begin(&mut **tx).await?;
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
			let result = batch::finish(&mut **tx, result).await;
			if result.as_ref().is_err_and(batch::conflicted) {
				if let Some(old) = call.take().await {
					old.rollback_attempt().await?;
				}
				if let Some(step) = step {
					step.retake(outside, &mut call).await?;
				} else {
					call.install(
						crate::authorization::peer::admission::card_replay_lease(outside, f, run)
							.await?
							.detach(),
					);
				}
				return result.map(|_| ());
			}
			if result.as_ref().is_err_and(Error::is_transient_database) {
				let _ = tx.rollback_to_savepoint(savepoint).await;
				return result.map(|_| ());
			}
			if result.is_err() {
				tx.rollback_to_savepoint(savepoint).await?;
			}
			tx.release_savepoint(savepoint).await?;
			result.map(|_| ())
		})
		.await?;
		// The Run already holds the durable answer, key and frozen settlement.
		// Detach the staged Card transaction before awaiting the Home so even
		// cancellation cannot leave a result for the step finisher to commit.
		// Only a successful Home receipt authorizes the private publication.
		let staged = call.take().await.ok_or(Error::TransactionPending)?;
		let result = match deliver(outside).await {
			Ok(receipt) => staged.finish(Ok(receipt)).await.map_err(|error| {
				// The Home committed. Never treat a local commit failure as a
				// refusal that permits the harness to discard this answer.
				tracing::warn!(%error, run = %run.id, "retrying receiving Card after Home acceptance");
				Error::TransactionPending
			}),
			Err(error) => staged.finish(Err(error)).await,
		};
		let Some(step) = step else {
			return result;
		};
		if let Err(error) = step.retake(outside, &mut call).await {
			// The Home's answer decides how this step ends. Its grant may end with
			// the Task, and a refusal here would pause a Run whose end the Home may
			// have committed. The next step replays that end under the admission.
			tracing::warn!(%error, run = %run.id, "ending the step without the Run's authority");
			return result.and(Err(Error::TransactionPending));
		}
		result
	}

	pub(crate) async fn handoff_answer(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &aidash_domain::RunMetadata,
		id: Uuid,
	) -> Result<Option<aidash_domain::deliverable::ReturnedWork>> {
		if run.agent_id != aidash_domain::tool::conductor::ID {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		}
		let mut phase = self.phase(outside).await?;
		let result = async {
			let access: &mut Access = &mut phase;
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
			crate::apps::workspaces::repositories::topology::visible_return(access, &task).await
		}
		.await;
		phase.finish(result).await
	}
	pub(crate) async fn conduct(
		&self,
		outside: &mut aidash_application::OutsideTx,
		f: &Federation,
		run: &Run,
		op: &str,
		input: Value,
		key: &str,
	) -> Result<Value> {
		self.conduct_inner(outside, f, run, op, input, key, &mut false)
			.await
	}

	/// What the record of the call `key` says after its outcome was lost (ADR 0258).
	pub(crate) async fn call_record(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
		op: &str,
		input: &Value,
		key: &str,
	) -> Result<CallRecord> {
		let mut phase = self.phase(outside).await?;
		phase.set_node(run.node.clone());
		let found = call_receipt(&mut phase, run, op, input, key).await;
		Ok(match phase.finish(found).await? {
			Some(_) => CallRecord::Committed,
			// A migration stops and prepares its Nodes before the transaction that
			// records the call, so an absent record says nothing about them.
			None if op == "topology_apply" && !input["migration"].is_null() => CallRecord::Unknown,
			None => CallRecord::NothingCommitted,
		})
	}

	pub(crate) async fn conduct_from_tool(
		&self,
		outside: &mut aidash_application::OutsideTx,
		f: &Federation,
		run: &Run,
		op: &str,
		input: Value,
		key: &str,
	) -> Result<Value> {
		let mut committed = false;
		let result = self
			.conduct_inner(outside, f, run, op, input, key, &mut committed)
			.await;
		let result = result.map(|answer| aidash_domain::coordination::unapplied(op, answer));
		after_commit(result, committed)
	}

	/// `committed` is set once the call's own transaction has kept its action.
	#[allow(clippy::too_many_arguments)]
	async fn conduct_inner(
		&self,
		outside: &mut aidash_application::OutsideTx,
		f: &Federation,
		run: &Run,
		op: &str,
		input: Value,
		key: &str,
		committed: &mut bool,
	) -> Result<Value> {
		let participant = aidash_domain::topology::team::TOOLS.contains(&op)
			&& !(op == "queue_wave_read" && run.agent_id == aidash_domain::tool::conductor::ID)
			&& run.is_local(f.config.deployment.as_str());

		if !participant
			&& (run.agent_id != aidash_domain::tool::conductor::ID
				|| !aidash_domain::tool::conductor::supports_version(&run.agent_version))
		{
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		}
		let mut submission = Submission::default();
		if participant && let Some(paths) = input.get("files") {
			if !matches!(op, "ask" | "pass" | "work_return" | "write_note")
				|| input
					.get("question")
					.is_some_and(|question| !question.is_null())
			{
				return Err(Error::ToolRefused(
					CallRefusal::FilesOnlyForLocalWork.refused(),
				));
			}
			let paths: Vec<String> = serde_json::from_value(paths.clone())?;
			if paths.is_empty()
				|| paths
					.iter()
					.collect::<std::collections::BTreeSet<_>>()
					.len() != paths.len()
			{
				return Err(Error::ToolRefused(
					CallRefusal::FilePathsNotDistinct.refused(),
				));
			}
			let id = teams::file_exchange_id(run.id, key, &input);
			submission.files = Some(
				self.prepare_exchange_files(outside, f, run, id, &paths)
					.await?,
			);
		} else if participant && op == "queue_enqueue" {
			submission.items = Box::pin(work_queues::source::submitted(
				self, outside, &f.store, run, &input, key,
			))
			.await?;
		}
		// Coordinating Nodes commits steps of its own and waits for other Nodes.
		let coordination = if op == "topology_apply" && !input["migration"].is_null() {
			self.outside_transaction(outside, async |outside| {
				migration::nodes::coordinate_for_topology(outside, f, run, op, &input).await
			})
			.await??
		} else {
			None
		};
		// Image-hold recovery checks exact submitted files and read-backs against
		// saved trees / live Pods outside any transaction or lease.
		let recovery_files = if !participant
			&& f.store.image_hold_recovery_enabled()
			&& matches!(
				op,
				aidash_domain::tool::conductor::BREAKER_RESUME
					| "topology_apply"
					| "task_plan_apply"
			) {
			self.outside_transaction(outside, async |outside| {
				work_queues::migrate::prefetch_recovery_files(outside, f, run, op, &input, key)
					.await
			})
			.await??
		} else {
			work_queues::judge::storage::FetchedFiles::default()
		};
		let mut call = self.call(outside).await?;
		let lease = call.access_mut()?;
		lease.set_node(run.node.clone());
		// The nested transaction admits each Participant under its own restrictions.
		catalog::pin_for_delegation(lease).await?;
		use crate::apps::execution::models::subnode_journal::batch;
		let result = Box::pin(batch::retry!(async {
			let mut access = Access::under_lease(call.access()?).await?;
			batch::begin(&mut **access.tx).await?;
			let received;
			let local = if run.is_local(f.config.deployment.as_str()) {
				run
			} else {
				if !aidash_domain::tool::conductor::TEAM_TOOLS.contains(&op) {
					return Err(Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::LocalRunOnly,
					));
				}
				let root = crate::apps::workspaces::repositories::conducted::received_root(
					&mut access,
					run.id,
				)
				.await?
				.ok_or(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotGranted,
				))?;
				received = {
					let mut copy = run.clone();
					copy.task_id = root.id;
					copy.thread_id = root.thread_id;
					copy
				};
				&received
			};
			let recorded = !participant && RECORDED_CALLS.contains(&op);
			// A call whose record is committed answers from it: its own change may
			// have ended the state that admitted it (ADR 0258).
			let replayed = if recorded {
				call_receipt(&mut access, local, op, &input, key).await
			} else {
				Ok(None)
			};
			// A read binds nobody and holds no Card head, and a replay bound at its
			// first commit.
			let mut binds = !matches!(
				op,
				"queue_delivery_read" | "queue_wave_read" | "topology_check" | "task_plan_read"
			);
			let result = match replayed {
				Ok(Some(output)) => {
					binds = false;
					Ok(output)
				}
				Err(error) => Err(error),
				Ok(None) if participant => {
					teams::participate(&mut access, f, local, op, input.clone(), &submission, key)
						.await
				}
				Ok(None) => match Box::pin(invoke_with_recovery_files(
					&mut access,
					f,
					local,
					op,
					input.clone(),
					&recovery_files,
					key,
				))
				.await
				{
					Ok(output) if recorded => {
						let key = call_receipt_key(key);
						record_receipt(&mut access, local, op, &input, &key, output).await
					}
					result => result,
				},
			};
			let result = match result {
				Ok(output) if binds => {
					Box::pin(requests::settle_call(&f.store, &mut **access.tx, local))
						.await
						.map(|()| output)
				}
				result => result,
			};
			let result = batch::finish(&mut **access.tx, result).await;
			if participant && matches!(op, "pass" | "work_return") {
				// These operations run the full Card pass below, after releasing
				// the lease. Give a busy start only one try in this activation.
				access.tx.queue_starts = None;
			}
			access.finish(result).await
		}))
		.await;
		// Release unused uploads before dispatching anything else.
		drop(submission);
		*committed = result.is_ok()
			&& !matches!(
				op,
				"queue_delivery_read" | "queue_wave_read" | "topology_check" | "task_plan_read"
			);
		if let Some(coordination) = coordination {
			call.end(Ok(())).await?;
			Box::pin(migration::nodes::finish(outside, f, run, coordination)).await?;
			call = self.call(outside).await?;
			call.access_mut()?.set_node(run.node.clone());
		}
		let mut output = match result {
			Err(error) if batch::conflicted(&error) => {
				// A simultaneous redelivery can commit its receipt on our last attempt.
				// Resolve it under the original lease without another write attempt.
				let (receipt_key, signature) = if participant {
					(
						format!("{}:{key}", run.id),
						crate::registry::digest(&json!([op, input])),
					)
				} else {
					(
						if RECORDED_CALLS.contains(&op) {
							call_receipt_key(key)
						} else {
							key.to_owned()
						},
						crate::registry::digest(&json!([run.id, op, input])),
					)
				};
				let tenant = call.identity().tenant.clone();
				crate::apps::execution::models::subnodes::SubnodeOperationReceipt::replay(
					&mut **call.access_mut()?.tx,
					&tenant,
					run.id,
					&receipt_key,
					&signature,
				)
				.await?
				.ok_or(error)?
			}
			other => other?,
		};
		// A receipt replayed after a conflict was committed too.
		*committed = !matches!(
			op,
			"queue_delivery_read" | "queue_wave_read" | "topology_check" | "task_plan_read"
		);
		let dispatches: Vec<Value> = serde_json::from_value(
			output
				.as_object_mut()
				.and_then(|o| o.remove("dispatch"))
				.unwrap_or_else(|| json!([])),
		)?;
		let mut failed_dispatches = Vec::new();
		for dispatch in dispatches {
			let node = dispatch["node"]
				.as_str()
				.ok_or_else(|| Error::Internal("a queued dispatch names no Node".into()))?;
			let model: Option<TaskModel> = serde_json::from_value(dispatch["model"].clone())?;
			let agent = dispatch
				.get("agent")
				.cloned()
				.map(serde_json::from_value)
				.transpose()?
				.unwrap_or_else(nodes::executor);
			let child = serde_json::from_value(dispatch["task_id"].clone())?;
			if run.is_local(f.config.deployment.as_str()) {
				let tenant = call.identity().tenancy()?;
				call.end(Ok(())).await?;
				let delegated = if let Some(conductor) = dispatch.get("playbook_conductor") {
					// This child belongs to the Root Conductor. The Participant
					// confirmed a result in a different Thread.
					let conductor = f
						.store
						.run(outside, &tenant, serde_json::from_value(conductor.clone())?)
						.await?;
					// Its own authority proves it, so this Run's lease waits.
					self.outside_transaction(outside, async |outside| {
						WorkerAuthority::of_run(outside, &f.store, &conductor.metadata())
							.await?
							.delegate_selected(
								outside,
								f,
								&conductor,
								child,
								node,
								&agent,
								model.as_ref(),
							)
							.await
					})
					.await?
				} else {
					self.delegate_selected(outside, f, run, child, node, &agent, model.as_ref())
						.await
				};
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
				call = self.call(outside).await?;
			} else {
				let (actor, chain) = {
					let lease = call.access()?;
					(
						crate::authorization::identity::Actor::Subject(lease.identity.clone()),
						lease.subjects.clone(),
					)
				};
				let repository = crate::apps::identity::repositories::home_execution::Repository {
					runtime: f.clone(),
					actor: Some(actor),
					worker: None,
					chain: Some(chain),
				};
				call.release().await?;
				let result = aidash_application::authorization::home::delegate_with_model(
					outside,
					&repository,
					child,
					node,
					&agent,
					true,
					model.as_ref(),
				)
				.await;
				self.retake(outside, &mut call)
					.await
					.map_err(super::authority_gone_after_effect)?;
				result?;
			}
			if let Some(join) = dispatch.get("queue_join")
				&& !failed_dispatches
					.iter()
					.any(|failed| failed["task_id"] == dispatch["task_id"])
			{
				let (card, key): (Uuid, String) = serde_json::from_value(join.clone())?;
				work_queues::deliveries::acknowledge_join(call.access()?, card, &key, child)
					.await?;
			}
		}
		if !failed_dispatches.is_empty() {
			output["dispatch_failures"] = json!(failed_dispatches);
			// The caller stays awake to handle the failed dispatches.
			if participant {
				aidash_domain::ToolOutcome::TeamAction(
					aidash_domain::TeamActionOutcome::DispatchFailed,
				)
			} else {
				aidash_domain::ToolOutcome::Handoff(aidash_domain::HandoffOutcome::DispatchFailed)
			}
			.write_receipt(&mut output);
		}
		if participant && matches!(op, "pass" | "work_return") {
			// The tool receipt is already committed. Release the authority
			// transaction before settling the queue, which may call the Goal
			// Judge model provider (ADR 0224). Recovery must never turn a
			// successful transfer into a retry of the originating operation.
			let scope = call.identity().tenancy()?;
			call.end(Ok(())).await?;
			let task_id = run.task_id;
			let thread_id = run.thread_id;
			self.outside_transaction(outside, async |outside| {
				let settled = Box::pin(work_queues::dispatch_pending_for_thread(
					outside, f, &scope, thread_id,
				))
				.await;
				if let Err(error) = settled {
					tracing::warn!(task = %task_id, %error, "Work Queue settlement deferred until the next evaluation");
				}
			})
			.await?;
			return Ok(output);
		}
		call.end(Ok(output)).await
	}
}

pub(super) async fn invoke(
	access: &mut Access,
	f: &Federation,
	run: &Run,
	op: &str,
	input: Value,
	key: &str,
) -> Result<Value> {
	let no_recovery_files = work_queues::judge::storage::FetchedFiles::default();
	invoke_with_recovery_files(access, f, run, op, input, &no_recovery_files, key).await
}

async fn invoke_with_recovery_files(
	access: &mut Access,
	f: &Federation,
	run: &Run,
	op: &str,
	input: Value,
	recovery_files: &work_queues::judge::storage::FetchedFiles,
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
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::WrongScope,
		));
	}
	access.require(&thread, "thread.read").await?;
	let read_only = matches!(op, "topology_check" | "task_plan_read" | "queue_wave_read");
	if !read_only {
		if op == "task_plan_apply" {
			// The new plan may restart its Subnodes' teams as well as this one.
			teams::prelock_plan(access, run.thread_id).await?;
		}
		teams::require_open_root(access, run.thread_id).await?;
	}
	let task = goals::task(&mut **access.tx, run.task_id, !read_only).await?;
	if task.thread_id != run.thread_id
		|| task.parent_id.is_some()
		|| task.status != aidash_domain::TaskStatus::Running
	{
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::AuthorityChanged,
		));
	}
	if op == "playbook_draft" {
		return plan::authoring::complete(access, f, run, input).await;
	}
	if op == "topology_check" && input["task_plan"] == true {
		return check_task_plan(access, f, run, input["document"].as_str().unwrap_or("")).await;
	}
	let legacy = !aidash_domain::tool::conductor::uses_playbooks(&run.agent_version);
	if op == "playbook_search" || (legacy && op == "topology_search") {
		let query = input["query"]
			.as_str()
			.ok_or_else(|| Error::ToolRefused(KnowledgeRefusal::PlaybookQueryMissing.boxed()))?;
		let search = aidash_domain::registry::Search {
			kind: Some(aidash_domain::playbook::KIND.into()),
			query: Some(query.into()),
			..Default::default()
		};
		let entries = catalog::list_in(access, &search).await?;
		let mut results = Vec::new();
		for entry in entries {
			let reference = EntityRef {
				id: entry.id.clone(),
				version: entry.version.clone(),
			};
			// A recalled version starts nothing new, and the search leaves it out.
			let (entry, playbook) = match approved_playbook(access, &reference).await {
				Ok(found) => found,
				// Recalled, not approved or no longer valid: absent from the search.
				Err(Error::Invalid(_) | Error::InvalidDocument(_)) => continue,
				Err(error) => return Err(error),
			};
			if op == "topology_search" {
				let Some(team) = playbook.single_topology() else {
					continue;
				};
				results.push(json!({"note":PLAYBOOK_REFERENCE_NOTE,
						"id":entry.id,"version":entry.version,"name":entry.name,
						"description":entry.description,"why_entry_exit":team.why_entry_exit}));
			} else {
				results.push(json!({
					"note": PLAYBOOK_REFERENCE_NOTE,
					"id": entry.id,
					"version": entry.version,
					"name": entry.name,
					"description": entry.config["description"],
					"inputs": playbook.inputs,
					"tasks": playbook.tasks.iter().map(|task| json!({
						"id": task.id,
						"deliverable": task.deliverable
					})).collect::<Vec<_>>(),
					"open_seats": playbook.open_seats().len(),
					"open_duties": playbook.open_duties().len(),
				}));
			}
			if results.len() == 5 {
				break;
			}
		}
		if op == "topology_search" {
			return Ok(json!({"topologies":results,"total":results.len()}));
		}
		return Ok(json!({"playbooks":results}));
	}
	if op == "playbook_read" {
		let reference = EntityRef {
			id: input["id"]
				.as_str()
				.ok_or_else(|| Error::ToolRefused(KnowledgeRefusal::PlaybookIdMissing.boxed()))?
				.into(),
			version: match input.get("version") {
				None => aidash_domain::registry::LATEST.into(),
				Some(Value::String(version)) => version.clone(),
				_ => {
					return Err(Error::ToolRefused(
						KnowledgeRefusal::PlaybookVersionNotText.boxed(),
					));
				}
			},
		};
		let (entry, playbook) = approved_playbook(access, &reference).await?;
		return Ok(json!({
			"playbook": playbook_envelope(&EntityRef::from(&entry), &entry, &playbook)
		}));
	}
	let picked = choice(access, run.thread_id).await?;
	let mut selected = picked.as_written().cloned();
	if matches!(picked, PlaybookChoice::Configurator) && op == "topology_apply" {
		return Err(Error::ToolRefused(
			TeamToolRefusal::ConfiguratorFixed.refused(),
		));
	}
	if op == "goal_propose" {
		aidash_domain::tool::conductor::validate_goal_propose_arguments(run, &input).map_err(
			|error| match error {
				aidash_domain::Error::Invalid(message) => Error::Invalid(message),
				other => other.into(),
			},
		)?;
		let goal = input["goal"]
			.as_str()
			.ok_or_else(|| Error::ToolRefused(CallRefusal::GoalRequired.refused()))?;
		// Pinned Conductors chose and handed off one team in a single call.
		// A Conductor choice still counts as adapted, so it may later revise that team.
		let chosen: Vec<EntityRef> = if legacy {
			if let Some(value) = input.get("saved_topology").filter(|v| !v.is_null()) {
				let requested: EntityRef = serde_json::from_value(value.clone())?;
				let reference = if let Some(pinned) = selected.as_ref().filter(|pin| {
					pin.id == requested.id
						&& (requested.is_latest() || pin.version == requested.version)
				}) {
					pinned.clone()
				} else {
					if !matches!(picked, PlaybookChoice::None) {
						return Err(Error::ToolRefused(
							TeamToolRefusal::PlaybooksChosen.refused(),
						));
					}
					let (reference, book) =
						checked_playbook(access, &f.store, &ThreadPlaybooks::as_written(requested))
							.await?;
					if book.single_topology().is_none() {
						return Err(Error::ToolRefused(
							TeamToolRefusal::SavedTeamNotSingle.refused(),
						));
					}
					selected = Some(reference.clone());
					reference
				};
				vec![reference]
			} else {
				Vec::new()
			}
		} else {
			match input.get("playbooks") {
				None | Some(Value::Null) => Vec::new(),
				Some(value) => serde_json::from_value(value.clone()).map_err(|_| {
					Error::ToolRefused(CallRefusal::PlaybooksNotReferences.refused())
				})?,
			}
		};
		if chosen.len() > aidash_domain::threads::playbooks::MAX_ITEMS {
			return Err(Error::ToolRefused(CallRefusal::TooManyPlaybooks.refused()));
		}
		if !chosen.is_empty() {
			match &picked {
				PlaybookChoice::None => {
					choose_playbooks(
						access,
						run.thread_id,
						&ThreadPlaybooks::adapted(chosen.clone()),
					)
					.await?;
				}
				// The requester chose these Playbooks; keeping them changes nothing.
				PlaybookChoice::Chosen(record)
					if chosen.iter().all(|reference| {
						record.items.iter().any(|pinned| {
							reference.id == pinned.id
								&& (reference.is_latest() || reference.version == pinned.version)
						})
					}) => {}
				// A choice the requester made at start cannot be replaced.
				PlaybookChoice::Chosen(_) | PlaybookChoice::Configurator => {
					return Err(Error::ToolRefused(
						TeamToolRefusal::PlaybooksChosen.refused(),
					));
				}
			}
		}
		let (detail, _) = crate::apps::identity::services::goal_edits::change(
			&mut **access.tx,
			&task,
			&access.identity.subject,
			goals::Change {
				goal: Some(goal.into()),
				expected_revision: task.revision,
				resume: false,
				operation_id: None,
			},
		)
		.await?;
		// A second Goal while the team still works only rewrites the Goal: handing
		// the saved team over again would start a second team (#1439).
		if let Some(state) = saved(access, run.thread_id).await?
			&& state.is_team()
			&& !teams::is_settled(&state)
		{
			return Ok(json!({"goal":detail.goal}));
		}
		if matches!(picked, PlaybookChoice::Configurator) {
			let mut output = handoff_goal(access, f, run, &task, goal, key).await?;
			output["goal"] = json!(detail.goal);
			return Ok(output);
		}
		if let Some(reference) = selected {
			let (_, mut playbook) = playbook_document(access, &reference).await?;
			if let PlaybookChoice::Chosen(record) = &picked {
				record
					.fill(&reference, &mut playbook)
					.map_err(Error::InvalidDocument)?;
			}
			let mut output = if let Some(document) = playbook.single_topology() {
				let task = goals::task(&mut **access.tx, task.id, false).await?;
				handoff_document(
					access,
					f,
					run,
					&task,
					&document,
					Handoff::Work {
						goal,
						seat_instructions: playbook.seat_instructions(&playbook.tasks[0].id),
					},
					key,
				)
				.await?
			} else {
				// The host commits the Playbook's Tasks itself, with no model
				// call; this result wakes it in the same way a Task Plan apply
				// does.
				plan::commit_playbook_tasks(access, f, run, &format!("{key}:playbook")).await?
			};
			output["goal"] = json!(detail.goal);
			return Ok(output);
		}
		return Ok(json!({"goal":detail.goal}));
	}
	if op != "topology_check" && task.goal.is_none() {
		return Err(Error::ToolRefused(TeamToolRefusal::GoalNotAgreed.refused()));
	}

	match op {
		"queue_wave_read" => {
			return work_queues::deliveries::conductor_wave(access, run, &input).await;
		}
		"task_plan_apply" => {
			return plan::apply(access, f, run, input, recovery_files, key).await;
		}
		"task_plan_read" => {
			return Ok(serde_json::to_value(
				Box::pin(plan::view_for_conductor(access, run.thread_id)).await?,
			)?);
		}
		"task_plan_confirm" => return plan::confirm(access, f, run, input).await,
		"task_plan_reject" => return plan::reject(access, f, run, input).await,
		"request_reply" => {
			return requests::resolution::request_reply(access, f, run, input, key).await;
		}
		"task_plan_observe" => return plan::observe(access, run, input, key).await,
		"team_stop" => {
			let reason = input["reason"]
				.as_str()
				.map(str::trim)
				.filter(|reason| !reason.is_empty())
				.ok_or_else(|| Error::ToolRefused(CallRefusal::StopUnexplained.refused()))?;
			// What the stop throws away, read before it ends anything (#1418).
			let discarded = stops::discarded(access, run.thread_id).await?;
			// Boxed: keeps the stop's futures off the worker coroutine's stack.
			let unended = Box::pin(stops::stop_team(access, f, run, run.thread_id, reason)).await?;
			return Ok(json!({"stopped":true,"unended_runs":unended,"discarded":discarded}));
		}
		aidash_domain::tool::conductor::BREAKER_RESUME => {
			hold_card(access, run).await?;
			return resume_queue(access, f, run, &input, recovery_files, key).await;
		}
		op if aidash_domain::tool::conductor::DECISION_TOOLS.contains(&op) => {
			hold_card(access, run).await?;
			return decide(access, f, run, op, input, key).await;
		}
		_ => {}
	}
	// An answer to a Node's question is not new work for the Thread's team.
	let new_work = op == "topology_apply" || (op == "work_handoff" && input["question"].is_null());
	if new_work {
		// Work runs either in the Task Plan or in this Thread's own team, never
		// in both (#1408).
		if Box::pin(plan::has_active_entries(&mut **access.tx, run.thread_id)).await? {
			return Err(Error::ToolRefused(
				TeamToolRefusal::TaskPlanActive.refused(),
			));
		}
		if saved(access, run.thread_id)
			.await?
			.is_some_and(|team| team.runtime.stopped.is_some())
		{
			return Err(Error::ToolRefused(
				TeamToolRefusal::TeamStoppedUsePlan.refused(),
			));
		}
	}

	let call = match (op, picked) {
		("topology_apply", PlaybookChoice::Chosen(record)) => {
			TeamCall::PlaybookApply { record, legacy }
		}
		_ => TeamCall::Tool(op),
	};
	let output =
		team_operation_with_recovery_files(access, f, run, &task, call, input, recovery_files, key)
			.await?;
	if op == "topology_apply" && !output["revision"].is_null() {
		inherit_duty_mode(access, &task).await?;
	}
	Ok(output)
}

/// The team the Conductor chose for work a Duty handed to it runs in the Duty's
/// Approval Mode, as the team a Duty names does (#1659).
async fn inherit_duty_mode(access: &mut Access, task: &aidash_domain::Task) -> Result<()> {
	use crate::apps::identity::repositories::approval_preferences;
	if task.started_by_duty.is_none() {
		return Ok(());
	}
	let (tenant, subject) = (
		access.identity.tenant.clone(),
		access.identity.subject.clone(),
	);
	match approval_preferences::thread_mode(&mut **access.tx, &tenant, &subject, task.thread_id)
		.await?
	{
		Some(mode) => set_participant_mode(access, task.thread_id, mode).await,
		None => Ok(()),
	}
}

/// Take the head that [`requests::settle_call`] needs at the end of the call
/// before the call locks a team's own head. Every other writer takes them in
/// this order (ADR 0240 Section 6).
async fn hold_card(access: &mut Access, run: &Run) -> Result<()> {
	let card = requests::call_card(&mut **access.tx, run).await?;
	teams::hold_policy(access).await?;
	if !crate::apps::execution::models::CardHead::lock_ordered(&mut **access.tx, card).await? {
		return Err(Error::NotFound("The Card is gone.".into()));
	}
	Ok(())
}

/// What only the live Conductor of the Root decides (ADR 0253). A repeated call
/// answers with what the first one recorded.
async fn decide(
	access: &mut Access,
	f: &Federation,
	run: &Run,
	op: &str,
	input: Value,
	key: &str,
) -> Result<Value> {
	use aidash_domain::tool::conductor::{PILOT_DECIDE, TAINT_CONFIRM, TAINT_WAIVE};
	if let Some(result) = crate::apps::execution::models::subnodes::SubnodeOperationReceipt::replay(
		&mut **access.tx,
		&access.identity.tenant,
		run.id,
		key,
		&crate::registry::digest(&json!([run.id, op, input])),
	)
	.await?
	{
		return Ok(result);
	}
	let result = match op {
		TAINT_CONFIRM => taint::confirm(access, &f.store, run, &input).await?,
		TAINT_WAIVE => taint::waive(access, &f.store, run, &input).await?,
		PILOT_DECIDE => work_queues::pilot::decide_as_conductor(access, f, run, &input).await?,
		_ => return Err(Error::ToolRefused(CallRefusal::UnknownTool.refused())),
	};
	record_receipt(access, run, op, &input, key, result).await
}

/// The team of `run`'s Card whose queue of this name the call with `key` means.
/// Its own team and those its Task Plan started count. The name alone does not
/// choose between two of them that still work: a repeated call goes to the team
/// that answered it first, and any other call is refused with the teams that
/// share the name. A team works until the Task Plan calls it ended.
async fn queue_team(access: &mut Access, run: &Run, queue: &str, key: &str) -> Result<Saved> {
	let mut roots = plan::subnode_threads(&mut **access.tx, run.thread_id).await?;
	if !roots.contains(&run.thread_id) {
		roots.push(run.thread_id);
	}
	let mut found: Vec<(Uuid, Saved)> = Vec::new();
	for root in roots {
		let Some(state) = saved(access, root).await? else {
			continue;
		};
		if !state.state.queues.contains_key(queue) {
			continue;
		}
		if state.state.seen.contains_key(key) {
			return Ok(state);
		}
		found.push((root, state));
	}
	let works = |state: &Saved| {
		state.runtime.stopped.is_none()
			&& state.state.stopped.is_none()
			&& !state.state.queues[queue].state.stopped
			&& plan::execution_of(state) != aidash_domain::topology::task_plan::Execution::Finished
	};
	if found.iter().any(|(_, state)| works(state)) {
		found.retain(|(_, state)| works(state));
	}
	if found.len() > 1 {
		let teams: Vec<String> = found
			.iter()
			.map(
				|(team, state)| match state.state.queues[queue].state.breaker_hold() {
					Some(_) => format!("{team} (held)"),
					None => team.to_string(),
				},
			)
			.collect();
		return Err(Error::Conflict(format!(
			"Several teams have a Work Queue {queue:?}: {}. The name does not say which one you mean, so nothing was resumed. A person can resume the right one on its Card.",
			teams.join(", ")
		)));
	}
	found
		.pop()
		.map(|(_, state)| state)
		.ok_or_else(|| Error::NotFound("queue unavailable".into()))
}

/// The state of `team`, which has to be a team of `run`'s Card with this queue.
async fn named_team(access: &mut Access, run: &Run, team: Uuid, queue: &str) -> Result<Saved> {
	let own = team == run.thread_id
		|| plan::subnode_threads(&mut **access.tx, run.thread_id)
			.await?
			.contains(&team);
	let state = match own {
		true => saved(access, team).await?,
		false => None,
	};
	state
		.filter(|state| state.state.queues.contains_key(queue))
		.ok_or_else(|| Error::NotFound("queue unavailable".into()))
}

/// The Conductor resumes a Breaker Hold on one of its Work Queues (#1849). It
/// looks in its own team and in the teams its Task Plan started. A refusal, such
/// as a third hold that waits for a person or a name that two teams share, returns
/// as a result the Conductor reads rather than an error.
async fn resume_queue(
	access: &mut Access,
	f: &Federation,
	run: &Run,
	input: &Value,
	recovery_files: &work_queues::judge::storage::FetchedFiles,
	key: &str,
) -> Result<Value> {
	let queue = input["queue"]
		.as_str()
		.ok_or_else(|| Error::ToolRefused(CallRefusal::WorkQueueNameMissing.refused()))?;
	let op = aidash_domain::tool::conductor::BREAKER_RESUME;
	let signature = crate::registry::digest(&json!([run.id, op, input]));
	if let Some(output) = crate::apps::execution::models::subnodes::SubnodeOperationReceipt::replay(
		&mut **access.tx,
		&access.identity.tenant,
		run.id,
		key,
		&signature,
	)
	.await?
	{
		return Ok(output);
	}
	let call_key = key;
	let key = format!("breaker-resume:{key}");
	let refused = |reason: String| {
		let refusal = aidash_domain::coordination::Refusal::QueueResumeRefused {
			words: reason.clone(),
		};
		let mut output = refusal.receipt("refused");
		output["reason"] = json!(reason);
		Ok(output)
	};
	let mut state = match queue_team(access, run, queue, &key).await {
		Ok(state) => state,
		Err(Error::Conflict(reason)) => return refused(reason),
		Err(err) => return Err(err),
	};
	if let Some(output) = Box::pin(work_queues::image_recovery::resume(
		access,
		f,
		run,
		&state,
		queue,
		recovery_files,
		&key,
	))
	.await?
	{
		return record_receipt(access, run, op, input, call_key, output).await;
	}
	match work_queues::resume_breaker(
		&mut **access.tx,
		&mut state,
		queue,
		aidash_domain::topology::journal::LiftBy::Agent,
		key,
	)
	.await
	{
		Ok(summary) => Ok(json!({"status":"resumed","queue":summary})),
		Err(Error::Conflict(reason)) => refused(reason),
		Err(err) => Err(err),
	}
}

async fn check_task_plan(
	access: &mut Access,
	f: &Federation,
	run: &Run,
	document: &str,
) -> Result<Value> {
	let plan = match topology::task_plan::decode(document) {
		Ok(plan) => plan,
		Err(violations) => return Ok(json!({"violations":violations})),
	};
	let mut violations = topology::task_plan::validate(&plan);
	for (index, task) in plan.tasks.iter().enumerate() {
		if let Some(topology) = &task.topology {
			let (errors, _) =
				check(access, &f.store, &mut topology.clone(), Some((f, run))).await?;
			violations.extend(errors.into_iter().map(|mut violation| {
				violation.path = format!("/tasks/{index}/topology{}", violation.path);
				violation
			}));
		}
	}
	Ok(json!({"violations":violations}))
}

pub(crate) enum Handoff<'a> {
	Work {
		goal: &'a str,
		seat_instructions: BTreeMap<String, String>,
	},
	Duty {
		goal: &'a str,
		script: Option<aidash_domain::duties::scripts::Role>,
		seat_instructions: BTreeMap<String, String>,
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
		let seat_instructions = match &handoff {
			Handoff::Work {
				seat_instructions, ..
			}
			| Handoff::Duty {
				seat_instructions, ..
			} => seat_instructions,
		};
		let mut input = json!({"document":serde_json::to_string(document)?, "playbook_instructions":seat_instructions});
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
			return Err(Error::ToolRefused(
				TeamToolRefusal::TopologyNotApplied {
					words: applied.to_string(),
				}
				.refused(),
			));
		}
	}
	let goal = match handoff {
		Handoff::Work { goal, .. }
		| Handoff::Duty {
			goal, script: None, ..
		} => goal,
		Handoff::Duty {
			script: Some(_), ..
		} => {
			let mut state = saved(access, run.thread_id)
				.await?
				.ok_or(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotVisible,
				))?;
			return teams::start_script(access, f, &mut state, run, task, key).await;
		}
	};
	handoff_goal(access, f, run, task, goal, key).await
}

async fn handoff_goal(
	access: &mut Access,
	f: &Federation,
	run: &Run,
	task: &aidash_domain::Task,
	goal: &str,
	key: &str,
) -> Result<Value> {
	let handoff_key = format!("{key}:handoff");
	let instruction = format!("{}\n\nGoal: {}", task.description, goal);
	team_operation(
		access,
		f,
		run,
		task,
		TeamCall::Handoff,
		json!({"instruction":instruction}),
		&handoff_key,
	)
	.await
}

pub(super) enum TeamCall<'a> {
	/// Only an explicit Conductor apply can depart from a Playbook.
	PlaybookApply {
		record: ThreadPlaybooks,
		legacy: bool,
	},
	Tool(&'a str),
	Handoff,
}

/// Shared revision, queue-mapping, stale-reason, and request-justification
/// checks for `topology_apply`, invoked both during read-only pre-transaction
/// storage prefetch and again on commit inside
/// [`team_operation_with_recovery_files`].
async fn validate_topology_apply_against_saved(
	access: &mut Access,
	run: &Run,
	old: &Saved,
	doc: &Topology,
	input: &Value,
	same_document: bool,
	resolution: Option<&requests::resolution::Resolution>,
) -> Result<Option<Violation>> {
	if input["revision"].as_i64() != Some(old.revision) {
		return Err(Error::Conflict("The Topology revision changed.".into()));
	}
	if !same_document {
		// Report a correctable mapping error before starting any handoff.
		// sync_queues repeats this check against the locked runtime.
		if let Some(violation) = migration::queue_violation(old, doc) {
			return Ok(Some(violation));
		}
		if let Some(path) = topology::team::stale_reason(&old.document, doc) {
			return Err(Error::ToolRefused(
				TeamToolRefusal::WhyNotRewritten {
					words: path.to_string(),
				}
				.refused(),
			));
		}
		let resolved_request = resolution.is_some_and(requests::resolution::Resolution::justifies);
		if input["request"].is_null() {
			if input["migration"].is_null() && !resolved_request {
				return Err(Error::ToolRefused(
					TeamToolRefusal::RequestOrEvidenceMissing.refused(),
				));
			}
		} else if !resolution.is_some_and(requests::resolution::Resolution::request_is_id) {
			let request = input["request"]
				.as_str()
				.and_then(|v| v.parse::<Uuid>().ok())
				.ok_or_else(|| Error::ToolRefused(TeamToolRefusal::RequestMissing.refused()))?;
			if teams::request_message(access, run.thread_id, request)
				.await?
				.is_none()
			{
				return Err(Error::ToolRefused(
					TeamToolRefusal::RequestUnavailable.refused(),
				));
			}
		}
	}
	Ok(None)
}

pub(super) async fn team_operation(
	access: &mut Access,
	f: &Federation,
	run: &Run,
	task: &aidash_domain::Task,
	call: TeamCall<'_>,
	input: Value,
	key: &str,
) -> Result<Value> {
	let no_recovery_files = work_queues::judge::storage::FetchedFiles::default();
	team_operation_with_recovery_files(access, f, run, task, call, input, &no_recovery_files, key)
		.await
}

#[allow(clippy::too_many_arguments)]
async fn team_operation_with_recovery_files(
	access: &mut Access,
	f: &Federation,
	run: &Run,
	task: &aidash_domain::Task,
	call: TeamCall<'_>,
	input: Value,
	recovery_files: &work_queues::judge::storage::FetchedFiles,
	key: &str,
) -> Result<Value> {
	let op = match &call {
		TeamCall::PlaybookApply { .. } => "topology_apply",
		TeamCall::Tool(op) => *op,
		TeamCall::Handoff => "work_handoff",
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
			input["instruction"]
				.as_str()
				.ok_or_else(|| Error::Invalid("the reply needs an instruction".into()))?,
			None,
		)
		.await?;
		if let Some(state) = saved(access, run.thread_id).await?
			&& state.is_team()
		{
			// Answering a Node's question from a team waits on the whole team.
			aidash_domain::ToolOutcome::Handoff(aidash_domain::HandoffOutcome::Team {
				tasks: state
					.runtime
					.members
					.values()
					.map(|m| m.task)
					.chain(state.runtime.node_tasks.keys().copied())
					.collect(),
				wait_tasks: None,
			})
			.write_receipt(&mut output);
		}
		return record_receipt(access, run, op, &input, key, output).await;
	}
	let saved = saved(access, run.thread_id).await?;
	if op == "topology_apply" && !input["migration"].is_null() {
		let current = saved.as_ref().ok_or_else(|| {
			Error::ToolRefused(TeamToolRefusal::MigrationWithoutTopology.refused())
		})?;
		if let Some(result) = migration::replay(current, &input)? {
			return Ok(result);
		}
	}
	let mut doc = if op == "work_handoff" {
		let state = saved
			.as_ref()
			.ok_or_else(|| Error::ToolRefused(TeamToolRefusal::HandoffWithoutTeam.refused()))?;
		state.document.clone()
	} else {
		match topology::decode(input["document"].as_str().unwrap_or("")) {
			Ok(doc) => doc,
			Err(errors) => return Ok(json!({"violations":errors})),
		}
	};

	let (violations, team) = check(access, &f.store, &mut doc, Some((f, run))).await?;
	let same_document = match (op, &saved) {
		("topology_apply", Some(old)) => {
			serde_json::to_value(&doc)? == serde_json::to_value(&old.document)?
		}
		_ => false,
	};
	if op == "topology_check" {
		return Ok(migration::preview(saved.as_ref(), &input, &doc, violations));
	}
	if !violations.is_empty() {
		return Ok(json!({"violations":violations}));
	}
	// What the change resolves is checked whole before anything is applied,
	// and committed after it (ADR 0240 §3).
	let resolution = if op == "topology_apply" {
		requests::resolution::Resolution::prepare(access, run, &input, true).await?
	} else {
		None
	};
	if op == "topology_apply"
		&& let Some(old) = &saved
		&& let Some(violation) = validate_topology_apply_against_saved(
			access,
			run,
			old,
			&doc,
			&input,
			same_document,
			resolution.as_ref(),
		)
		.await?
	{
		return Ok(json!({"violations":[violation]}));
	}
	let update = if let TeamCall::PlaybookApply { mut record, legacy } = call
		&& let [reference] = record.items.as_slice()
	{
		let (_, book) = playbook_document(access, reference).await?;
		let previous = saved.as_ref().map(|team| &team.document);
		// Reapplying the same team restarts ended members in teams::conduct.
		// The Playbook still runs as written, with no departure to explain.
		if !same_document && record.as_written_item().is_some() {
			let reason = if legacy && book.tasks.len() == 1 {
				topology::team::changed_whys(previous, &doc)
					.into_values()
					.next()
					.ok_or_else(|| {
						Error::ToolRefused(TeamToolRefusal::TeamWhyNotRewritten.refused())
					})?
			} else {
				takeover_reason(&input)?.to_owned()
			};
			if book.tasks.len() > 1
				&& let Some(violation) = plan::thread_takeover_block(access, run).await?
			{
				return Ok(json!({"violations":[violation]}));
			}
			record.r#use = aidash_domain::threads::playbooks::PlaybookUse::Adapted;
			record.reasons.insert("left_as_written".into(), reason);
		}
		if let [written] = book.tasks.as_slice() {
			let mut reasons = record.reasons.clone();
			aidash_domain::playbook::retain_team_reasons(
				&mut reasons,
				&written.id,
				previous,
				Some(&doc),
			);
			let mut supplied = departure_reasons(&input)?;
			supplied.remove("left_as_written");
			reasons.extend(supplied);
			let mut report =
				aidash_domain::playbook::thread_team_departures(reference, written, &doc, &reasons);
			if legacy {
				report.use_legacy_whys(previous, &doc);
			}
			match report.checked_reasons() {
				Ok(checked) => record.reasons = checked,
				Err(violations) => return Ok(json!({"violations": violations})),
			}
		}
		Some(record)
	} else {
		None
	};
	// Every Topology runs as a team, whatever its size, so a restart hands a
	// Participant's Task Layer to its replacement the same way (#1384).
	nodes::require_idle_on_change(access, task, saved.as_ref(), &doc).await?;
	let output = teams::conduct(
		access,
		f,
		run,
		task,
		doc,
		team,
		op,
		&input,
		key,
		&[],
		entry_inputs::PlanInputsSpec::Preserve,
	)
	.await?;
	if output["revision"].is_number()
		&& let Some(record) = update
	{
		write_playbooks(access, run.thread_id, &record).await?;
	}
	match resolution {
		Some(resolution) if output["revision"].is_number() => {
			resolution
				.finish_topology_apply(access, f, run, &input, recovery_files, key, output)
				.await
		}
		_ => Ok(output),
	}
}

/// The receipt that says a [`RECORDED_CALLS`] call committed, saved in the transaction
/// of its change.
fn call_receipt_key(key: &str) -> String {
	format!("{key}:call")
}

async fn call_receipt(
	access: &mut Access,
	run: &Run,
	operation: &str,
	input: &Value,
	key: &str,
) -> Result<Option<Value>> {
	crate::apps::execution::models::subnodes::SubnodeOperationReceipt::replay(
		&mut **access.tx,
		&access.identity.tenant,
		run.id,
		&call_receipt_key(key),
		&crate::registry::digest(&json!([run.id, operation, input])),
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
