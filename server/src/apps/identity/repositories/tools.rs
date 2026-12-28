//! Tool ports keep one phase of the worker's authority through authorization and disclosure.
use crate::{
	Result as NativeResult,
	apps::identity::services::{
		access::Access,
		catalog,
		execution::{Phase, WorkerAuthority},
	},
	federation::Federation,
};
use aidash_application::{
	Result,
	ports::authorization::{
		records::ThreadRecordScope,
		tools::{AgentToolRepository, AgentToolScope},
	},
};
use aidash_domain::{
	HumanRequest, Run, RunMetadata, Task,
	external_agent::DirectionSource,
	federation::tool_lists::{OwnedRemoteToolLists, ToolList},
	nodes::{NodeAddress, registration::NodeRegistration},
	policy::Resource,
	registry::{EntityRef, Entry},
};
use async_trait::async_trait;
use serde_json::Value;
use uuid::Uuid;

pub(crate) struct AgentTools<'a> {
	pub(crate) authority: &'a WorkerAuthority,
	pub(crate) run: &'a Run,
}
struct Scope<'a> {
	remote: Option<&'a Federation>,
	access: Phase<'a>,
	run: &'a Run,
}
#[async_trait]
impl AgentToolRepository for AgentTools<'_> {
	fn is_remote(&self) -> bool {
		self.authority.remote().is_some()
	}
	fn binding_snapshot(&self) -> Option<&aidash_domain::registry::bindings::BindingSnapshot> {
		self.run.context.binding_snapshot.as_deref()
	}
	fn plugin_tools(&self) -> Option<&aidash_domain::agent_plugin::PluginTools> {
		self.run.context.plugin_tools.as_ref()
	}
	async fn lease<'a>(
		&'a self,
		outside: &'a mut aidash_application::OutsideTx,
	) -> Result<Box<dyn AgentToolScope + 'a>> {
		Ok(Box::new(Scope {
			remote: self.authority.remote(),
			access: self.authority.phase(outside).await?,
			run: self.run,
		}))
	}
	async fn replace_remote_authority(
		&self,
		outside: &mut aidash_application::OutsideTx,
	) -> Result<bool> {
		if self.authority.remote().is_none() {
			return Ok(false);
		}
		self.authority.refresh_remote(outside).await?;
		Ok(true)
	}
	async fn grant_output(
		&self,
		outside: &mut aidash_application::OutsideTx,
		task: Uuid,
	) -> Result<bool> {
		// Only the Home records what a Remote Grant's Run created there (#654).
		let Some(federation) = self.authority.remote() else {
			return Ok(false);
		};
		let home = crate::federation::Home::new(federation.clone(), self.run.clone());
		// The refresh before this call took the step's lease again. The Home must
		// not be asked while its transaction is open (ADR 0224).
		let answer: Value = self
			.authority
			.outside_transaction(outside, async |outside| {
				home.command(
					outside,
					"created_task",
					serde_json::json!({"task_id": task}),
				)
				.await
			})
			.await??;
		Ok(answer["created"] == Value::Bool(true))
	}
}
impl Scope<'_> {
	/// What this Node's people allowed this Run to use for this Run only (ADR 0139), kept on
	/// its admission. A Run without an admission, or one never answered, has none.
	async fn run_allowance(&mut self) -> NativeResult<ToolList> {
		use reinhardt::query::{
			Alias, Expr, ExprTrait as _, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
		};
		let access: &mut Access = &mut self.access;
		let stored: Option<Value> = crate::database::native::query_scalar(
			&Query::select()
				.expr(Expr::cust("COALESCE(run_tool_allowance, '[]'::jsonb)"))
				.from(Alias::new("authorization_remote_admissions"))
				.and_where(Expr::col(Alias::new("id")).eq(Expr::value(self.run.id)))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(&mut **access.tx)
		.await?;
		Ok(match stored {
			Some(value) => serde_json::from_value(value)?,
			None => ToolList::default(),
		})
	}
	/// This Node's own Node Registration of the Run's Home Node, if it has one.
	async fn home_registration(&mut self) -> Result<Option<NodeRegistration>> {
		let run = self.run.metadata();
		let Ok(home) = NodeAddress::parse(&run.home_node) else {
			return Err(aidash_application::Error::Internal(
				"the stored Home Node of a Run does not parse".into(),
			));
		};
		let access: &mut Access = &mut self.access;
		let tenant = access.identity.tenant.clone();
		Ok(
			super::node_registrations::get(access.tx.as_mut(), &tenant, run.node.as_str(), &home)
				.await?,
		)
	}
}
#[async_trait]
impl AgentToolScope for Scope<'_> {
	async fn external_agent_direction(
		&mut self,
		source: &DirectionSource,
	) -> Result<Option<String>> {
		use crate::apps::execution::{models::RunInput, repositories::operations::remote_tools};
		let access: &mut Access = &mut self.access;
		let requester = access.identity.subject.clone();
		if self.remote.is_some()
			|| !super::approval_preferences::is_person(&access.snapshot.bundle, &requester)
			|| remote_tools::is_remote_member(access.tx.as_mut(), self.run.id).await?
		{
			return Ok(None);
		}
		let id = match *source {
			DirectionSource::CorrectionRequest => {
				let thread = self.run.thread_id;
				let mut scope = crate::bootstrap::run_visibility_scope(access);
				let resource = scope.thread(thread).await?;
				scope.require(&resource, "thread.read").await?;
				let Some(task) = scope.task_record(thread, self.run.task_id).await? else {
					return Ok(None);
				};
				if task.created_by != requester || !scope.task_visible(&task).await? {
					return Ok(None);
				}
				let Some(request) =
					aidash_domain::deliverable::CorrectionRequest::from_requirements(
						&task.requirements,
					)?
				else {
					return Ok(None);
				};
				crate::apps::workspaces::repositories::corrections::source(
					access, thread, &request,
				)
				.await?;
				return Ok(Some(task.description));
			}
			DirectionSource::ThreadMessage { id } => id,
			DirectionSource::AgentInstruction => {
				return self
					.run
					.context
					.binding_snapshot
					.as_deref()
					.map(|snapshot| {
						aidash_domain::registry::AgentConfig::from_snapshot(snapshot)
							.map(|config| config.instructions)
					})
					.transpose()
					.map_err(Into::into);
			}
		};
		let tenant = access.identity.tenant.clone();
		if !RunInput::observed_requester_message(
			access.tx.as_mut(),
			&tenant,
			self.run.id,
			&requester,
			self.run.observed_input_seq,
			id,
		)
		.await?
		{
			return Ok(None);
		}
		let thread = self.run.thread_id;
		let mut scope = crate::bootstrap::run_visibility_scope(access);
		let resource = scope.thread(thread).await?;
		scope.require(&resource, "thread.read").await?;
		let Some(message) = scope.message_record(thread, id).await? else {
			return Ok(None);
		};
		if message.sender != requester
			|| message.run_id.is_some()
			|| !scope.message_visible(&message).await?
		{
			return Ok(None);
		}
		Ok(Some(message.content))
	}

	async fn subnode_allowance(
		&mut self,
	) -> Result<Option<aidash_application::ports::authorization::tools::MemberAuthority>> {
		use crate::apps::execution::models::subnodes::{SubnodeMemberRecord, SubnodeRecord};
		use reinhardt::db::orm::Model;
		let access: &mut Access = &mut self.access;
		let tenant = access.identity.tenant.clone();
		let rows = SubnodeRecord::objects()
			.filter(SubnodeRecord::field_tenant().eq(tenant.clone()))
			.filter(SubnodeRecord::field_thread_id().eq(self.run.thread_id))
			.all_with_executor(access.tx.native_mut())
			.await
			.map_err(reinhardt::core::exception::Error::from)
			.map_err(crate::Error::from)?;
		let Some(row) = rows.into_iter().next() else {
			return Ok(None);
		};
		// The Conductor owns the Subnode but is not one of its members. It keeps
		// the root authority it had before the team existed, so the member
		// lookup below is skipped for it.
		if self.run.agent_id == aidash_domain::tool::conductor::ID
			&& row.creator_run_id == self.run.id
		{
			return Ok(None);
		}
		if row.state != "active" {
			return Err(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::AuthorityChanged,
			));
		}
		let members = SubnodeMemberRecord::objects()
			.filter(SubnodeMemberRecord::field_tenant().eq(tenant))
			.filter(SubnodeMemberRecord::field_subnode_id().eq(row.id))
			.filter(SubnodeMemberRecord::field_agent_id().eq(self.run.agent_id.clone()))
			.filter(SubnodeMemberRecord::field_agent_version().eq(self.run.agent_version.clone()))
			.all_with_executor(access.tx.native_mut())
			.await
			.map_err(reinhardt::core::exception::Error::from)
			.map_err(crate::Error::from)?;
		if members.is_empty() {
			return Err(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotGranted,
			));
		}
		let mut allowance = serde_json::from_value(row.allowance.0)?;
		let mut routed = None;
		let mut tool_shape = None;
		if row.creator_agent_id == aidash_domain::tool::conductor::ID {
			let root: Option<Uuid> = crate::database::native::query_scalar(
				&Query::select()
					.column(Alias::new("card_thread_id"))
					.from(Alias::new("threads"))
					.and_where(Expr::col("id").eq(Expr::value(self.run.thread_id)))
					.to_string(PostgresQueryBuilder),
			)
			.scalar_one(&mut **access.tx)
			.await?;
			if let Some(root) = root
				&& let Some(saved) =
					crate::authorization::execution::conductor::saved(access, root).await?
			{
				check_page_image_route(
					&saved,
					self.run.task_id,
					self.run.context.binding_snapshot.as_deref(),
				)?;
				use crate::apps::workspaces::models::Thread;
				let has_named_results = Thread::objects()
					.filter(Thread::field_tenant().eq(access.identity.tenant.clone()))
					.filter(Thread::field_id().eq(root))
					.all_with_executor(access.tx.native_mut())
					.await
					.map_err(reinhardt::core::exception::Error::from)
					.map_err(crate::Error::from)?
					.into_iter()
					.next()
					.and_then(|thread| thread.card_thread_id)
					.is_some();
				(allowance, routed, tool_shape) = resolve_conducted_authority(
					&saved,
					self.run.id,
					self.run.task_id,
					allowance,
					has_named_results,
				);
				// `conductor_ask` stands beside `topology_request` only while the
				// Deployment enables Conductor Requests and the Card's Conductor
				// binding answers with `request_reply` (ADR 0240 §8).
				if let Some(tools) = routed.as_mut()
					&& tools.contains(&"topology_request")
					&& access
						.conductor_requests
						.load(std::sync::atomic::Ordering::Relaxed)
				{
					use crate::authorization::execution::conductor::requests;
					let card = requests::card_of_team(&mut **access.tx, root).await?;
					if requests::conductor_run(&mut **access.tx, card)
						.await?
						.is_some_and(|conductor| requests::binds_requests(&conductor))
					{
						tools.push(aidash_domain::topology::team::CONDUCTOR_ASK);
					}
				}
			}
		}
		Ok(Some(
			aidash_application::ports::authorization::tools::MemberAuthority {
				allowance,
				routed,
				tool_shape,
				conducted: row.creator_agent_id == aidash_domain::tool::conductor::ID,
			},
		))
	}
	async fn finish(self: Box<Self>, result: Result<()>) -> Result<()> {
		self.access
			.finish(result.map_err(crate::Error::from))
			.await
			.map_err(Into::into)
	}
	async fn remote_tool_lists(&mut self) -> Result<Option<OwnedRemoteToolLists>> {
		if self.remote.is_none() {
			// A Subnode member runs here as a Run of its own, but answers to the lists of the Run
			// that created its Subnode (ADR 0110), whose admission and Node Registration hold them.
			use crate::apps::execution::repositories::operations::remote_tools;
			let access: &mut Access = &mut self.access;
			let bound = remote_tools::bounding_run(access.tx.as_mut(), self.run.id).await?;
			return Ok(remote_tools::lists(access.tx.as_mut(), bound).await?);
		}
		// Whether the Home is another Tenant's Node is this Node's own knowledge: only then
		// does it hold a Node Registration of it. A description without a Request never
		// turns another Tenant's Home into a same-Tenant one; it asks for nothing instead.
		let request = self.access.home_tool_request.clone();
		let Some(registration) = self.home_registration().await? else {
			// A Home of this Tenant needs no registration and sends no Request.
			return match request {
				None => Ok(None),
				// A Home that asks for tools but that no registration names is not accepted.
				Some(_) => Err(aidash_application::Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotGranted,
				)),
			};
		};
		Ok(Some(OwnedRemoteToolLists {
			request: request.map(|request| request.tools).unwrap_or_default(),
			allowance: registration.tool_allowance,
			block: registration.tool_block,
			// The Home's Run-only answers already travel inside its Request; only the
			// receiving Node's own are read here.
			run_request: ToolList::default(),
			run_allowance: self.run_allowance().await?,
		}))
	}
	async fn remote_tool_block(&mut self) -> Result<Option<ToolList>> {
		Ok(self
			.home_registration()
			.await?
			.map(|registration| registration.tool_block))
	}
	fn context(&self) -> &Value {
		&self.access.context
	}
	fn subjects(&self) -> &[String] {
		&self.access.subjects
	}
	fn resource(&self, kind: &str, id: &str, attributes: Value) -> Resource {
		aidash_application::authorization::lease::resource(
			&self.access.identity.tenant,
			&self.access.context,
			kind,
			id,
			attributes,
		)
	}
	async fn catalog(&mut self, reference: &EntityRef, action: &str, tool: &str) -> Result<Entry> {
		catalog::tool_entry(&mut self.access, reference, action, tool)
			.await
			.map_err(Into::into)
	}
	async fn require_effect_approval(&mut self, reference: &EntityRef) -> Result<()> {
		let access: &mut Access = &mut self.access;
		let node = access.catalog_node().await?;
		super::catalog_approvals::require_current(
			&mut access.tx,
			&access.identity.tenant,
			&node,
			reference,
		)
		.await
		.map_err(Into::into)
	}
	async fn require(&mut self, resource: &Resource, action: &str) -> Result<()> {
		self.access
			.require(resource, action)
			.await
			.map_err(Into::into)
	}
	async fn explicitly_denied(&mut self, resource: &Resource, action: &str) -> Result<bool> {
		let access: &Access = &self.access;
		for subject in access.subjects.clone() {
			let input = access.evaluation(&subject, resource, action);
			let bundle = &access.snapshot.bundle;
			if Access::policy_explicit_deny(bundle, &bundle.evaluate(&input)) {
				return Ok(true);
			}
		}
		Ok(false)
	}
	async fn task_read(
		&mut self,
		task: Uuid,
		delegating_run: Option<&RunMetadata>,
	) -> Result<Task> {
		let access: &mut Access = &mut self.access;
		match delegating_run {
			Some(run) => access.delegation_task_read(task, run).await,
			None => access.task_read(task).await,
		}
		.map_err(Into::into)
	}
	async fn task_resource(&mut self, task: &Task) -> Result<Resource> {
		self.access.task_resource(task).await.map_err(Into::into)
	}
	async fn memory_resource(&mut self, run: &RunMetadata) -> Result<Resource> {
		self.access
			.memory_resource(run.clone())
			.await
			.map_err(Into::into)
	}
	async fn human_request(&mut self, run: &RunMetadata, id: Uuid) -> Result<Option<HumanRequest>> {
		let access: &mut Access = &mut self.access;
		// A member's addressed question is stored on its top-level Card. The
		// immutable Run id binds the question even across that Thread boundary.
		let result: Option<HumanRequest> = crate::database::query_as(
			&Query::select()
				.column(ColumnRef::Asterisk)
				.from(Alias::new("human_requests"))
				.and_where(Expr::col("id").eq(Expr::value(id)))
				.and_where(Expr::col("run_id").eq(Expr::value(run.id)))
				.and_where(
					Expr::col("thread_id")
						.eq(Expr::value(run.thread_id))
						.or(Expr::col("participant_recipient").is_not_null()),
				)
				.to_string(PostgresQueryBuilder),
		)
		.fetch_optional(&mut **access.tx)
		.await?;
		Ok(result)
	}
	async fn human_resource(&mut self, request: &HumanRequest) -> Result<Resource> {
		self.access
			.human_resource(request)
			.await
			.map_err(Into::into)
	}
}

use reinhardt::query::{
	Alias, ColumnRef, Expr, ExprTrait as _, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
};

fn union_tool_shape(
	acc: &mut aidash_domain::topology::team::TeamToolShape,
	next: aidash_domain::topology::team::TeamToolShape,
) {
	acc.can_be_asked |= next.can_be_asked;
	acc.can_reach_node |= next.can_reach_node;
	acc.confirms_named_result |= next.confirms_named_result;
	acc.closes_controlled_loop |= next.closes_controlled_loop;
}

fn draining_member_tools(
	saved: &crate::authorization::execution::conductor::Saved,
	id: &str,
	has_named_results: bool,
) -> (
	Vec<&'static str>,
	aidash_domain::topology::team::TeamToolShape,
) {
	use crate::authorization::execution::conductor::work_queues::ItemPhase;
	let mut tools = Vec::new();
	let mut shape = aidash_domain::topology::team::TeamToolShape::default();
	let mut found_pinned = false;
	for queue_rt in saved.runtime.queues.values() {
		for exec in queue_rt.executions.values() {
			if matches!(exec.phase, ItemPhase::Failed | ItemPhase::Cancelled) {
				continue;
			}
			let Some(doc) = exec.pinned_document() else {
				continue;
			};
			if !doc.participants.iter().any(|p| p.id() == id) {
				continue;
			}
			found_pinned = true;
			for tool in aidash_domain::topology::team::tools(doc, id) {
				if tool != "queue_enqueue" && !tools.contains(&tool) {
					tools.push(tool);
				}
			}
			union_tool_shape(
				&mut shape,
				aidash_domain::topology::team::tool_shape(doc, id, has_named_results),
			);
		}
	}
	if !found_pinned {
		for tool in aidash_domain::topology::team::tools(&saved.document, id) {
			if tool != "queue_enqueue" && !tools.contains(&tool) {
				tools.push(tool);
			}
		}
		shape = if saved.document.participants.iter().any(|p| p.id() == id) {
			aidash_domain::topology::team::tool_shape(&saved.document, id, has_named_results)
		} else {
			aidash_domain::topology::team::TeamToolShape::full()
		};
	}
	(tools, shape)
}

// The route may expire while this attempt waits. Use the actual Run's
// snapshot and the attempt's pin, never the latest topology or catalog.
fn check_page_image_route(
	saved: &crate::authorization::execution::conductor::Saved,
	task: Uuid,
	snapshot: Option<&aidash_domain::registry::bindings::BindingSnapshot>,
) -> Result<()> {
	use crate::authorization::execution::conductor::work_queues::participant_location;

	if let Some((queue, item, participant)) = participant_location(&saved.runtime, task)
		&& saved.runtime.queues[&queue].executions[&item]
			.evidence_requirements()
			.iter()
			.any(|requirement| requirement.page_image_readers().contains(&participant))
		&& !snapshot.is_some_and(|binding| binding.model_reads_page_images())
	{
		return Err(aidash_application::Error::MediaRouteUnavailable {
			model: snapshot
				.and_then(|binding| binding.model())
				.map_or(participant, |model| model.model_id),
			candidates: Vec::new(),
		});
	}
	Ok(())
}

fn resolve_conducted_authority(
	saved: &crate::authorization::execution::conductor::Saved,
	run_id: Uuid,
	task_id: Uuid,
	fallback: aidash_domain::subnodes::Allowance,
	has_named_results: bool,
) -> (
	aidash_domain::subnodes::Allowance,
	Option<Vec<&'static str>>,
	Option<aidash_domain::topology::team::TeamToolShape>,
) {
	if let Some((id, member)) = saved
		.runtime
		.members
		.iter()
		.find(|(_, m)| m.run == Some(run_id) && m.task == task_id)
	{
		let mut shape =
			aidash_domain::topology::team::tool_shape(&saved.document, id, has_named_results);
		shape.can_be_asked |= saved.runtime.work.has_open_ask(id);
		return (
			member.allowance.clone(),
			Some(aidash_domain::topology::team::tools(&saved.document, id)),
			Some(shape),
		);
	}
	if let Some((id, member)) = saved
		.runtime
		.draining_members
		.iter()
		.find(|(_, m)| m.run == Some(run_id) && m.task == task_id)
	{
		let (tools, mut shape) = draining_member_tools(saved, id, has_named_results);
		shape.can_be_asked |= saved.runtime.work.has_open_ask(id);
		return (member.allowance.clone(), Some(tools), Some(shape));
	}
	if let Some(producer) = saved.follow_up_producer_for_task(task_id) {
		let allowance = saved
			.runtime
			.allowances
			.get(producer)
			.cloned()
			.unwrap_or(fallback);
		// Delivery Follow-up Tasks run short-lived without nested follow-ups,
		// queue enqueues, or team routing tools (ADR 0274).
		return (allowance, Some(vec!["task_outcome"]), None);
	}
	if let Some(id) = crate::authorization::execution::conductor::work_queues::participant_for_task(
		&saved.runtime,
		task_id,
	) {
		let allowance = saved
			.runtime
			.allowances
			.get(&id)
			.cloned()
			.unwrap_or(fallback);
		// Re-check today's allowance above, but use the routes this item
		// was admitted with. A new revision governs only new items.
		let doc = crate::authorization::execution::conductor::work_queues::pinned_document_for_task(
			saved, task_id,
		);
		let mut tools = aidash_domain::topology::team::tools(doc, &id);
		let mut has_open_ask = false;
		if let Some((queue, item, _)) =
			crate::authorization::execution::conductor::work_queues::participant_location(
				&saved.runtime,
				task_id,
			) {
			let exec = &saved.runtime.queues[&queue].executions[&item];
			if exec.evidence_requirements().iter().any(|r| {
				matches!(
					r,
					aidash_domain::topology::EvidenceRequirement::IndependentReading {
						participants,
						..
					} if participants.contains(&id)
				)
			}) && !tools.contains(&"work_return")
			{
				tools.push("work_return");
			}
			// Check the exact Work Queue item's own Work (never Card-level Work or another item).
			has_open_ask = exec.work.has_open_ask(&id);
		}
		if has_open_ask && !tools.contains(&"work_return") {
			tools.push("work_return");
		}
		tools.retain(|&tool| tool != "queue_enqueue");
		// Routed tools replace the default Subnode coordination set. The
		// Participant still declares its own outcome, including could_not.
		tools.push("task_outcome");
		let mut shape = aidash_domain::topology::team::tool_shape(doc, &id, has_named_results);
		shape.can_be_asked |= has_open_ask;
		return (allowance, Some(tools), Some(shape));
	}
	(fallback, None, None)
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::authorization::execution::conductor::{
		Saved,
		work_queues::{
			ItemExecution, ItemParticipant, ItemParticipantKind, ItemParticipantStatus, ItemPhase,
			WorkQueueRuntime, fixtures,
		},
	};
	use aidash_domain::{
		subnodes::Allowance,
		topology::{
			Topology,
			team::{QueuedSlot, queued_slots},
		},
	};
	use serde_json::json;
	use std::collections::{BTreeMap, BTreeSet};

	fn allowance(tools: &[&str], secrets: &[&str]) -> Allowance {
		Allowance {
			tools: tools.iter().map(|s| (*s).to_owned()).collect(),
			secrets: secrets.iter().map(|s| (*s).to_owned()).collect(),
		}
	}

	fn agent(id: &str, why: &str) -> aidash_domain::topology::Participant {
		aidash_domain::topology::Participant::Agent {
			id: id.into(),
			agent: format!("{id}@1.0.0"),
			why: why.into(),
			model: None,
		}
	}

	fn pass(id: &str, from: &str, to: &str) -> aidash_domain::topology::Thread {
		aidash_domain::topology::Thread {
			id: id.into(),
			participants: vec![from.into(), to.into()],
			writers: vec![from.into()],
			ask: vec![],
			pass: vec![[from.into(), to.into()]],
			back: vec![],
			wake: None,
			why: format!("{from} sends the page to {to}."),
		}
	}

	fn doc_v1() -> Topology {
		let mut doc = doc_v2();
		doc.participants.extend([
			agent("reviewer", "Review the transcription."),
			agent("collector", "Collect reviewed pages."),
		]);
		doc.threads = vec![
			pass("intake", "feeder", "reader"),
			aidash_domain::topology::Thread {
				id: "internal_review".into(),
				participants: vec!["reader".into(), "reviewer".into()],
				writers: vec!["reader".into(), "reviewer".into()],
				ask: vec![["reader".into(), "reviewer".into()]],
				pass: vec![],
				back: vec![],
				wake: None,
				why: "The reader asks the reviewer inside the item.".into(),
			},
			pass("out", "reader", "collector"),
			pass("downstream", "collector", "sink"),
		];
		doc.load_balancing[0].members.push("reviewer".into());
		doc.load_balancing[0].completion_criteria = "Read and review the page.".into();
		doc
	}

	fn doc_v2() -> Topology {
		Topology {
			participants: vec![
				agent("feeder", "Submit pages."),
				agent("reader", "Read a page."),
				agent("sink", "Accept the output."),
			],
			threads: vec![
				pass("intake", "feeder", "reader"),
				pass("out", "reader", "sink"),
			],
			load_balancing: vec![aidash_domain::topology::LoadBalancing {
				acceptance: None,
				queue: "pages".into(),
				members: vec!["reader".into()],
				source: None,
				scaling: None,
				completion_criteria: "Read the page.".into(),
				evidence_requirements: vec![],
				why: "Process pages independently.".into(),
				fold_verification: None,
			}],
			duties: vec![],
			entry_points: vec!["feeder".into()],
			exit_points: vec!["sink".into()],
			why_entry_exit: "The feeder submits pages and the sink accepts the output.".into(),
		}
	}

	fn saved_from(doc: Topology, revision: i64) -> Saved {
		serde_json::from_value(json!({
			"document": doc,
			"revision": revision,
			"subnode": null,
		}))
		.unwrap()
	}

	#[test]
	fn draining_member_retains_allowance_and_pinned_routes_even_after_item_completes() {
		let v1 = doc_v1();
		let v2 = doc_v2();
		let mut saved = saved_from(v2.clone(), 2);

		let collector_task = Uuid::new_v4();
		let collector_run = Uuid::new_v4();
		let collector_allowance = allowance(&["ocr_export"], &["secret_a"]);
		let collector_member: crate::authorization::execution::conductor::teams::Member =
			serde_json::from_value(json!({
				"task": collector_task,
				"run": collector_run,
				"allowance": collector_allowance,
				"agent": {"id": "collector", "version": "1.0.0"},
			}))
			.unwrap();
		saved
			.runtime
			.draining_members
			.insert("collector".into(), collector_member);

		let slot: QueuedSlot = queued_slots(&v2).into_iter().next().unwrap();
		let mut q_rt = WorkQueueRuntime::new("pages", Some(2), slot);
		let mut exec = ItemExecution::new("p1", BTreeSet::from(["reader".into()]));
		fixtures::start(&mut exec, fixtures::pin(&v1));
		exec.phase = ItemPhase::Completed;
		q_rt.executions.insert("p1".into(), exec);
		saved.runtime.queues.insert("pages".into(), q_rt);

		let (resolved_allowance, routed, _) = resolve_conducted_authority(
			&saved,
			collector_run,
			collector_task,
			Allowance::default(),
			false,
		);
		assert_eq!(resolved_allowance, collector_allowance);
		let tools = routed.expect("draining member gets routed tools");
		assert!(tools.contains(&"pass"));
		assert!(tools.contains(&"work_return"));
		assert!(!tools.contains(&"queue_enqueue"));
	}

	#[test]
	fn draining_member_replaced_with_same_id_keeps_its_own_allowance_and_pinned_routes() {
		let v1 = doc_v1();
		let v2 = doc_v2();
		let mut saved = saved_from(v2.clone(), 2);

		let old_task = Uuid::new_v4();
		let old_run = Uuid::new_v4();
		let old_allowance = allowance(&["old_tool"], &["old_secret"]);
		let new_task = Uuid::new_v4();
		let new_run = Uuid::new_v4();
		let new_allowance = allowance(&["new_tool"], &[]);

		saved.runtime.members.insert(
			"collector".into(),
			serde_json::from_value(json!({
				"task": new_task,
				"run": new_run,
				"allowance": new_allowance,
				"agent": {"id": "collector", "version": "2.0.0"},
			}))
			.unwrap(),
		);
		saved.runtime.draining_members.insert(
			"collector".into(),
			serde_json::from_value(json!({
				"task": old_task,
				"run": old_run,
				"allowance": old_allowance,
				"agent": {"id": "collector", "version": "1.0.0"},
			}))
			.unwrap(),
		);
		saved
			.runtime
			.allowances
			.insert("collector".into(), new_allowance.clone());

		let slot: QueuedSlot = queued_slots(&v2).into_iter().next().unwrap();
		let mut q_rt = WorkQueueRuntime::new("pages", Some(2), slot);
		let mut exec = ItemExecution::new("p1", BTreeSet::from(["reader".into()]));
		fixtures::start(&mut exec, fixtures::pin(&v1));
		exec.phase = ItemPhase::Running;
		q_rt.executions.insert("p1".into(), exec);
		saved.runtime.queues.insert("pages".into(), q_rt);

		let (resolved_allowance, routed, _) =
			resolve_conducted_authority(&saved, old_run, old_task, Allowance::default(), false);
		assert_eq!(resolved_allowance, old_allowance);
		let tools = routed.expect("draining member gets pinned tools");
		assert!(tools.contains(&"pass"));
		assert!(tools.contains(&"work_return"));

		let (current_allowance, _, _) =
			resolve_conducted_authority(&saved, new_run, new_task, Allowance::default(), false);
		assert_eq!(current_allowance, new_allowance);
	}

	#[test]
	fn queued_participant_uses_pinned_routes_and_current_allowance_without_queue_enqueue() {
		let v1 = doc_v1();
		let v2 = doc_v2();
		let mut saved = saved_from(v2.clone(), 2);

		let reader_task = Uuid::new_v4();
		let reader_run = Uuid::new_v4();
		let revoked_allowance = allowance(&["read_only"], &[]);
		saved
			.runtime
			.allowances
			.insert("reader".into(), revoked_allowance.clone());

		let slot: QueuedSlot = queued_slots(&v2).into_iter().next().unwrap();
		let mut q_rt = WorkQueueRuntime::new("pages", Some(2), slot);
		let mut exec = ItemExecution::new("p1", BTreeSet::from(["reader".into()]));
		let mut pin = fixtures::pin(&v1);
		pin.evidence_requirements.push(
			serde_json::from_value(serde_json::json!({
				"kind":"page_image","participant":"reader","page":1,
				"source":{"kind":"drive","node":"able-oak-abcd1234","path":"books/book.pdf"}
			}))
			.unwrap(),
		);
		fixtures::start(&mut exec, pin);
		exec.phase = ItemPhase::Running;
		exec.participants = BTreeMap::from([(
			"reader".into(),
			ItemParticipant {
				name: "reader".into(),
				kind: ItemParticipantKind::Agent,
				task: reader_task,
				run: Some(reader_run),
				status: ItemParticipantStatus::Working,
				attempts: 1,
				wait_reason: None,
				role_prompt: None,
				external_agent: None,
			},
		)]);
		q_rt.executions.insert("p1".into(), exec);
		saved.runtime.queues.insert("pages".into(), q_rt);

		assert!(matches!(
			check_page_image_route(&saved, reader_task, None),
			Err(aidash_application::Error::MediaRouteUnavailable { .. })
		));
		check_page_image_route(&saved, Uuid::new_v4(), None).unwrap();
		let (resolved_allowance, routed, _) = resolve_conducted_authority(
			&saved,
			reader_run,
			reader_task,
			Allowance::default(),
			false,
		);
		assert_eq!(resolved_allowance, revoked_allowance);
		let tools = routed.expect("queued participant gets pinned routed tools");
		// In v1, reader has ask to reviewer; in v2, ask was removed.
		assert!(tools.contains(&"task_outcome"));
		assert!(tools.contains(&"ask"));
		assert!(tools.contains(&"pass"));
		assert!(!tools.contains(&"queue_enqueue"));
	}

	#[test]
	fn resolve_conducted_authority_grants_delivery_and_wave_tools_to_members_draining_and_queued_recipients()
	 {
		let doc = Topology {
			participants: vec![
				agent("feeder", "Submit wave items."),
				agent("reader", "Read an item in q1."),
				agent("q2_reviewer", "Review q1 deliveries inside q2."),
				agent("collector", "Collect final outputs."),
			],
			threads: vec![
				pass("intake", "feeder", "reader"),
				pass("q1_to_q2", "reader", "q2_reviewer"),
				pass("out", "q2_reviewer", "collector"),
			],
			load_balancing: vec![
				aidash_domain::topology::LoadBalancing {
					acceptance: None,
					queue: "q1".into(),
					members: vec!["reader".into()],
					source: None,
					scaling: None,
					completion_criteria: "Read item.".into(),
					evidence_requirements: vec![],
					why: "Scale q1.".into(),
					fold_verification: None,
				},
				aidash_domain::topology::LoadBalancing {
					acceptance: None,
					queue: "q2".into(),
					members: vec!["q2_reviewer".into()],
					source: None,
					scaling: None,
					completion_criteria: "Review item.".into(),
					evidence_requirements: vec![],
					why: "Scale q2.".into(),
					fold_verification: None,
				},
			],
			duties: vec![],
			entry_points: vec!["feeder".into()],
			exit_points: vec!["collector".into()],
			why_entry_exit: "feeder feeds q1, q1 delivers to q2, q2 delivers to collector.".into(),
		};

		let mut saved = saved_from(doc.clone(), 1);
		let feeder_task = Uuid::new_v4();
		let feeder_run = Uuid::new_v4();
		saved.runtime.members.insert(
			"feeder".into(),
			serde_json::from_value(json!({
				"task": feeder_task,
				"run": feeder_run,
				"allowance": allowance(&[], &[]),
				"agent": {"id": "feeder", "version": "1.0.0"},
			}))
			.unwrap(),
		);
		let collector_task = Uuid::new_v4();
		let collector_run = Uuid::new_v4();
		saved.runtime.draining_members.insert(
			"collector".into(),
			serde_json::from_value(json!({
				"task": collector_task,
				"run": collector_run,
				"allowance": allowance(&[], &[]),
				"agent": {"id": "collector", "version": "1.0.0"},
			}))
			.unwrap(),
		);

		let q2_task = Uuid::new_v4();
		let q2_run = Uuid::new_v4();
		let slot2: QueuedSlot = queued_slots(&doc)
			.into_iter()
			.find(|slot| slot.queue == "q2")
			.unwrap();
		let mut q2_rt = WorkQueueRuntime::new("q2", Some(2), slot2);
		let mut exec = ItemExecution::new("p1", BTreeSet::from(["q2_reviewer".into()]));
		fixtures::start(&mut exec, fixtures::pin(&doc));
		exec.phase = ItemPhase::Running;
		exec.participants = BTreeMap::from([(
			"q2_reviewer".into(),
			ItemParticipant {
				name: "q2_reviewer".into(),
				kind: ItemParticipantKind::Agent,
				task: q2_task,
				run: Some(q2_run),
				status: ItemParticipantStatus::Working,
				attempts: 1,
				wait_reason: None,
				role_prompt: None,
				external_agent: None,
			},
		)]);
		q2_rt.executions.insert("p1".into(), exec);
		saved.runtime.queues.insert("q2".into(), q2_rt);

		let (_, feeder_tools, feeder_shape) = resolve_conducted_authority(
			&saved,
			feeder_run,
			feeder_task,
			Allowance::default(),
			true,
		);
		let feeder_tools = feeder_tools.unwrap();
		assert!(feeder_tools.contains(&"queue_enqueue"));
		assert!(feeder_tools.contains(&"queue_wave_read"));
		assert!(!feeder_tools.contains(&"queue_delivery_read"));
		assert!(!feeder_tools.contains(&"queue_delivery_decide"));
		assert_eq!(
			feeder_shape,
			Some(aidash_domain::topology::team::TeamToolShape::default())
		);

		let (_, q2_tools, _) =
			resolve_conducted_authority(&saved, q2_run, q2_task, Allowance::default(), true);
		let q2_tools = q2_tools.unwrap();
		assert!(q2_tools.contains(&"queue_delivery_read"));
		assert!(q2_tools.contains(&"queue_delivery_decide"));
		assert!(!q2_tools.contains(&"queue_wave_read"));
		assert!(!q2_tools.contains(&"queue_enqueue"));

		let (_, collector_tools, collector_shape) = resolve_conducted_authority(
			&saved,
			collector_run,
			collector_task,
			Allowance::default(),
			true,
		);
		let collector_tools = collector_tools.unwrap();
		assert!(collector_tools.contains(&"queue_delivery_read"));
		assert!(collector_tools.contains(&"queue_delivery_decide"));
		assert!(!collector_tools.contains(&"queue_wave_read"));
		assert!(!collector_tools.contains(&"queue_enqueue"));
		assert!(collector_shape.unwrap().confirms_named_result);
	}

	#[test]
	fn resolve_conducted_authority_retains_request_id_for_migrated_open_asks() {
		use aidash_domain::topology::{
			ALL_PARTICIPANTS,
			migration::{Destination, Mapping, Plan},
			parse,
			team::Work,
		};

		let before = parse(
			&json!({
				"participants": [
					{"id": "entry_a", "agent": "worker@1", "why": "first asker"},
					{"id": "entry_b", "agent": "worker@1", "why": "second asker"},
					{"id": "specialist", "agent": "worker@1", "why": "initial ask target"}
				],
				"threads": [
					{
						"id": "ask_a",
						"participants": ["entry_a", "specialist"],
						"writers": ["entry_a"],
						"ask": [["entry_a", "specialist"]],
						"pass": [],
						"why": "entry_a asks specialist."
					},
					{
						"id": "ask_b",
						"participants": ["entry_b", "specialist"],
						"writers": ["entry_b"],
						"ask": [["entry_b", "specialist"]],
						"pass": [],
						"why": "entry_b asks specialist."
					}
				],
				"entry_points": ["entry_a", "entry_b"],
				"exit_points": ["entry_a", "entry_b"],
				"why_entry_exit": "standard"
			})
			.to_string(),
			&ALL_PARTICIPANTS,
		)
		.unwrap();

		let mut work = Work::default();
		work.handoff(&before, "Start work").unwrap();
		work.ask_request(
			&before,
			"entry_a",
			"ask_a",
			"specialist",
			"Question A",
			"req-a",
		)
		.unwrap();
		work.ask_request(
			&before,
			"entry_b",
			"ask_b",
			"specialist",
			"Question B",
			"req-b",
		)
		.unwrap();
		let specialist_pieces: Vec<String> = work
			.pieces()
			.into_iter()
			.filter(|piece| piece.holder == "specialist")
			.map(|piece| piece.id)
			.collect();
		assert_eq!(specialist_pieces.len(), 2);

		// Post-migration Topology adds `migrated_holder` with NO incoming Ask or Pass route,
		// while retaining the original Ask Threads for the two open Ask pieces (ADR 0213).
		let after = parse(
			&json!({
				"participants": [
					{"id": "entry_a", "agent": "worker@1", "why": "first asker"},
					{"id": "entry_b", "agent": "worker@1", "why": "second asker"},
					{"id": "specialist", "agent": "worker@1", "why": "original target"},
					{"id": "migrated_holder", "agent": "worker@1", "why": "receives migrated asks"}
				],
				"threads": [
					{
						"id": "ask_a",
						"participants": ["entry_a", "specialist"],
						"writers": ["entry_a"],
						"ask": [["entry_a", "specialist"]],
						"pass": [],
						"why": "retained ask thread a."
					},
					{
						"id": "ask_b",
						"participants": ["entry_b", "specialist"],
						"writers": ["entry_b"],
						"ask": [["entry_b", "specialist"]],
						"pass": [],
						"why": "retained ask thread b."
					}
				],
				"entry_points": ["entry_a", "entry_b", "migrated_holder"],
				"exit_points": ["entry_a", "entry_b", "migrated_holder"],
				"why_entry_exit": "standard"
			})
			.to_string(),
			&ALL_PARTICIPANTS,
		)
		.unwrap();

		work.migrate(
			&after,
			&Plan {
				id: "mig-asks".into(),
				reason: "Move open asks".into(),
				evidence: "test".into(),
				mappings: specialist_pieces
					.iter()
					.map(|source| Mapping {
						sources: vec![source.clone()],
						select_holder: None,
						destinations: vec![Destination {
							holder: "migrated_holder".into(),
							instruction: "Answer migrated ask".into(),
							units: vec![],
						}],
						units: vec![],
						overlap_reason: None,
						retire_reason: None,
					})
					.collect(),
			},
		)
		.unwrap();

		// Topology alone reports `can_be_asked = false`, but live Work still holds both open Asks.
		assert!(
			!aidash_domain::topology::team::tool_shape(&after, "migrated_holder", false)
				.can_be_asked
		);
		assert!(work.has_open_ask("migrated_holder"));

		let holder_run = Uuid::new_v4();
		let holder_task = Uuid::new_v4();
		let mut saved: Saved = serde_json::from_value(json!({
			"document": after,
			"revision": 2,
			"subnode": null,
			"runtime": {
				"members": {
					"migrated_holder": {
						"task": holder_task,
						"run": holder_run,
						"allowance": allowance(&[], &[]),
						"agent": {"id": "worker", "version": "1.0.0"}
					}
				},
				"links": {},
				"work": work
			}
		}))
		.unwrap();

		let (_, routed, shape) = resolve_conducted_authority(
			&saved,
			holder_run,
			holder_task,
			Allowance::default(),
			false,
		);
		assert!(routed.unwrap().contains(&"work_return"));
		let shape = shape.unwrap();
		assert!(
			shape.can_be_asked,
			"migrated holder with open keyed Asks must keep can_be_asked"
		);

		let builtins = aidash_application::tools::builtins();
		let narrowed = aidash_application::tools::narrow_team_specification(
			builtins["work_return"].specification(),
			Some(shape),
		);
		assert!(
			narrowed.parameters["properties"]
				.get("request_id")
				.is_some(),
			"narrowed work_return must retain request_id for migrated keyed Asks: {}",
			narrowed.parameters
		);

		// Confirm both migrated keyed Asks answer distinctly through Work::answer_request.
		assert!(
			saved
				.runtime
				.work
				.answer_request(&saved.document, "migrated_holder", "req-a", "Answer A")
				.is_ok()
		);
		assert!(
			saved
				.runtime
				.work
				.answer_request(&saved.document, "migrated_holder", "req-b", "Answer B")
				.is_ok()
		);
		assert!(!saved.runtime.work.has_open_ask("migrated_holder"));
	}

	#[test]
	fn resolve_conducted_authority_scopes_migrated_ask_to_exact_work_queue_item() {
		use aidash_domain::topology::{
			ALL_PARTICIPANTS,
			migration::{Destination, Mapping, Plan},
			parse,
			team::Work,
		};

		let before_item = parse(
			&json!({
				"participants": [
					{"id": "feeder", "agent": "worker@1", "why": "submits items"},
					{"id": "q_entry_a", "agent": "worker@1", "why": "first queue entry"},
					{"id": "q_entry_b", "agent": "worker@1", "why": "second queue entry"},
					{"id": "q_target", "agent": "worker@1", "why": "queue ask target"},
					{"id": "collector", "agent": "worker@1", "why": "collects outputs"}
				],
				"threads": [
					{
						"id": "intake_1",
						"participants": ["feeder", "q_entry_a"],
						"writers": ["feeder"],
						"pass": [["feeder", "q_entry_a"]],
						"ask": [],
						"why": "submit into queue."
					},
					{
						"id": "intake_2",
						"participants": ["feeder", "q_entry_b"],
						"writers": ["feeder"],
						"pass": [["feeder", "q_entry_b"]],
						"ask": [],
						"why": "submit into queue."
					},
					{
						"id": "item_ask_a",
						"participants": ["q_entry_a", "q_target"],
						"writers": ["q_entry_a"],
						"ask": [["q_entry_a", "q_target"]],
						"pass": [],
						"why": "q_entry_a asks q_target."
					},
					{
						"id": "item_ask_b",
						"participants": ["q_entry_b", "q_target"],
						"writers": ["q_entry_b"],
						"ask": [["q_entry_b", "q_target"]],
						"pass": [],
						"why": "q_entry_b asks q_target."
					},
					{
						"id": "out_1",
						"participants": ["q_entry_a", "collector"],
						"writers": ["q_entry_a"],
						"pass": [["q_entry_a", "collector"]],
						"ask": [],
						"why": "finish item."
					},
					{
						"id": "out_2",
						"participants": ["q_entry_b", "collector"],
						"writers": ["q_entry_b"],
						"pass": [["q_entry_b", "collector"]],
						"ask": [],
						"why": "finish item."
					}
				],
				"load_balancing": [{
					"queue": "items",
					"members": ["q_entry_a", "q_entry_b", "q_target"],
					"completion_criteria": "Finish item.",
					"why": "Process each research item independently."
				}],
				"entry_points": ["feeder"],
				"exit_points": ["collector"],
				"why_entry_exit": "standard"
			})
			.to_string(),
			&ALL_PARTICIPANTS,
		)
		.unwrap();

		let after_item = parse(
			&json!({
				"participants": [
					{"id": "feeder", "agent": "worker@1", "why": "submits items"},
					{"id": "q_entry_a", "agent": "worker@1", "why": "first queue entry"},
					{"id": "q_entry_b", "agent": "worker@1", "why": "second queue entry"},
					{"id": "q_target", "agent": "worker@1", "why": "original target"},
					{"id": "migrated_seat", "agent": "worker@1", "why": "successor holder"},
					{"id": "collector", "agent": "worker@1", "why": "collects outputs"}
				],
				"threads": [
					{
						"id": "intake_1",
						"participants": ["feeder", "q_entry_a"],
						"writers": ["feeder"],
						"pass": [["feeder", "q_entry_a"]],
						"ask": [],
						"why": "submit into queue."
					},
					{
						"id": "intake_2",
						"participants": ["feeder", "q_entry_b"],
						"writers": ["feeder"],
						"pass": [["feeder", "q_entry_b"]],
						"ask": [],
						"why": "submit into queue."
					},
					{
						"id": "intake_3",
						"participants": ["feeder", "migrated_seat"],
						"writers": ["feeder"],
						"pass": [["feeder", "migrated_seat"]],
						"ask": [],
						"why": "submit into queue."
					},
					{
						"id": "item_ask_a",
						"participants": ["q_entry_a", "q_target"],
						"writers": ["q_entry_a"],
						"ask": [["q_entry_a", "q_target"]],
						"pass": [],
						"why": "retained ask thread a."
					},
					{
						"id": "item_ask_b",
						"participants": ["q_entry_b", "q_target"],
						"writers": ["q_entry_b"],
						"ask": [["q_entry_b", "q_target"]],
						"pass": [],
						"why": "retained ask thread b."
					},
					{
						"id": "out_1",
						"participants": ["q_entry_a", "collector"],
						"writers": ["q_entry_a"],
						"pass": [["q_entry_a", "collector"]],
						"ask": [],
						"why": "finish item."
					},
					{
						"id": "out_2",
						"participants": ["q_entry_b", "collector"],
						"writers": ["q_entry_b"],
						"pass": [["q_entry_b", "collector"]],
						"ask": [],
						"why": "finish item."
					},
					{
						"id": "out_3",
						"participants": ["migrated_seat", "collector"],
						"writers": ["migrated_seat"],
						"pass": [["migrated_seat", "collector"]],
						"ask": [],
						"why": "finish item."
					}
				],
				"load_balancing": [{
					"queue": "items",
					"members": ["q_entry_a", "q_entry_b", "q_target", "migrated_seat"],
					"completion_criteria": "Finish item.",
					"why": "Process each research item independently."
				}],
				"entry_points": ["feeder"],
				"exit_points": ["collector"],
				"why_entry_exit": "standard"
			})
			.to_string(),
			&ALL_PARTICIPANTS,
		)
		.unwrap();

		let mut item1_work = Work::default();
		item1_work
			.start_item(
				&before_item,
				&BTreeSet::from(["q_entry_a".into(), "q_entry_b".into()]),
				"Item 1",
			)
			.unwrap();
		item1_work
			.ask_request(
				&before_item,
				"q_entry_a",
				"item_ask_a",
				"q_target",
				"Q1",
				"req-q1",
			)
			.unwrap();
		item1_work
			.ask_request(
				&before_item,
				"q_entry_b",
				"item_ask_b",
				"q_target",
				"Q2",
				"req-q2",
			)
			.unwrap();
		let ask_pieces: Vec<String> = item1_work
			.pieces()
			.into_iter()
			.filter(|piece| piece.holder == "q_target")
			.map(|piece| piece.id)
			.collect();
		assert_eq!(ask_pieces.len(), 2);
		item1_work
			.migrate(
				&after_item,
				&Plan {
					id: "mig-item1".into(),
					reason: "Move item 1 asks".into(),
					evidence: "test".into(),
					mappings: ask_pieces
						.iter()
						.map(|source| Mapping {
							sources: vec![source.clone()],
							select_holder: None,
							destinations: vec![Destination {
								holder: "migrated_seat".into(),
								instruction: "Answer item 1 ask".into(),
								units: vec![],
							}],
							units: vec![],
							overlap_reason: None,
							retire_reason: None,
						})
						.collect(),
				},
			)
			.unwrap();
		assert!(item1_work.has_open_ask("migrated_seat"));

		let mut item2_work = Work::default();
		item2_work
			.start_item(
				&after_item,
				&BTreeSet::from([
					"q_entry_a".into(),
					"q_entry_b".into(),
					"migrated_seat".into(),
				]),
				"Item 2",
			)
			.unwrap();
		assert!(!item2_work.has_open_ask("migrated_seat"));

		let slot = queued_slots(&after_item).into_iter().next().unwrap();
		let mut q_rt = WorkQueueRuntime::new("items", Some(2), slot);

		let item1_task = Uuid::new_v4();
		let item1_run = Uuid::new_v4();
		let mut exec1 = ItemExecution::new(
			"item-1",
			BTreeSet::from([
				"q_entry_a".into(),
				"q_entry_b".into(),
				"migrated_seat".into(),
			]),
		);
		fixtures::start(&mut exec1, fixtures::pin(&after_item));
		exec1.phase = ItemPhase::Running;
		exec1.work = item1_work;
		exec1.participants = BTreeMap::from([(
			"migrated_seat".into(),
			ItemParticipant {
				name: "migrated_seat".into(),
				kind: ItemParticipantKind::Agent,
				task: item1_task,
				run: Some(item1_run),
				status: ItemParticipantStatus::Working,
				attempts: 1,
				wait_reason: None,
				role_prompt: None,
				external_agent: None,
			},
		)]);

		let item2_task = Uuid::new_v4();
		let item2_run = Uuid::new_v4();
		let mut exec2 = ItemExecution::new(
			"item-2",
			BTreeSet::from([
				"q_entry_a".into(),
				"q_entry_b".into(),
				"migrated_seat".into(),
			]),
		);
		fixtures::start(&mut exec2, fixtures::pin(&after_item));
		exec2.phase = ItemPhase::Running;
		exec2.work = item2_work;
		exec2.participants = BTreeMap::from([(
			"migrated_seat".into(),
			ItemParticipant {
				name: "migrated_seat".into(),
				kind: ItemParticipantKind::Agent,
				task: item2_task,
				run: Some(item2_run),
				status: ItemParticipantStatus::Working,
				attempts: 1,
				wait_reason: None,
				role_prompt: None,
				external_agent: None,
			},
		)]);

		q_rt.executions.insert("item-1".into(), exec1);
		q_rt.executions.insert("item-2".into(), exec2);

		let mut saved: Saved = serde_json::from_value(json!({
			"document": after_item,
			"revision": 2,
			"subnode": null,
			"runtime": {"members": {}, "links": {}, "work": {}}
		}))
		.unwrap();
		saved.runtime.queues.insert("items".into(), q_rt);

		// Item 1's `migrated_seat` retains `work_return` and `can_be_asked` (thus `request_id`).
		let (_, item1_tools, item1_shape) =
			resolve_conducted_authority(&saved, item1_run, item1_task, Allowance::default(), false);
		assert!(item1_tools.unwrap().contains(&"work_return"));
		let item1_shape = item1_shape.unwrap();
		assert!(item1_shape.can_be_asked);
		let builtins = aidash_application::tools::builtins();
		let item1_spec = aidash_application::tools::narrow_team_specification(
			builtins["work_return"].specification(),
			Some(item1_shape),
		);
		assert!(
			item1_spec.parameters["properties"]
				.get("request_id")
				.is_some()
		);

		// Item 2's same-named `migrated_seat` has NO carried Ask, so neither `work_return`
		// nor `can_be_asked` leaks from Item 1.
		let (_, item2_tools, item2_shape) =
			resolve_conducted_authority(&saved, item2_run, item2_task, Allowance::default(), false);
		assert!(!item2_tools.unwrap().contains(&"work_return"));
		assert!(!item2_shape.unwrap().can_be_asked);

		// Both original keyed Ask IDs on Item 1 answer cleanly through `exec.work.answer_request`.
		let exec1 = saved
			.runtime
			.queues
			.get_mut("items")
			.unwrap()
			.executions
			.get_mut("item-1")
			.unwrap();
		assert!(
			exec1
				.work
				.answer_request(&saved.document, "migrated_seat", "req-q1", "A1")
				.is_ok()
		);
		assert!(
			exec1
				.work
				.answer_request(&saved.document, "migrated_seat", "req-q2", "A2")
				.is_ok()
		);
		assert!(!exec1.work.has_open_ask("migrated_seat"));
	}
}
