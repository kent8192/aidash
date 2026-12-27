//! A tool authority lease retains current policy, credentials, and its transaction.
use crate::Result;
use aidash_domain::{
	HumanRequest, RunMetadata, Task,
	agent_plugin::PluginTools,
	external_agent::DirectionSource,
	federation::tool_lists::{OwnedRemoteToolLists, ToolList},
	policy::Resource,
	registry::{EntityRef, Entry, bindings::BindingSnapshot},
};
use async_trait::async_trait;
use serde_json::Value;
use uuid::Uuid;

/// Authority supplied by the Subnode that owns the executing Task.
pub struct MemberAuthority {
	pub allowance: aidash_domain::subnodes::Allowance,
	pub conducted: bool,
	pub routed: Option<Vec<&'static str>>,
	pub tool_shape: Option<aidash_domain::topology::team::TeamToolShape>,
}

/// Coordination tools and static role shape returned by `filter_subnode`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubnodeCoordination {
	pub tools: Vec<&'static str>,
	pub tool_shape: Option<aidash_domain::topology::team::TeamToolShape>,
}

impl MemberAuthority {
	pub fn coordination(&self) -> &[&'static str] {
		if let Some(tools) = &self.routed {
			tools
		} else if self.conducted {
			aidash_domain::subnodes::CONDUCTED_TOOLS
		} else {
			aidash_domain::subnodes::COORDINATION_TOOLS
		}
	}
	pub fn subnode_coordination(&self) -> SubnodeCoordination {
		SubnodeCoordination {
			tools: self.coordination().to_vec(),
			tool_shape: self.tool_shape,
		}
	}
}

#[async_trait]
pub trait AgentToolRepository: Send + Sync {
	fn is_remote(&self) -> bool;
	/// The admitted Binding snapshot of the Run being authorized.
	fn binding_snapshot(&self) -> Option<&BindingSnapshot>;
	/// The plugin tools the Run pinned at its first step; `None` before it pinned any.
	fn plugin_tools(&self) -> Option<&PluginTools>;
	/// Current policy, credentials and grant for one decision. The scope borrows the
	/// task's token, so nothing can reach a provider before [`AgentToolScope::finish`].
	async fn lease<'a>(
		&'a self,
		outside: &'a mut crate::OutsideTx,
	) -> Result<Box<dyn AgentToolScope + 'a>>;
	/// Ask the Home of a remote Run for its current description, outside any
	/// scope, and act on it from then on. `false` when the Home no longer
	/// describes the Run.
	async fn replace_remote_authority(&self, outside: &mut crate::OutsideTx) -> Result<bool>;
	/// Whether the Home records `task` as an output of the Remote Grant that
	/// started this Run (#654): a Task the Run created there, which it may hand
	/// on. Asked only for a Run started by a Remote Grant, outside any lease.
	async fn grant_output(&self, outside: &mut crate::OutsideTx, task: Uuid) -> Result<bool>;
}
#[async_trait]
pub trait AgentToolScope: Send {
	/// None outside a Subnode; a dissolved Subnode or removed member is refused.
	async fn subnode_allowance(&mut self) -> Result<Option<MemberAuthority>>;
	/// End the scope with the outcome of its decision.
	async fn finish(self: Box<Self>, result: Result<()>) -> Result<()>;
	/// The Federation tool lists of a remote Run, from the Home's Request that the last
	/// [`AgentToolRepository::replace_remote_authority`] read from its fresh description (no further network
	/// call) and the receiving Node's own Node Registration of the Home. `None` when the Home
	/// shares the receiver's Tenant, so the lists do not apply.
	async fn remote_tool_lists(&mut self) -> Result<Option<OwnedRemoteToolLists>>;
	/// The receiving Node's Federation Tool Block for the Home of a remote Run, read from its
	/// own Node Registration alone. `None` when it registers no such Node.
	async fn remote_tool_block(&mut self) -> Result<Option<ToolList>>;
	fn context(&self) -> &Value;
	fn subjects(&self) -> &[String];
	fn resource(&self, kind: &str, id: &str, attributes: Value) -> Resource;
	/// Admit a Registry entry for the call of `tool`; a policy denial names that tool.
	async fn catalog(&mut self, reference: &EntityRef, action: &str, tool: &str) -> Result<Entry>;
	/// An effect of a mixed-effect Preinstalled tool needs an explicit approval.
	async fn require_effect_approval(&mut self, _reference: &EntityRef) -> Result<()> {
		Err(crate::Error::Internal(
			"this host does not implement the operation".into(),
		))
	}
	async fn require(&mut self, resource: &Resource, action: &str) -> Result<()>;
	/// Whether the policy explicitly denies `action` on `resource` for any
	/// subject of the current authority. A missing allow is not a denial.
	async fn explicitly_denied(&mut self, resource: &Resource, action: &str) -> Result<bool>;
	/// A Task named by a delegation may explain a refused read when that Run created it.
	async fn task_read(&mut self, task: Uuid, delegating_run: Option<&RunMetadata>)
	-> Result<Task>;
	async fn task_resource(&mut self, task: &Task) -> Result<Resource>;

	/// Read the exact source through the current Run’s initiating person and authority.
	async fn external_agent_direction(
		&mut self,
		source: &DirectionSource,
	) -> Result<Option<String>>;

	async fn memory_resource(&mut self, run: &RunMetadata) -> Result<Resource>;

	async fn human_request(&mut self, run: &RunMetadata, id: Uuid) -> Result<Option<HumanRequest>>;
	async fn human_resource(&mut self, request: &HumanRequest) -> Result<Resource>;
}
