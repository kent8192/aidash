//! Guard checks borrow the worker's retained credential, policy, and source leases.
use crate::Result;
use aidash_domain::{
	RunMetadata, Task,
	policy::{PolicyBundle, Resource},
	registry::{EntityRef, Entry},
};
use async_trait::async_trait;
use uuid::Uuid;
/// What the Use Recheck needs: the current Catalog Approval and policy over the
/// definitions a Run uses, and the Binding it was admitted with. Nothing
/// federated, so a caller that only holds an `Access` can implement it.
#[async_trait]
pub trait UseRecheckScope: Send {
	fn node_id(&self) -> &str;
	async fn catalog(&mut self, reference: &EntityRef, action: &str) -> Result<Entry>;
	/// Existence and current Catalog Approval, independent of subject policy.
	async fn reference_embedding_available(&mut self, _reference: &EntityRef) -> Result<bool> {
		Err(crate::Error::Internal(
			"this host does not implement the operation".into(),
		))
	}
	/// [`Self::catalog`] for a closure definition that only the closure agents
	/// `users` use directly, so its Catalog Approval restriction applies to them.
	async fn closure_catalog(
		&mut self,
		reference: &EntityRef,
		action: &str,
		users: &[EntityRef],
	) -> Result<Entry>;
	/// Read exact metadata under current `registry.read`, independently of invocation approval.
	async fn metadata(&mut self, reference: &EntityRef) -> Result<Entry>;
	/// Read a release-owned optional tool descriptor without granting use.
	async fn optional_tool_metadata(&mut self, reference: &EntityRef) -> Result<Entry> {
		self.catalog(reference, "registry.read").await
	}
	async fn binding_snapshot(
		&mut self,
		_: &RunMetadata,
	) -> Result<aidash_domain::registry::bindings::BindingSnapshot> {
		Err(crate::Error::Invalid(
			"Run has no admitted Binding snapshot".into(),
		))
	}
	/// Pinned External Agent seat snapshot when the Run executes directly over ACP (ADR 0252).
	async fn external_agent_seat(
		&mut self,
		_: &RunMetadata,
	) -> Result<Option<aidash_domain::external_agent::ExternalAgentSnapshot>> {
		Ok(None)
	}
}
/// Why [`RunGuardScope::run_visible`] refused a Run, named by the check that refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunRefusal {
	/// The current authority refuses `check` (the Run's own policy, or a read it recorded). A
	/// change of authority on the Run's Node lifts it, so the Run pauses for a person.
	Authority { check: String },
	/// A source the Run read no longer exists or was withdrawn. No person can lift it.
	Removed { check: String },
}

#[async_trait]
pub trait RunGuardScope: UseRecheckScope {
	fn bundle(&self) -> &PolicyBundle;
	async fn run_visible(&mut self, run: &RunMetadata) -> Result<bool>;
	/// What the `run_visible` that just refused found. An error means the refusal could be a Node
	/// that did not answer, and stays the caller's to classify.
	async fn run_refusal(&mut self, _run: &RunMetadata) -> Result<RunRefusal> {
		Ok(RunRefusal::Authority {
			check: "run.read".into(),
		})
	}
	async fn task_read(&mut self, task: Uuid) -> Result<Task>;
	async fn task_resource(&mut self, task: &Task) -> Result<Resource>;
	async fn require(&mut self, resource: &Resource, action: &str) -> Result<()>;
	async fn require_live(&mut self, task: Uuid, agent: &EntityRef) -> Result<()>;
	async fn check_pinned(&mut self, entry: &Entry) -> Result<()>;
	async fn context_authority(&mut self, run: &RunMetadata) -> Result<()>;
}
