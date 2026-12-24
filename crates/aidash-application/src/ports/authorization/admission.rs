//! Scoped admission keeps task/run/grant/delegation effects in one authority transaction.
use crate::{Result, ports::authorization::ExecutionGrantSession};
use aidash_domain::{
	Task,
	federation::Delegation,
	identity::execution::ExecutionGrant,
	policy::{PolicyBundle, Resource},
	registry::{AgentConfig, EntityRef, Entry},
};
use async_trait::async_trait;
use uuid::Uuid;
#[async_trait]
pub trait ExecutionAdmissionSession: ExecutionGrantSession {
	fn node_id(&self) -> &str;
	/// The address of the Node the Thread belongs to, which executes its Tasks.
	async fn thread_node(&mut self, thread: Uuid) -> Result<aidash_domain::nodes::NodeAddress>;
	fn bundle(&self) -> &PolicyBundle;
	async fn task(&mut self, id: Uuid) -> Result<Option<Task>>;
	/// Verify Subnode membership and task origin under the membership lock.
	async fn subnode_admission(&mut self, task: &Task, agent: &EntityRef) -> Result<()>;
	/// `require` for a write on the Task that [`Self::claim`] or
	/// [`Self::claim_external`] follows with. The claim itself locks the Task's
	/// Subnode and checks it again, so this check may read the Subnode without
	/// holding it. Nothing else may use it.
	async fn require_before_claim(&mut self, resource: &Resource, action: &str) -> Result<()> {
		self.require(resource, action).await
	}
	async fn task_resource(&mut self, task: &Task) -> Result<Resource>;
	async fn require_live_agent(&mut self, task: Uuid, agent: &EntityRef) -> Result<()>;
	async fn executable_entry(&mut self, agent: &EntityRef) -> Result<Entry>;
	/// Resolve an executor selector on the Task's Node before it owns the Task.
	async fn latest_executor(&mut self, _agent: &EntityRef) -> Result<EntityRef> {
		Err(crate::Error::Internal(
			"this host does not implement the operation".into(),
		))
	}

	/// A pinned Decider's current entry, once the Run's subject may invoke it on
	/// this Node (`decision.invoke`): its Catalog Approval.
	async fn active_installation(&mut self, entry: &Entry) -> Result<bool>;
	async fn check_pinned_installation(&mut self, entry: &Entry) -> Result<()>;
	async fn bindings(
		&mut self,
		_task_model: Option<&aidash_domain::TaskModel>,
		entry: &Entry,
	) -> Result<aidash_domain::registry::bindings::BindingSnapshot> {
		let _ = entry;
		Err(crate::Error::Invalid(
			"Binding admission adapter is required".into(),
		))
	}
	async fn prepare_thread(
		&mut self,
		task: &Task,
		config: &AgentConfig,
		agent: &str,
	) -> Result<Option<Uuid>>;
	/// Prepare a Working Area thread for a direct External Agent seat (ADR 0252).
	async fn prepare_external_thread(
		&mut self,
		_task: &Task,
		_entry: &Entry,
	) -> Result<Option<Uuid>> {
		Ok(None)
	}
	async fn claim(
		&mut self,
		task: &Task,
		revision: i64,
		subject: &str,
		entry: &Entry,
		snapshot: &aidash_domain::registry::bindings::BindingSnapshot,
	) -> Result<Task>;
	/// Claim a Task directly for an External Agent seat without an internal
	/// `BindingSnapshot` or Aidash model (ADR 0252).
	async fn claim_external(
		&mut self,
		_task: &Task,
		_revision: i64,
		_owner: &str,
		_entry: &Entry,
		_seat: &aidash_domain::external_agent::ExternalAgentSnapshot,
	) -> Result<Task> {
		Err(crate::Error::Internal(
			"this host does not implement the operation".into(),
		))
	}
	async fn claimed_run(&mut self, task: Uuid) -> Result<Uuid>;
	async fn persist_grant(&mut self, grant: &ExecutionGrant) -> Result<()>;
	/// Pins the Plan Connection of the grant's delegation-chain root for every
	/// Plan Connection model the snapshot selects (ADR 0007). `federated` is
	/// set when the task inherited a remote origin; such a Run never uses one.
	async fn admit_plan_connections(
		&mut self,
		grant: &ExecutionGrant,
		snapshot: &aidash_domain::registry::bindings::BindingSnapshot,
		federated: bool,
	) -> Result<()>;
	async fn dashboard_origin(&mut self, credential: Uuid) -> Result<Option<(Uuid, Uuid)>>;
	async fn persist_dashboard_origin(
		&mut self,
		run: Uuid,
		identity: Uuid,
		mapping: Uuid,
	) -> Result<()>;
	async fn admit_thread(
		&mut self,
		task: &Task,
		run: Uuid,
		thread: Option<Uuid>,
		config: &AgentConfig,
		agent: &str,
	) -> Result<()>;
	/// Bind a Working Area for a direct External Agent seat (ADR 0252).
	async fn admit_external_thread(
		&mut self,
		_task: &Task,
		_run: Uuid,
		_thread: Option<Uuid>,
		_entry: &Entry,
	) -> Result<()> {
		Ok(())
	}
	async fn local_delegation(&mut self, task: Uuid, agent: &EntityRef) -> Result<Delegation>;
	async fn delegation_event(&mut self, thread: Uuid, delegation: &Delegation) -> Result<()>;
}
