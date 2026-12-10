//! Tool ports retain the exact Access mutex guard through authorization and disclosure.
use crate::{
	Result as NativeResult,
	apps::identity::services::{access::Access, catalog},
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
use std::sync::Arc;
use tokio::sync::{OwnedRwLockWriteGuard, RwLock};
use uuid::Uuid;

pub(crate) struct AgentTools<'a> {
	pub(crate) remote: Option<&'a Federation>,
	pub(crate) access: &'a Arc<RwLock<Access>>,
	pub(crate) run: &'a Run,
}
struct Scope<'a> {
	remote: Option<&'a Federation>,
	access: OwnedRwLockWriteGuard<Access>,
	run: &'a Run,
}
#[async_trait]
impl AgentToolRepository for AgentTools<'_> {
	fn is_remote(&self) -> bool {
		self.remote.is_some()
	}
	fn binding_snapshot(&self) -> Option<&aidash_domain::registry::bindings::BindingSnapshot> {
		self.run.context.binding_snapshot.as_deref()
	}
	fn plugin_tools(&self) -> Option<&aidash_domain::agent_plugin::PluginTools> {
		self.run.context.plugin_tools.as_ref()
	}
	async fn lease(&self) -> Result<Box<dyn AgentToolScope + '_>> {
		Ok(Box::new(Scope {
			remote: self.remote,
			access: self.access.clone().write_owned().await,
			run: self.run,
		}))
	}
	async fn grant_output(&self, task: Uuid) -> Result<bool> {
		// Only the Home records what a Remote Grant's Run created there (#654).
		let Some(federation) = self.remote else {
			return Ok(false);
		};
		let home = crate::federation::Home::new(federation.clone(), self.run.clone());
		let answer: Value = home
			.command("created_task", serde_json::json!({"task_id": task}))
			.await?;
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
		let stored: Option<Value> = crate::database::native::query_scalar(
			&Query::select()
				.expr(Expr::cust("COALESCE(run_tool_allowance, '[]'::jsonb)"))
				.from(Alias::new("authorization_remote_admissions"))
				.and_where(Expr::col(Alias::new("id")).eq(Expr::value(self.run.id)))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(&mut **self.access.tx)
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
			return Err(aidash_application::Error::Forbidden);
		};
		let tenant = self.access.identity.tenant.clone();
		Ok(super::node_registrations::get(
			self.access.tx.as_mut(),
			&tenant,
			run.node.as_str(),
			&home,
		)
		.await?)
	}
}
#[async_trait]
impl AgentToolScope for Scope<'_> {
	async fn external_agent_direction(
		&mut self,
		source: &DirectionSource,
	) -> Result<Option<String>> {
		use crate::apps::execution::{models::RunInput, repositories::operations::remote_tools};
		let requester = self.access.identity.subject.clone();
		if self.remote.is_some()
			|| !super::approval_preferences::is_person(&self.access.snapshot.bundle, &requester)
			|| remote_tools::is_remote_member(self.access.tx.as_mut(), self.run.id).await?
		{
			return Ok(None);
		}
		let id = match *source {
			DirectionSource::CorrectionRequest => {
				let thread = self.run.thread_id;
				let mut scope = crate::bootstrap::run_visibility_scope(&mut self.access);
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
					&mut self.access,
					thread,
					&request,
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
		let tenant = self.access.identity.tenant.clone();
		if !RunInput::observed_requester_message(
			self.access.tx.as_mut(),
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
		let mut scope = crate::bootstrap::run_visibility_scope(&mut self.access);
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
		let tenant = self.access.identity.tenant.clone();
		let rows = SubnodeRecord::objects()
			.filter(SubnodeRecord::field_tenant().eq(tenant.clone()))
			.filter(SubnodeRecord::field_thread_id().eq(self.run.thread_id))
			.all_with_executor(self.access.tx.native_mut())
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
			return Err(aidash_application::Error::Forbidden);
		}
		let members = SubnodeMemberRecord::objects()
			.filter(SubnodeMemberRecord::field_tenant().eq(tenant))
			.filter(SubnodeMemberRecord::field_subnode_id().eq(row.id))
			.filter(SubnodeMemberRecord::field_agent_id().eq(self.run.agent_id.clone()))
			.filter(SubnodeMemberRecord::field_agent_version().eq(self.run.agent_version.clone()))
			.all_with_executor(self.access.tx.native_mut())
			.await
			.map_err(reinhardt::core::exception::Error::from)
			.map_err(crate::Error::from)?;
		if members.is_empty() {
			return Err(aidash_application::Error::Forbidden);
		}
		let mut allowance = serde_json::from_value(row.allowance.0)?;
		let mut routed = None;
		if row.creator_agent_id == aidash_domain::tool::conductor::ID {
			let root: Option<Uuid> = crate::database::native::query_scalar(
				&Query::select()
					.column(Alias::new("card_thread_id"))
					.from(Alias::new("threads"))
					.and_where(Expr::col("id").eq(Expr::value(self.run.thread_id)))
					.to_string(PostgresQueryBuilder),
			)
			.scalar_one(&mut **self.access.tx)
			.await?;
			if let Some(root) = root
				&& let Some(saved) =
					crate::authorization::execution::conductor::saved(&mut self.access, root)
						.await?
			{
				if let Some((id, member)) = saved
					.runtime
					.members
					.iter()
					.find(|(_, m)| m.run == Some(self.run.id) && m.task == self.run.task_id)
				{
					allowance = member.allowance.clone();
					routed = Some(aidash_domain::topology::team::tools(&saved.document, id));
				} else if let Some(id) =
					crate::authorization::execution::conductor::work_queues::participant_for_task(
						&saved.runtime,
						self.run.task_id,
					) {
					allowance = saved
						.runtime
						.allowances
						.get(&id)
						.cloned()
						.unwrap_or(allowance);
					routed = Some(aidash_domain::topology::team::tools(&saved.document, &id));
				}
			}
		}
		Ok(Some(
			aidash_application::ports::authorization::tools::MemberAuthority {
				allowance,
				routed,
				conducted: row.creator_agent_id == aidash_domain::tool::conductor::ID,
			},
		))
	}
	fn transaction_active(&self) -> bool {
		self.access.tx.is_active()
	}
	async fn suspend(&mut self) -> Result<()> {
		self.access.suspend().await.map_err(Into::into)
	}
	async fn replace_remote_authority(&mut self) -> Result<bool> {
		let Some(f) = self.remote else {
			return Ok(false);
		};
		let fresh =
			super::super::services::peer::admission::worker_lease(f, &self.run.metadata()).await?;
		let Some((fresh, _)) = fresh else {
			return Ok(false);
		};
		*self.access = fresh;
		Ok(true)
	}
	async fn remote_tool_lists(&mut self) -> Result<Option<OwnedRemoteToolLists>> {
		if self.remote.is_none() {
			// A Subnode member runs here as a Run of its own, but answers to the lists of the Run
			// that created its Subnode (ADR 0110), whose admission and Node Registration hold them.
			use crate::apps::execution::repositories::operations::remote_tools;
			let bound = remote_tools::bounding_run(self.access.tx.as_mut(), self.run.id).await?;
			return Ok(remote_tools::lists(self.access.tx.as_mut(), bound).await?);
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
				Some(_) => Err(aidash_application::Error::Forbidden),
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
		self.access.resource(kind, id, attributes)
	}
	async fn catalog(&mut self, reference: &EntityRef, action: &str, tool: &str) -> Result<Entry> {
		catalog::tool_entry(&mut self.access, reference, action, tool)
			.await
			.map_err(Into::into)
	}
	async fn require_effect_approval(&mut self, reference: &EntityRef) -> Result<()> {
		let node = self.access.catalog_node().await?;
		let access = &mut *self.access;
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
		for subject in self.access.subjects.clone() {
			let input = self.access.evaluation(&subject, resource, action);
			let bundle = &self.access.snapshot.bundle;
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
		match delegating_run {
			Some(run) => self.access.delegation_task_read(task, run).await,
			None => self.access.task_read(task).await,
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
		.fetch_optional(&mut **self.access.tx)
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
