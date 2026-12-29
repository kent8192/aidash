//! Run-scoped Subnode creation under the caller's retained authority.
use crate::{
	apps::{execution::models::subnodes::SubnodeRecord, identity::services::access::Access},
	database::lock_order::{self, LockKey, LockMode, LockResource, NonBlocking},
	federation::Federation,
};
use aidash_application::{
	Result,
	authorization::Snapshot,
	ports::{authorization::lease::AuthorizationLease, subnodes::CreateScope},
	subnodes::Create,
};
use aidash_domain::{
	RunMetadata,
	policy::{Decision, Evaluation, Resource},
	registry::{EntityRef, bindings::BindingSnapshot},
	subnodes::{Allowance, Member, State, Subnode, SubnodeId},
};
use async_trait::async_trait;
use chrono::Utc;
use reinhardt::{
	db::orm::{Model, execution::convert_values},
	query::{
		Alias, ColumnRef, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
	},
};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use uuid::Uuid;

/// The snapshot is a verified, pinned closure; callers must reject member
/// plugins because their tools do not have stable allowance identities.
pub(crate) fn binding_authority(
	snapshot: &BindingSnapshot,
	config: &aidash_domain::registry::AgentConfig,
) -> Result<Allowance> {
	let mut authority = Allowance::default();
	for binding in &snapshot.bindings {
		if binding.excluded_reason.is_some()
			|| binding.definition.kind != "tool"
			|| !creator_can_use_binding(config, binding)?
		{
			continue;
		}
		let name = allowance_name(binding)?;
		if !aidash_domain::subnodes::COORDINATION_TOOLS.contains(&name.as_str()) {
			authority.tools.insert(name);
		}
		if let Some(secret) = aidash_domain::tenant_secrets::definition_secret(&binding.definition)
		{
			authority.secrets.insert(secret);
		}
	}
	Ok(authority)
}

pub(crate) fn allowance_name(
	binding: &aidash_domain::registry::bindings::ResolvedBinding,
) -> Result<String> {
	Ok(if binding.definition.config.get("provider").is_some() {
		let descriptor: aidash_domain::tool::providers::ToolDescriptor =
			serde_json::from_value(binding.definition.config.clone())?;
		if descriptor.provider.starts_with("core.") {
			descriptor.operation
		} else {
			binding.identity.resource_id()
		}
	} else {
		binding.identity.resource_id()
	})
}

/// Every usable member Binding must be covered by a creator Binding with the
/// same pinned definition and at least as much effective authority.
pub(crate) fn check_member_bindings(
	creator: &BindingSnapshot,
	member: &BindingSnapshot,
	config: &aidash_domain::registry::AgentConfig,
) -> Result<()> {
	for binding in &member.bindings {
		if binding.excluded_reason.is_some()
			|| binding.definition.kind != "tool"
			|| !creator_can_use_binding(config, binding)?
		{
			continue;
		}
		if let Ok(descriptor) = serde_json::from_value::<
			aidash_domain::tool::providers::ToolDescriptor,
		>(binding.definition.config.clone())
			&& descriptor.provider.starts_with("core.")
			&& aidash_domain::subnodes::COORDINATION_TOOLS.contains(&descriptor.operation.as_str())
		{
			continue;
		}
		let covered = creator.bindings.iter().any(|parent| {
			parent.identity == binding.identity
				&& parent.digest == binding.digest
				&& parent
					.narrow
					.intersect(&binding.narrow)
					.is_ok_and(|intersection| intersection == binding.narrow)
		});
		if !covered {
			return Err(aidash_application::Error::ToolRefused(
				aidash_domain::coordination::Refusal::Subnode(
					aidash_domain::subnodes::Refusal::MemberBindingExceedsCreator(
						binding.identity.resource_id().to_string(),
					),
				)
				.refused(),
			));
		}
	}
	Ok(())
}

/// Refuse a candidate member whose tool Bindings exceed what the creating Run may use under the
/// Federation tool lists (ADR 0110, ADR 0139). A creating Run that executes for another Home
/// is bounded by both Nodes' lists; a Run of this Tenant has none and every member passes.
/// `creator` is the Run that created, or will create, the Subnode.
pub(crate) async fn check_member_lists(
	access: &mut Access,
	creator: Uuid,
	snapshot: &BindingSnapshot,
	config: &aidash_domain::registry::AgentConfig,
) -> crate::Result<()> {
	use crate::apps::execution::repositories::operations::remote_tools;
	let bound = remote_tools::bounding_run(access.tx.as_mut(), creator).await?;
	let Some(lists) = remote_tools::lists(access.tx.as_mut(), bound).await? else {
		return Ok(());
	};
	let mut keys = std::collections::BTreeSet::new();
	for binding in &snapshot.bindings {
		if binding.excluded_reason.is_some()
			|| binding.definition.kind != "tool"
			|| !creator_can_use_binding(config, binding)?
		{
			continue;
		}
		// A definition the lists cannot name is refused rather than let through.
		let key = aidash_domain::federation::tool_lists::definition_key(
			&binding.identity.local().id,
			&binding.definition.config,
		)
		.ok_or_else(|| {
			crate::Error::ToolRefused(
				aidash_domain::coordination::Refusal::Subnode(
					aidash_domain::subnodes::Refusal::MemberBindingUnlistable(
						binding.identity.resource_id().to_string(),
					),
				)
				.refused(),
			)
		})?;
		keys.insert(key);
	}
	aidash_application::subnodes::within_federation_lists(&lists, &keys).map_err(Into::into)
}

/// A pinned Binding is not usable when the creator lacks its Agent or core
/// capability prerequisite, even if current policy allows tool.invoke.
pub(crate) fn creator_can_use_binding(
	config: &aidash_domain::registry::AgentConfig,
	binding: &aidash_domain::registry::bindings::ResolvedBinding,
) -> Result<bool> {
	if binding.definition.config.get("provider").is_none() {
		return Ok(true);
	}
	let descriptor: aidash_domain::tool::providers::ToolDescriptor =
		serde_json::from_value(binding.definition.config.clone())?;
	let contract = descriptor.declared_contract(binding.identity.clone())?;
	Ok(contract
		.authorization
		.flag
		.is_none_or(|flag| flag.permitted(config))
		&& contract
			.authorization
			.core
			.is_none_or(|core| core.permitted(&config.core_capabilities)))
}

pub(crate) async fn subnode_scratch_binding(
	access: &mut Access,
	run: &RunMetadata,
	policy: &crate::config::ScratchOperatorPolicy,
) -> Result<(Uuid, String)> {
	let mut services =
		crate::apps::workspaces::repositories::scratch::NativeScratchServices { policy };
	services.run_binding_metadata(access, run).await
}

pub(crate) struct Creation<'a> {
	pub access: &'a mut Access,
	pub federation: &'a Federation,
	pub node_address: String,
	pub card_thread_id: Option<Uuid>,
	pub creator_authority: Allowance,
	pub members: BTreeMap<String, Allowance>,
	/// The call as written, when `latest` was resolved to exact versions. It
	/// identifies a retry, which may resolve to a newer version.
	pub requested: Option<&'a Create>,
}
impl Creation<'_> {
	fn fingerprint(&self, input: &Create) -> aidash_application::Result<String> {
		Ok(crate::registry::digest(&serde_json::to_value(
			self.requested.unwrap_or(input),
		)?))
	}
}
#[async_trait]
impl AuthorizationLease for Creation<'_> {
	fn snapshot(&self) -> &Snapshot {
		&self.access.snapshot
	}
	fn subjects(&self) -> &[String] {
		&self.access.subjects
	}
	fn environment(&self) -> &Value {
		self.access.environment()
	}
	async fn record(&mut self, records: &[(Evaluation, Decision)]) -> Result<()> {
		self.access.record(records).await.map_err(Into::into)
	}
}
#[async_trait]
impl CreateScope for Creation<'_> {
	fn execution_node(&self) -> &str {
		&self.node_address
	}
	async fn node_resource(&mut self, run: &RunMetadata) -> Result<Resource> {
		self.access
			.node_resource(&run.node)
			.await
			.map_err(Into::into)
	}
	async fn replay(
		&mut self,
		run: &RunMetadata,
		key: &str,
		input: &Create,
	) -> Result<Option<Subnode>> {
		// Lock the creator first, fencing terminal transition and parallel creates.
		let mut query = Query::select();
		query
			.column(ColumnRef::Asterisk)
			.from(Alias::new("task_executions"))
			.and_where(Expr::col("id").eq(Expr::value(run.id)));
		// A Participant that returns the last work of a group starts the next one
		// for the Conductor, whose Run its own transaction has not locked. It does
		// not wait for that Run (ADR 0256 section 1.8).
		let row = lock_order::late::query_optional(
			self.access.tx.native_mut(),
			LockResource::TaskExecutions,
			vec![LockKey::Uuid(run.id)],
			LockMode::NoKeyUpdate,
			query,
		)
		.await?
		.ok_or(aidash_application::Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotVisible,
		))?;
		let row = reinhardt::db::orm::QueryRow::from_backend_row(row.into_inner());
		let phase: String = row
			.get("phase")
			.ok_or_else(|| crate::Error::Internal("a Run row lacks its phase or control".into()))?;
		let control: String = row
			.get("control")
			.ok_or_else(|| crate::Error::Internal("a Run row lacks its phase or control".into()))?;
		if matches!(phase.as_str(), "COMPLETED" | "FAILED" | "CANCELLED") || control == "CANCELLED"
		{
			return Err(aidash_application::Error::ToolRefused(
				aidash_domain::coordination::Refusal::Subnode(
					aidash_domain::subnodes::Refusal::CreatorRunEnded,
				)
				.refused(),
			));
		}
		let fingerprint = self.fingerprint(input)?;
		let tenant = self.access.identity.tenant.clone();
		let row = SubnodeRecord::by_key(self.access.tx.native_mut(), &tenant, run.id, key).await?;
		match row {
			Some(row) if row.creation_fingerprint != fingerprint => {
				Err(aidash_application::Error::Conflict(
					"Subnode creation key was reused with different input".into(),
				))
			}
			Some(row) => Ok(Some(row.domain(self.access.tx.native_mut()).await?)),
			None => Ok(None),
		}
	}
	async fn creator_authority(&mut self, _: &RunMetadata) -> Result<Allowance> {
		Ok(self.creator_authority.clone())
	}
	async fn approved_member_authority(&mut self, agent: &EntityRef) -> Result<Allowance> {
		self.members
			.get(&format!("{}@{}", agent.id, agent.version))
			.cloned()
			.ok_or(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotGranted,
			))
	}
	async fn insert(&mut self, run: &RunMetadata, key: &str, input: &Create) -> Result<Subnode> {
		let tenant = self.access.identity.tenant.clone();
		let thread_id = Uuid::new_v4();
		let title = input.title.as_deref().unwrap_or("Subnode");
		// A Subnode works in its creating Run's Scratch Space. A received
		// Conductor's Card already uses the receiving Node's space.
		let (scratch_space_id, created_by) = if run.agent_id == aidash_domain::tool::conductor::ID
			&& !run.is_local(self.federation.config.deployment.as_str())
		{
			let root = crate::apps::workspaces::repositories::conducted::received_root(
				self.access,
				run.id,
			)
			.await?
			.ok_or(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotGranted,
			))?;
			if root.thread_id != run.thread_id || root.id != run.task_id {
				return Err(aidash_application::Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::WrongScope,
				));
			}
			let space = crate::apps::workspaces::repositories::scratch::default_space_id(
				&mut **self.access.tx,
				&tenant,
				run.node.as_str(),
			)
			.await?;
			(space, self.access.identity.subject.clone())
		} else {
			subnode_scratch_binding(self.access, run, &self.federation.config.scratch_policy)
				.await?
		};
		let thread = self
			.federation
			.store
			.create_thread_in(
				&mut self.access.tx,
				crate::apps::execution::repositories::store::ThreadInsert {
					card_thread_id: self.card_thread_id.or_else(|| {
						(run.agent_id == aidash_domain::tool::conductor::ID)
							.then_some(run.thread_id)
					}),
					id: thread_id,
					tenant: &tenant,
					node: &run.node,
					title,
					scratch_space_id,
					created_by: &created_by,
					completion_review: None,
				},
			)
			.await?;
		self.federation
			.store
			.record_thread_tenant_in(
				&mut self.access.tx,
				thread.id,
				&tenant,
				&self.access.identity.subject,
			)
			.await?;
		let now = Utc::now();
		let value = Subnode {
			id: SubnodeId(Uuid::new_v4()),
			tenant,
			node: self.node_address.clone(),
			creator_run_id: run.id,
			creator_task_id: run.task_id,
			creator_agent: EntityRef {
				id: run.agent_id.clone(),
				version: run.agent_version.clone(),
			},
			leader: input.leader.clone(),
			members: input
				.members
				.iter()
				.map(|agent| Member {
					agent_id: agent.id.clone(),
					agent_version: agent.version.clone(),
					added_by_run_id: run.id,
					added_at: now,
				})
				.collect(),
			allowance: input.allowance.clone(),
			thread_id,
			title: input.title.clone(),
			state: State::Active,
			created_at: now,
			ended_at: None,
			ended_reason: None,
		};
		let fingerprint = self.fingerprint(input)?;
		SubnodeRecord::insert_active(self.access.tx.native_mut(), &value, key, &fingerprint)
			.await?;
		self.access.tx.remember_subnode(run.id, thread_id);
		self.federation
			.store
			.event(
				&mut self.access.tx,
				Some(thread_id),
				"subnode.created",
				json!({"subnode_id":value.id.0,"creator_run_id":run.id}),
			)
			.await?;
		Ok(value)
	}
}

/// Keep the database cause intact up to the Work Queue transaction owner.
pub(crate) async fn lock_for_queue(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	tenant: &str,
	id: SubnodeId,
) -> crate::Result<Subnode> {
	lock_pair(tx, tenant, id, PairUse::Queue)
		.await?
		.ok_or(crate::Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotVisible,
		))
}

/// Both records are mandatory. Skipping either would change the identity of the pair.
enum PairUse {
	Management,
	Queue,
}

async fn lock_pair(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	tenant: &str,
	id: SubnodeId,
	usage: PairUse,
) -> crate::Result<Option<Subnode>> {
	// A participant can dispatch a queue owned by another Run. Discover
	// the actual creator and take its lock before locking the Subnode.
	let creator: Option<Uuid> = crate::database::native::query_scalar(
		&Query::select()
			.column("creator_run_id")
			.from("subnodes")
			.and_where(Expr::col("tenant").eq(tenant))
			.and_where(Expr::col("id").eq(Expr::value(id.0)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut *tx)
	.await?;
	let Some(creator) = creator else {
		return Ok(None);
	};
	let mut run = Query::select();
	run.column("id")
		.from("task_executions")
		.and_where(Expr::col("tenant").eq(tenant))
		.and_where(Expr::col("id").eq(Expr::value(creator)));
	let mut subnode = Query::select();
	subnode
		.column(ColumnRef::Asterisk)
		.from("subnodes")
		.and_where(Expr::col("tenant").eq(tenant))
		.and_where(Expr::col("id").eq(Expr::value(id.0)));
	// Dispatch can already own Task Pod and event locks. A sweep also needs to
	// reach other candidates while either record is unavailable (#1746, #1734).
	let behavior = (matches!(usage, PairUse::Queue) || crate::database::sweep::active())
		.then_some(NonBlocking::Nowait);
	lock_order::query_optional(
		tx,
		LockResource::TaskExecutions,
		vec![LockKey::Uuid(creator)],
		LockMode::NoKeyUpdate,
		behavior,
		run,
		None,
	)
	.await?
	.ok_or(crate::Error::ForbiddenBecause(
		aidash_domain::ForbiddenReason::NotVisible,
	))?;
	let Some(record) = lock_order::queries::query_optional_model::<SubnodeRecord>(
		tx,
		LockResource::Subnodes,
		vec![LockKey::Uuid(id.0)],
		LockMode::Update,
		behavior,
		subnode,
	)
	.await?
	else {
		return Ok(None);
	};
	if record.creator_run_id != creator {
		return Err(crate::Error::Conflict(
			"Subnode creator changed during acquisition".into(),
		));
	}
	Ok(Some(record.domain(tx).await?))
}

/// All management mutations lock creator Run first, then Subnode, matching the
/// terminal and cancellation cascade's lock order.
pub(crate) struct Management<'a> {
	pub access: &'a mut Access,
	pub federation: &'a Federation,
	pub creator_authority: Allowance,
	pub candidate_authority: Option<Allowance>,
	pub message_limit: usize,
}
#[async_trait]
impl aidash_application::ports::subnodes::ManageScope for Management<'_> {
	async fn flow_roots(
		&mut self,
		tasks: &[Uuid],
	) -> Result<std::collections::BTreeMap<Uuid, Uuid>> {
		let tenant = self.access.identity.tenant.clone();
		aidash_application::flows::roots(
			&mut crate::apps::identity::repositories::flows::NativeFlowGraph {
				tx: self.access.tx.native_mut(),
				tenant,
			},
			tasks,
		)
		.await
	}
	async fn lock(&mut self, id: SubnodeId) -> Result<Option<Subnode>> {
		lock_pair(
			&mut **self.access.tx,
			&self.access.identity.tenant,
			id,
			PairUse::Management,
		)
		.await
		.map_err(Into::into)
	}
	async fn creator_authority(&mut self, _: &Subnode) -> Result<Allowance> {
		Ok(self.creator_authority.clone())
	}
	async fn approved_member_authority(&mut self, _: &Subnode, _: &EntityRef) -> Result<Allowance> {
		self.candidate_authority
			.clone()
			.ok_or(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotGranted,
			))
	}
	async fn member_has_active_work(
		&mut self,
		subnode: &Subnode,
		agent: &EntityRef,
	) -> Result<bool> {
		let (sql, values) = Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("task_executions"))
			.and_where(Expr::col("thread_id").eq(Expr::value(subnode.thread_id)))
			.and_where(Expr::col("agent_id").eq(agent.id.clone()))
			.and_where(Expr::col("agent_version").eq(agent.version.clone()))
			.and_where(Expr::col("phase").is_not_in(["COMPLETED", "FAILED", "CANCELLED"]))
			.limit(1)
			.build(PostgresQueryBuilder);
		if self
			.access
			.tx
			.native_mut()
			.fetch_optional(&sql, convert_values(values))
			.await
			.map_err(crate::Error::from)?
			.is_some()
		{
			return Ok(true);
		}
		// A task can remain assigned even after its Run becomes terminal, or
		// while a delegation is recorded but has not yet produced a Run.
		let delegated = Query::select()
			.column(Alias::new("task_id"))
			.from(Alias::new("delegations"))
			.and_where(Expr::col("agent_id").eq(agent.id.clone()))
			.and_where(Expr::col("agent_version").eq(agent.version.clone()))
			.to_owned();
		let subject = aidash_domain::agent_subject(&subnode.node, &agent.id, &agent.version);
		let (sql, values) = Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("tasks"))
			.and_where(Expr::col("thread_id").eq(Expr::value(subnode.thread_id)))
			.and_where(Expr::col("status").is_not_in([
				"COMPLETED",
				"FAILED",
				"CANCELLED",
				"ABANDONED",
			]))
			.and_where(
				Expr::col("owner")
					.eq(subject)
					.or(Expr::col("id").in_subquery(delegated)),
			)
			.limit(1)
			.build(PostgresQueryBuilder);
		Ok(self
			.access
			.tx
			.native_mut()
			.fetch_optional(&sql, convert_values(values))
			.await
			.map_err(crate::Error::from)?
			.is_some())
	}
	async fn add_member(
		&mut self,
		subnode: &Subnode,
		agent: &EntityRef,
		caller: Uuid,
	) -> Result<()> {
		use crate::apps::execution::models::subnodes::SubnodeMemberRecord;
		let row = SubnodeMemberRecord::build()
			.subnode_id(subnode.id.0)
			.tenant(subnode.tenant.clone())
			.agent_id(agent.id.clone())
			.agent_version(agent.version.clone())
			.added_by_run(caller)
			.added_at(Utc::now())
			.finish();
		SubnodeMemberRecord::objects()
			.insert_with_executor(self.access.tx.native_mut(), &row)
			.await
			.map_err(reinhardt::core::exception::Error::from)
			.map_err(crate::Error::from)?;
		self.federation
			.store
			.event(
				&mut self.access.tx,
				Some(subnode.thread_id),
				"subnode.member_added",
				json!({"subnode_id":subnode.id.0,"agent":agent}),
			)
			.await?;
		Ok(())
	}
	async fn remove_member(&mut self, subnode: &Subnode, agent: &EntityRef) -> Result<()> {
		let (sql, values) = Query::delete()
			.from_table(Alias::new("subnode_members"))
			.and_where(Expr::col("tenant").eq(subnode.tenant.clone()))
			.and_where(Expr::col("subnode_id").eq(Expr::value(subnode.id.0)))
			.and_where(Expr::col("agent_id").eq(agent.id.clone()))
			.and_where(Expr::col("agent_version").eq(agent.version.clone()))
			.build(PostgresQueryBuilder);
		self.access
			.tx
			.native_mut()
			.execute(&sql, convert_values(values))
			.await
			.map_err(crate::Error::from)?;
		self.federation
			.store
			.event(
				&mut self.access.tx,
				Some(subnode.thread_id),
				"subnode.member_removed",
				json!({"subnode_id":subnode.id.0,"agent":agent}),
			)
			.await?;
		Ok(())
	}
	async fn task(
		&mut self,
		subnode: &Subnode,
		run: &RunMetadata,
		key: &str,
		title: &str,
		request: &str,
		journal_range: Option<aidash_domain::subnodes::JournalRange>,
		task_model: Option<aidash_domain::TaskModel>,
	) -> Result<Uuid> {
		self.task_for(
			subnode,
			subnode
				.leader
				.as_ref()
				.ok_or(aidash_application::Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotGranted,
				))?,
			run,
			key,
			title,
			request,
			journal_range,
			task_model,
			None,
		)
		.await
		.map(|(task, _)| task)
	}
	async fn dissolve(
		&mut self,
		subnode: &Subnode,
		reason: aidash_domain::subnodes::EndReason,
	) -> Result<()> {
		use aidash_application::ports::subnodes::EndScope;
		crate::apps::execution::repositories::subnodes::wait_in_flight_writes(
			self.access.tx.native_mut(),
			subnode.id.0,
		)
		.await?;
		let mut cascade = crate::apps::execution::repositories::subnodes::Cascade {
			store: &self.federation.store,
			tx: self.access.tx.native_mut(),
		};
		// Lock the Runs before `mark_ended` appends an event; see `lock_end`.
		let runs = cascade.member_runs(subnode.thread_id, false).await?;
		cascade
			.mark_ended(subnode.id, subnode.thread_id, reason)
			.await?;
		for (run, _) in runs.into_iter().filter(|(_, controllable)| *controllable) {
			cascade
				.control_run(
					run,
					aidash_domain::RunControlAction::Cancel,
					aidash_domain::ControlSource::System,
				)
				.await?;
		}
		Ok(())
	}
	async fn message_creator(
		&mut self,
		subnode: &Subnode,
		run: &RunMetadata,
		key: &str,
		content: &str,
	) -> Result<()> {
		let written = self
			.federation
			.store
			.accept_member_message_in(
				self.access.tx.native_mut(),
				subnode.creator_run_id,
				run,
				content,
				key,
				self.message_limit,
			)
			.await?;
		// The copy depends on what the member read, and so does the creating Run that
		// received it (#793). Both inserts ignore a replay of the same key.
		if let Some((thread, message)) = written {
			self.federation
				.store
				.record_member_message_in_to(
					&mut self.access.tx,
					run.id,
					thread,
					message,
					aidash_domain::provenance::Audience::Run(subnode.creator_run_id),
				)
				.await?;
			crate::apps::identity::models::AuthorizationRunRead::record_sources(
				self.access.tx.native_mut(),
				subnode.creator_run_id,
				thread,
				&[("message".to_owned(), message)],
			)
			.await?;
		}
		Ok(())
	}
}

/// Recheck the creating Run's own pinned tools under its exact subject chain.
/// Restoring the caller's authority on Drop also covers cancellation.
struct CreatorView<'a> {
	access: &'a mut Access,
	subjects: Vec<String>,
	approved: std::collections::BTreeSet<(String, String)>,
	context: Value,
}
impl std::ops::Deref for CreatorView<'_> {
	type Target = Access;
	fn deref(&self) -> &Access {
		self.access
	}
}
impl std::ops::DerefMut for CreatorView<'_> {
	fn deref_mut(&mut self) -> &mut Access {
		self.access
	}
}
impl Drop for CreatorView<'_> {
	fn drop(&mut self) {
		self.access.subjects = std::mem::take(&mut self.subjects);
		self.access.approved_catalog = std::mem::take(&mut self.approved);
		self.access.context = std::mem::take(&mut self.context);
	}
}
pub(crate) async fn creator_binding_authority(
	access: &mut Access,
	creator: &aidash_domain::Run,
	subnode: &Subnode,
) -> crate::Result<(Allowance, BindingSnapshot)> {
	let snapshot = creator
		.context
		.binding_snapshot
		.as_ref()
		.ok_or_else(|| crate::Error::Invalid("creating Run has no Binding snapshot".into()))?;
	let subject = aidash_domain::agent_subject(
		&subnode.node,
		&subnode.creator_agent.id,
		&subnode.creator_agent.version,
	);
	let position = access
		.subjects
		.iter()
		.rposition(|entry| entry == &subject)
		.ok_or(crate::Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::WrongScope,
		))?;
	let subjects = access.subjects[..=position].to_vec();
	let approved = snapshot
		.definitions
		.iter()
		.map(|entry| (entry.identity.id.clone(), entry.identity.version.clone()))
		.collect();
	let mut view = CreatorView {
		subjects: std::mem::replace(&mut access.subjects, subjects),
		approved: std::mem::replace(&mut access.approved_catalog, approved),
		context: std::mem::replace(&mut access.context, json!({"thread_id":creator.thread_id})),
		access,
	};
	let config = aidash_domain::registry::AgentConfig::from_snapshot(snapshot)?;
	let usable = usable_tool_bindings(&mut view, snapshot, &config, BindingUser::Creator).await?;
	Ok((binding_authority(&usable, &config)?, usable))
}

/// The caller owns the policy check. A conducted seat uses the Agent from
/// the resolved snapshot on the current Catalog Node for tool restrictions.
#[derive(Clone, Copy)]
pub(crate) enum BindingUser<'a> {
	Creator,
	Participant(&'a aidash_domain::nodes::NodeAddress),
}

pub(crate) async fn usable_tool_bindings(
	access: &mut Access,
	snapshot: &BindingSnapshot,
	config: &aidash_domain::registry::AgentConfig,
	user: BindingUser<'_>,
) -> crate::Result<BindingSnapshot> {
	use crate::apps::identity::services::catalog;
	let agent = snapshot.agent.local();
	let mut usable = snapshot.clone();
	usable.bindings.clear();
	for binding in &snapshot.bindings {
		if binding.excluded_reason.is_some()
			|| binding.definition.kind != "tool"
			|| !creator_can_use_binding(config, binding)?
		{
			continue;
		}
		let reference = binding.identity.local();
		let alias = binding.alias.as_deref().unwrap_or(&reference.id);
		let entry = match user {
			BindingUser::Creator => {
				catalog::tool_entry(access, &reference, "tool.invoke", alias).await
			}
			BindingUser::Participant(node) => {
				catalog::participant_tool_entry(access, &reference, alias, node, &agent).await
			}
		};
		match entry {
			Ok(entry) => {
				if aidash_domain::registry::rules::digest(&serde_json::to_value(&entry)?)
					!= binding.digest
				{
					continue;
				}
				match crate::marketplace::check_pinned(access, &entry).await {
					Ok(()) => usable.bindings.push(binding.clone()),
					Err(
						crate::Error::ForbiddenBecause(_)
						| crate::Error::NotFound(_)
						| crate::Error::AuthorityRefused(_),
					) => {}
					Err(error) => return Err(error),
				}
			}
			Err(crate::Error::ForbiddenBecause(_))
			| Err(crate::Error::NotFound(_))
			| Err(crate::Error::AuthorityRefused(_)) => {}
			Err(error) => return Err(error),
		}
	}
	Ok(usable)
}

/// A Task in a Subnode can only originate from its creator or a current member,
/// and may only run as a current member. Admission starts with this unlocked
/// check, because the catalog it reads next ranks before the Subnode (ADR 0256).
/// [`hold_admission`] repeats it under the row lock.
pub(crate) async fn require_admission(
	access: &mut Access,
	task: &aidash_domain::Task,
	target: &EntityRef,
) -> crate::Result<()> {
	let tenant = access.identity.tenant.clone();
	check_admission(access.tx.native_mut(), &tenant, task, target, false).await
}

/// [`require_admission`] under the Subnode's row lock. The lock serializes
/// admission with removal and dissolution, including HTTP claims outside the
/// worker path. A claim calls this right after it locks its Run: the Subnode
/// ranks after the Run and before every Run Input, inbox and event lock.
pub(crate) async fn hold_admission(
	tx: &mut crate::database::native::Transaction,
	tenant: &str,
	task: &aidash_domain::Task,
	target: &EntityRef,
) -> crate::Result<()> {
	check_admission(tx, tenant, task, target, true).await
}

async fn check_admission(
	tx: &mut crate::database::native::Transaction,
	tenant: &str,
	task: &aidash_domain::Task,
	target: &EntityRef,
	hold: bool,
) -> crate::Result<()> {
	use crate::apps::execution::models::subnodes::SubnodeMemberRecord;
	// A Subnode is created with its Thread, so a Thread without one never gets one
	// later and needs no lock.
	let Some(mut subnode) = SubnodeRecord::objects()
		.filter(SubnodeRecord::field_tenant().eq(tenant.to_owned()))
		.filter(SubnodeRecord::field_thread_id().eq(task.thread_id))
		.all_with_executor(&mut *tx)
		.await
		.map_err(reinhardt::core::exception::Error::from)?
		.pop()
	else {
		return Ok(());
	};
	if hold {
		// orm-query-exception: the same statement also locks the row.
		let mut subnode_query = Query::select();
		subnode_query
			.column(ColumnRef::Asterisk)
			.from(Alias::new("subnodes"))
			.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
			.and_where(Expr::col("id").eq(Expr::value(subnode.id)));
		// The permission check of a person and the creation of a Task may hold
		// this row already, under the same id. `Share` is covered by both, and
		// still excludes the writers that remove a member or end the Subnode.
		subnode = lock_order::queries::query_optional_model::<SubnodeRecord>(
			&mut *tx,
			LockResource::Subnodes,
			vec![LockKey::Uuid(subnode.id)],
			LockMode::Share,
			None,
			subnode_query,
		)
		.await?
		.ok_or_else(|| crate::Error::Conflict("Subnode removed during admission".into()))?;
	}
	if subnode.state != "active" {
		return Err(crate::Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::AuthorityChanged,
		));
	}
	let members = SubnodeMemberRecord::objects()
		.filter(SubnodeMemberRecord::field_tenant().eq(tenant.to_owned()))
		.filter(SubnodeMemberRecord::field_subnode_id().eq(subnode.id))
		.all_with_executor(&mut *tx)
		.await
		.map_err(reinhardt::core::exception::Error::from)?;
	if !members
		.iter()
		.any(|member| member.agent_id == target.id && member.agent_version == target.version)
	{
		return Err(crate::Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted,
		));
	}
	let (sql, values) = Query::select()
		.column(Alias::new("source_run_id"))
		.from(Alias::new("authorization_task_origins"))
		.and_where(Expr::col("task_id").eq(Expr::value(task.id)))
		.build(PostgresQueryBuilder);
	let Some(row) = tx.fetch_optional(&sql, convert_values(values)).await? else {
		return Err(crate::Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted,
		));
	};
	let source: Uuid = reinhardt::db::orm::QueryRow::from_backend_row(row)
		.get("source_run_id")
		.ok_or(crate::Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::WrongScope,
		))?;
	if source == subnode.creator_run_id {
		return Ok(());
	}
	let (sql, values) = Query::select()
		.columns(["agent_id", "agent_version", "thread_id"].map(Alias::new))
		.from(Alias::new("task_executions"))
		.and_where(Expr::col("id").eq(Expr::value(source)))
		.build(PostgresQueryBuilder);
	let Some(row) = tx.fetch_optional(&sql, convert_values(values)).await? else {
		return Err(crate::Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::WrongScope,
		));
	};
	let row = reinhardt::db::orm::QueryRow::from_backend_row(row);
	let thread: Uuid = row.get("thread_id").ok_or(crate::Error::ForbiddenBecause(
		aidash_domain::ForbiddenReason::WrongScope,
	))?;
	let id: String = row.get("agent_id").ok_or(crate::Error::ForbiddenBecause(
		aidash_domain::ForbiddenReason::WrongScope,
	))?;
	let version: String = row
		.get("agent_version")
		.ok_or(crate::Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::WrongScope,
		))?;
	if thread != subnode.thread_id
		|| !members
			.iter()
			.any(|member| member.agent_id == id && member.agent_version == version)
	{
		return Err(crate::Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted,
		));
	}
	Ok(())
}

impl Management<'_> {
	/// Create the host-owned parent Task representing one Work Queue item (#1536).
	///
	/// Unlike `task_for`, this Task carries no delegated Run of its own: it holds the item's
	/// Goal, anchors the item's `work_queue_item_task_id` tree in `subnode.thread_id`, and starts
	/// in `RUNNING` owned by the creating authority so child Participant Tasks can Fold into it.
	#[allow(clippy::too_many_arguments)]
	pub(crate) async fn create_item_task(
		&mut self,
		subnode: &Subnode,
		run: &RunMetadata,
		key: &str,
		title: &str,
		description: &str,
		task_model: Option<aidash_domain::TaskModel>,
		goal: Option<String>,
		source_task: Option<Uuid>,
	) -> Result<Uuid> {
		use aidash_application::ports::authorization::worker_tasks::WorkerTaskScope;

		let input = aidash_domain::NewTask {
			task_model,
			title: title.into(),
			description: description.into(),
			goal,
			requirements: json!({}),
			dependencies: vec![],
			parent_id: None,
		};
		self.access.context = json!({"thread_id": subnode.thread_id});
		let thread = self.access.thread(subnode.thread_id).await?;
		self.access.require(&thread, "task.create").await?;
		let creator = self.access.subjects.last().cloned().ok_or_else(|| {
			aidash_application::Error::Internal("an access has no acting subject".into())
		})?;
		let task = self
			.federation
			.store
			.create_task_in(
				&mut self.access.tx,
				subnode.thread_id,
				&input,
				&creator,
				Some(key),
			)
			.await?;
		let mut scope = super::worker_tasks::WorkerTasks {
			federation: self.federation,
			access: &mut *self.access,
		};
		scope.insert_origin(task.id, run.id).await?;
		let resource = scope.task_resource(&task).await?;
		scope.require(&resource, "task.read").await?;

		let tenant = self.access.identity.tenant.clone();
		crate::apps::execution::repositories::work_queue_signals::mark_work_queue_item(
			self.access.tx.native_mut(),
			&tenant,
			task.id,
		)
		.await?;
		// A replay can return the original Task. Never restart a terminal item.
		let updated = if task.status == crate::domain::TaskStatus::Open {
			let updated_row = lock_order::execute_update_returning_optional(
				&mut **self.access.tx,
				LockResource::Tasks,
				vec![LockKey::Uuid(task.id)],
				LockMode::Update,
				|update| {
					update
						.value(
							Alias::new("status"),
							crate::domain::TaskStatus::Running.as_str(),
						)
						.value(Alias::new("owner"), creator.clone())
						.value_expr(Alias::new("revision"), Expr::cust("revision + 1"))
						.and_where(Expr::col("id").eq(Expr::value(task.id)))
						.and_where(Expr::col("tenant").eq(Expr::value(tenant.clone())))
						.and_where(Expr::col("revision").eq(task.revision))
						.and_where(Expr::col("status").eq("OPEN"))
						.returning_all();
				},
			)
			.await?
			.ok_or_else(|| crate::Error::Conflict("Task changed".into()))?;
			let updated: crate::domain::Task = crate::database::Record::decode(&updated_row)?;
			Some(updated)
		} else {
			None
		};
		if let Some(source) = source_task {
			crate::apps::execution::repositories::task_pods::record_layer_source(
				self.access.tx.native_mut(),
				&tenant,
				task.id,
				source,
			)
			.await?;
		}
		// The item's parent Task is the Item itself; only its Participants see it (ADR 0221).
		let audience = aidash_domain::provenance::Audience::Item(task.id);
		if run.id == subnode.creator_run_id {
			// A single handoff publication also records the creator's output.
			crate::apps::identity::services::run_inputs::publish(
				&mut **self.access.tx,
				subnode.thread_id,
				&aidash_domain::provenance::Publication {
					content: aidash_domain::provenance::Content::new(
						aidash_domain::provenance::ContentKind::Task,
						task.id,
					),
					producer: Some(run.id),
					audience,
					subnode_handoff: true,
				},
			)
			.await?;
		} else {
			self.federation
				.store
				.record_output_in_to(
					&mut self.access.tx,
					Some(run.id),
					subnode.thread_id,
					"task",
					task.id,
					audience,
				)
				.await?;
		}
		// Emit after run_inputs::publish so AdvisoryRunInput (2035) precedes Events (3490).
		if let Some(updated) = updated {
			self.federation
				.store
				.event(
					&mut self.access.tx,
					Some(updated.thread_id),
					"task.updated",
					json!(updated),
				)
				.await?;
		}
		Ok(task.id)
	}

	/// Create and delegate a child Participant Task inside a Work Queue item's Task tree.
	#[allow(clippy::too_many_arguments)]
	pub(crate) async fn task_for_in_item(
		&mut self,
		subnode: &Subnode,
		agent: &EntityRef,
		run: &RunMetadata,
		key: &str,
		title: &str,
		request: &str,
		task_model: Option<aidash_domain::TaskModel>,
		parent_item_task: Uuid,
		predecessor_layer_task: Option<Uuid>,
	) -> Result<(Uuid, EntityRef)> {
		self.task_for_with_parent(
			subnode,
			agent,
			run,
			key,
			title,
			request,
			None,
			task_model,
			None,
			Some(parent_item_task),
			Some(parent_item_task),
			predecessor_layer_task,
			None,
			None,
			None,
		)
		.await
	}

	/// Create and delegate a fresh short-lived Task for a Delivery Follow-up (ADR 0274).
	/// Runs under the exact pinned Exit Agent binding with no Goal Judge, no parent
	/// Work Queue Item Task, its own fresh Task Layer, and a private audience scoped
	/// strictly to the creating Run (never Subnode-wide).
	#[allow(clippy::too_many_arguments)]
	pub(crate) async fn task_for_follow_up(
		&mut self,
		subnode: &Subnode,
		agent: &EntityRef,
		run: &RunMetadata,
		key: &str,
		title: &str,
		request: &str,
		task_model: Option<aidash_domain::TaskModel>,
		external_seat: Option<&aidash_domain::external_agent::ExternalAgentSnapshot>,
		task_id: Uuid,
	) -> Result<(Uuid, EntityRef)> {
		self.task_for_with_parent(
			subnode,
			agent,
			run,
			key,
			title,
			request,
			None,
			task_model,
			None,
			None,
			None,
			None,
			external_seat,
			Some(task_id),
			Some(run.id),
		)
		.await
	}

	/// Create and delegate a child External Agent Participant Task inside a Work Queue item.
	#[allow(clippy::too_many_arguments)]
	pub(crate) async fn task_for_in_item_external(
		&mut self,
		subnode: &Subnode,
		seat: &aidash_domain::external_agent::ExternalAgentSnapshot,
		run: &RunMetadata,
		key: &str,
		title: &str,
		request: &str,
		parent_item_task: Uuid,
		predecessor_layer_task: Option<Uuid>,
	) -> Result<(Uuid, EntityRef)> {
		self.task_for_with_parent(
			subnode,
			&seat.entry,
			run,
			key,
			title,
			request,
			None,
			None,
			None,
			Some(parent_item_task),
			Some(parent_item_task),
			predecessor_layer_task,
			Some(seat),
			None,
			None,
		)
		.await
	}

	/// Create and delegate a standalone External Agent seat Task (ADR 0252 §1).
	#[allow(clippy::too_many_arguments)]
	pub(crate) async fn task_for_external(
		&mut self,
		subnode: &Subnode,
		seat: &aidash_domain::external_agent::ExternalAgentSnapshot,
		run: &RunMetadata,
		key: &str,
		title: &str,
		request: &str,
	) -> Result<(Uuid, EntityRef)> {
		self.task_for_with_parent(
			subnode,
			&seat.entry,
			run,
			key,
			title,
			request,
			None,
			None,
			None,
			None,
			None,
			None,
			Some(seat),
			None,
			None,
		)
		.await
	}

	#[allow(clippy::too_many_arguments)]
	pub(crate) async fn task_for(
		&mut self,
		subnode: &Subnode,
		agent: &EntityRef,
		run: &RunMetadata,
		key: &str,
		title: &str,
		request: &str,
		journal_range: Option<aidash_domain::subnodes::JournalRange>,
		task_model: Option<aidash_domain::TaskModel>,
		goal: Option<String>,
	) -> Result<(Uuid, EntityRef)> {
		self.task_for_with_parent(
			subnode,
			agent,
			run,
			key,
			title,
			request,
			journal_range,
			task_model,
			goal,
			None,
			None,
			None,
			None,
			None,
			None,
		)
		.await
	}

	#[allow(clippy::too_many_arguments)]
	async fn task_for_with_parent(
		&mut self,
		subnode: &Subnode,
		agent: &EntityRef,
		run: &RunMetadata,
		key: &str,
		title: &str,
		request: &str,
		journal_range: Option<aidash_domain::subnodes::JournalRange>,
		task_model: Option<aidash_domain::TaskModel>,
		goal: Option<String>,
		parent_id: Option<Uuid>,
		work_queue_item_task_id: Option<Uuid>,
		predecessor_layer_task: Option<Uuid>,
		external_seat: Option<&aidash_domain::external_agent::ExternalAgentSnapshot>,
		fixed_task_id: Option<Uuid>,
		private_audience_run: Option<Uuid>,
	) -> Result<(Uuid, EntityRef)> {
		use aidash_application::ports::authorization::worker_tasks::WorkerTaskScope;
		if let Some(range) = journal_range {
			if range.from_seq > range.through_seq || range.through_seq > i64::MAX as u64 {
				return Err(aidash_application::Error::Invalid(
					"invalid journal range".into(),
				));
			}
			crate::apps::execution::models::context_journal::RunContextJournal::require_events(
				&mut **self.access.tx.native_mut(),
				run.id,
				crate::database::lock_order::LockMode::Share,
			)
			.await?;
			let count: i64 = crate::database::native::query_scalar(
				&Query::select()
					.expr(Expr::cust("COUNT(*)"))
					.from(Alias::new("run_context_events"))
					.and_where(Expr::col("run_id").eq(Expr::value(run.id)))
					.and_where(
						Expr::col("seq").is_in([range.from_seq as i64, range.through_seq as i64]),
					)
					.to_string(PostgresQueryBuilder),
			)
			.scalar_one(&mut **self.access.tx.native_mut())
			.await?;
			let expected = if range.from_seq == range.through_seq {
				1
			} else {
				2
			};
			if count != expected {
				return Err(aidash_application::Error::Invalid(
					"journal range is outside the creating Run's Context Journal".into(),
				));
			}
		}
		// tasks_parent_thread requires a same-Thread parent. Provenance
		// instead records the creator Run in authorization_task_origins, unless the caller
		// explicitly binds a same-Thread Work Queue Item Task as parent.
		let input = aidash_domain::NewTask {
			task_model,
			title: title.into(),
			description: request.into(),
			goal,
			requirements: json!({}),
			dependencies: vec![],
			parent_id,
		};
		self.access.context = json!({"thread_id":subnode.thread_id});
		let thread = self.access.thread(subnode.thread_id).await?;
		self.access.require(&thread, "task.create").await?;
		let creator = self.access.subjects.last().cloned().ok_or_else(|| {
			aidash_application::Error::Internal("an access has no acting subject".into())
		})?;
		let task = if let Some(fixed_id) = fixed_task_id {
			self.federation
				.store
				.create_task_with_id_in(
					&mut self.access.tx,
					subnode.thread_id,
					&input,
					&creator,
					Some(key),
					fixed_id,
				)
				.await?
		} else {
			self.federation
				.store
				.create_task_in(
					&mut self.access.tx,
					subnode.thread_id,
					&input,
					&creator,
					Some(key),
				)
				.await?
		};
		if run.agent_id == aidash_domain::tool::conductor::ID {
			crate::authorization::execution::conductor::require_handoff_reads_for(
				self.access,
				run,
				agent,
				external_seat.is_some(),
				&subnode.node,
				&task,
			)
			.await?;
		}
		if let Some(range) = journal_range {
			let range_value = serde_json::to_value(range)?;
			lock_order::execute_update_for_mode(
				self.access.tx.as_mut(),
				LockResource::Tasks,
				vec![LockKey::Uuid(task.id)],
				LockMode::Update,
				true,
				|update| {
					update
						.value_expr(Alias::new("journal_range"), Expr::value(range_value))
						.and_where(Expr::col("id").eq(Expr::value(task.id)));
				},
			)
			.await?;
			crate::apps::identity::services::run_inputs::record_run_read(
				self.access.tx.as_mut(),
				run.id,
				run.thread_id,
				run.id,
			)
			.await?;
		}
		if let Some(item_task_id) = work_queue_item_task_id {
			let tenant = self.access.identity.tenant.clone();
			lock_order::execute_update_for_mode(
				self.access.tx.as_mut(),
				LockResource::Tasks,
				vec![LockKey::Uuid(task.id)],
				LockMode::Update,
				true,
				|update| {
					update
						.value_expr(
							Alias::new("work_queue_item_task_id"),
							Expr::value(item_task_id),
						)
						.and_where(Expr::col("id").eq(Expr::value(task.id)))
						.and_where(Expr::col("tenant").eq(Expr::value(tenant)));
				},
			)
			.await?;
		}
		if let Some(predecessor) = predecessor_layer_task {
			crate::apps::execution::repositories::task_pods::hand_over(
				self.access.tx.native_mut(),
				predecessor,
				task.id,
			)
			.await?;
		}
		let mut scope = super::worker_tasks::WorkerTasks {
			federation: self.federation,
			access: &mut *self.access,
		};
		scope.insert_origin(task.id, run.id).await?;
		let actual = scope.created_origin(task.id).await?;
		let identity = scope.identity();
		if actual.source_run_id != run.id
			|| actual.authority.tenant != identity.tenant
			|| actual.authority.root_subject != identity.subject
			|| actual.authority.subject_chain != scope.subjects()
		{
			// The call caused this, as for `task_create`: the model hears it instead of the Run
			// failing, and a new call creates a new task.
			return Err(aidash_application::Error::ToolRefused(
				aidash_domain::coordination::task::TaskRefusal::OriginDiffers.refused(),
			));
		}
		let resource = scope.task_resource(&task).await?;
		scope.require(&resource, "task.read").await?;
		scope.require(&resource, "task.delegate").await?;
		let assigned_agent = agent.clone();
		if let Some(existing) = scope.execution_grant(task.id).await? {
			let mut chain = scope.subjects().to_vec();
			if external_seat.is_none() {
				chain.push(aidash_domain::agent_subject(
					&subnode.node,
					&agent.id,
					&agent.version,
				));
			}
			if existing.subject_chain != chain || existing.credential_id != identity.credential_id {
				return Err(aidash_application::Error::ToolRefused(
					aidash_domain::coordination::task::TaskRefusal::DelegatedUnderOtherAuthority
						.refused(),
				));
			}
		} else if let Some(seat) = external_seat {
			crate::apps::identity::services::execution::delegate_external_in(
				self.federation,
				self.access,
				task.id,
				seat,
			)
			.await?;
		} else {
			scope.delegate(task.id, agent).await?;
		}
		// A Delivery Follow-up Task stays privately scoped to its creator Run (ADR 0274);
		// a Participant Task inside a Work Queue item is Item content; other Subnode Tasks
		// reach the whole Subnode (ADR 0221).
		let audience = match (work_queue_item_task_id, private_audience_run) {
			(_, Some(creator_run)) => aidash_domain::provenance::Audience::Run(creator_run),
			(Some(item), None) => aidash_domain::provenance::Audience::Item(item),
			(None, None) => aidash_domain::provenance::Audience::Subnode(subnode.id.0),
		};
		if private_audience_run.is_none() && run.id == subnode.creator_run_id {
			// A single handoff publication also records the creator's output.
			crate::apps::identity::services::run_inputs::publish(
				&mut **self.access.tx,
				subnode.thread_id,
				&aidash_domain::provenance::Publication {
					content: aidash_domain::provenance::Content::new(
						aidash_domain::provenance::ContentKind::Task,
						task.id,
					),
					producer: Some(run.id),
					audience,
					subnode_handoff: true,
				},
			)
			.await?;
		} else {
			self.federation
				.store
				.record_output_in_to(
					&mut self.access.tx,
					Some(run.id),
					subnode.thread_id,
					"task",
					task.id,
					audience,
				)
				.await?;
		}
		Ok((task.id, assigned_agent))
	}
}
