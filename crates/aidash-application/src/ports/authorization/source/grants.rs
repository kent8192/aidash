//! Source grant scopes preserve current actor authority, shared leases and command serialization.
use crate::{
	Result,
	authorization::source::grants::{DependencyChecks, GrantPeerCache},
	ports::authorization::{
		home::HomeScope,
		source::{SourceAuthorityScope, SourcePeerScope},
	},
	registry::DefinitionValidation,
};
use aidash_domain::{
	Task,
	federation::{
		dependencies::Input,
		execution::{Inspection, PrepareInput, home::Grant},
		route::Route,
		tool_lists::FederationToolRequest,
	},
	identity::execution::ExecutionPrincipal,
	semantic::remote::{Binding, Request},
};
use async_trait::async_trait;
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::{sync::Arc, time::Duration};
use uuid::Uuid;
#[async_trait]
pub trait GrantScope: HomeScope + SourceAuthorityScope + SourcePeerScope + Sized {
	/// The address of the Home Node that issued the grant, known once the
	/// task's Thread has been read in this scope.
	fn home_address(&self) -> String;
	/// Written by the topology handoff in the transaction that creates its child Task.
	async fn node_handoff(
		&mut self,
		_task: Uuid,
	) -> Result<Option<aidash_domain::federation::execution::node_handoff::NodeHandoff>> {
		Ok(None)
	}
	async fn require_discoverable_agent(
		&mut self,
		receiver: &aidash_domain::nodes::NodeAddress,
		agent: &aidash_domain::registry::EntityRef,
	) -> Result<()>;
	/// What the Home's Node Registration of `receiver` asks it to let this grant's
	/// Runs use (ADR 0139), read now. `None` when the Home registers no such Node,
	/// as for a receiver of the Home's own Tenant, whose Nodes need no registration.
	async fn registered_tool_request(
		&mut self,
		receiver: &str,
	) -> Result<Option<FederationToolRequest>>;
	/// The tools the Home's people allowed this grant's Run for that Run only (ADR 0139),
	/// merged into the Request its Description carries. None unless an ask was answered.
	async fn run_only_tool_request(
		&mut self,
		_grant: Uuid,
	) -> Result<aidash_domain::federation::tool_lists::ToolList> {
		Ok(Default::default())
	}
	fn replace_subjects(&mut self, subjects: Vec<String>);
	fn append_subject(&mut self, subject: String);
	/// Record a refusal after policy evaluation but before peer admission.
	async fn record_refusal(
		&mut self,
		resource: &aidash_domain::policy::Resource,
		reason: &str,
	) -> Result<()>;
	async fn inherit_task_origin(&mut self, id: Uuid) -> Result<()>;
	/// Whether the owning Thread belongs to a Subnode.
	async fn is_subnode_thread(&mut self, thread: Uuid) -> Result<bool>;
	async fn command_lock(&mut self, id: Uuid) -> Result<()>;
	async fn current_grant(&mut self, id: Uuid) -> Result<Grant>;
	async fn live(&mut self, id: Uuid) -> Result<bool>;
	/// `exclusive` for a caller that goes on to write the Task.
	async fn locked_task(&mut self, id: Uuid, exclusive: bool) -> Result<Task>;
	/// Limit dependency traversal to evidence already fetched outside this scope.
	fn set_dependency_checks(&mut self, checks: Option<DependencyChecks>);
	/// Roll back a read-only pass and release its locks before contacting a peer.
	async fn release_probe(self) -> Result<()>;
	async fn grant_reads_visible(&mut self, id: Uuid) -> Result<bool>;
	async fn semantic_binding(
		&mut self,
		task: &Task,
		node: &str,
		inspection: &Inspection,
		request: &Request,
	) -> Result<Binding>;
	/// Preserve ON CONFLICT DO NOTHING and the database-clock TTL on the current transaction.
	async fn insert_grant(
		&mut self,
		input: &PrepareInput,
		task: &Task,
		metadata: &Value,
	) -> Result<u64>;
	async fn persist_semantic(&mut self, id: Uuid, semantic: &Value) -> Result<()>;
	/// The grant `id` of `task` that the caller made itself, locked.
	async fn revocation_grant(&mut self, task: Uuid, id: Uuid) -> Result<Option<Grant>>;
	async fn revoke_locked(&mut self, id: Uuid) -> Result<()>;
	async fn event(&mut self, thread: Uuid, kind: &str, data: Value) -> Result<()>;
	/// Rejected effects retain durable denial audit behavior; cancellation drops the physical transaction.
	async fn finish(self, result: Result<()>) -> Result<()>;
}
#[async_trait]
pub trait GrantRepository: Send + Sync {
	type Scope: GrantScope;
	/// The scope of an actor's own request, which keeps the token until it ends.
	type SourceScope<'o>: GrantScope
	where
		Self: 'o;
	fn peer_cache(&self) -> Arc<GrantPeerCache>;
	async fn check_dependency(
		&self,
		route: &Route,
		input: &Input,
		remaining: Duration,
	) -> crate::ports::federation::dependencies::Check;
	fn source_node_id(&self) -> &str;
	fn source_identity(&self) -> Option<ExecutionPrincipal>;
	fn validation(&self) -> DefinitionValidation;
	/// Refuse the Task of an onward handoff once the receiving Run that issued it
	/// no longer holds its parent grant. This may ask another Node, so it runs
	/// before the scope opens; the route itself never changes.
	async fn require_onward_parent(
		&self,
		_outside: &mut crate::OutsideTx,
		_tenant: &str,
		_task: Uuid,
	) -> Result<()> {
		Ok(())
	}
	async fn source_begin<'o>(
		&'o self,
		outside: &'o mut crate::OutsideTx,
	) -> Result<Self::SourceScope<'o>>;
	async fn source_grant(
		&self,
		outside: &mut crate::OutsideTx,
		id: Uuid,
		node: &str,
	) -> Result<Option<Grant>>;
	/// Saved authority deliberately reconstructs no browser session. The scope
	/// goes to the native adapter, which takes the token again for as long as it
	/// keeps the scope.
	async fn begin_grant(
		&self,
		outside: &mut crate::OutsideTx,
		grant: &Grant,
	) -> Result<Self::Scope>;
	async fn source_request<T: DeserializeOwned + Send>(
		&self,
		home: &str,
		node: &str,
		path: &str,
		input: &Value,
		identity: &ExecutionPrincipal,
	) -> Result<T>;
}
