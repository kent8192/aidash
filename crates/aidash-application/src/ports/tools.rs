//! Tool effects retain the execution identity and the original idempotency keys.
use crate::Result;
use crate::tenant_secrets::{CallSecret, SecretCall};
use aidash_domain::{
	HumanRequest, NewTask, Task,
	agent_plugin::{ListedTool, PluginFile, PluginName, RemoteServer, ServerName, StdioServer},
	exposure::DirectSkill,
	provider::ToolSpec,
	registry::{EntityRef, Search, SkillFile},
	tool::ToolConfig,
};
use async_trait::async_trait;
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::Arc;
use uuid::Uuid;

#[async_trait]
pub trait ToolTransport: Send + Sync {
	/// `secret` is the person's OAuth Connection, or the named Tenant Secret already checked
	/// against the endpoint's host. A self-hosted transport sends the value as
	/// the bearer credential; a brokered one sends the call to the broker and
	/// never reads a value.
	async fn invoke(
		&self,
		outside: &mut crate::OutsideTx,
		configuration: &ToolConfig,
		input: Value,
		key: &str,
		secret: Option<&CallSecret>,
	) -> Result<Value>;
}

/// Names one remote server of one Agent Plugin copy a Run takes in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginServer {
	pub plugin: PluginName,
	/// The [`aidash_domain::agent_plugin::AgentPluginRef::digest`] of the copy.
	pub digest: String,
	pub server: ServerName,
}

/// Why a server could not be listed, beyond a refused destination
/// ([`Error::ForbiddenBecause`](crate::Error::ForbiddenBecause)) and the deadline the caller enforces.
/// [`Display`](std::fmt::Display) is the cause code a Run's findings carry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ListFailure {
	#[error("unreachable")]
	Unreachable,
	#[error("initialize_failed")]
	InitializeFailed,
	#[error("invalid_response")]
	InvalidResponse,
	#[error("mcp_listing_too_large: MCP tool listing exceeds 1 MiB")]
	ListingTooLarge,
	#[error("timeout: MCP tool listing exceeded 15 seconds")]
	ListingTimeout,
}

impl ListFailure {
	pub const fn code(self) -> &'static str {
		match self {
			Self::Unreachable => "unreachable",
			Self::InitializeFailed => "initialize_failed",
			Self::InvalidResponse => "invalid_response",
			Self::ListingTooLarge => "mcp_listing_too_large",
			Self::ListingTimeout => "timeout",
		}
	}
}

impl From<ListFailure> for crate::Error {
	fn from(failure: ListFailure) -> Self {
		Self::Port(Box::new(failure))
	}
}

/// Replica memory pressure used to admit new MCP sessions.
pub trait McpMemoryShortage: Send + Sync {
	fn memory_short(&self) -> bool;
}

#[derive(Debug, thiserror::Error)]
#[error("MCP session fair share is {share} sessions per Tenant while replica memory is short")]
pub struct McpSessionMemoryShort {
	pub share: usize,
}

impl McpSessionMemoryShort {
	pub const CODE: &str = "mcp_session_memory_short";
}

/// A Run's MCP sessions with the remote servers of its Agent Plugins. `auth` carries the
/// chain-root person's Connection; a cached session reads a fresh bearer per request.
/// Implementations keep one
/// session per Run and server, reopen it when it is missing, and never fail a Run for its absence.
///
/// A refused destination is [`Error::ForbiddenBecause`](crate::Error::ForbiddenBecause). `list` reports every
/// ordinary failure as a [`ListFailure`] (through `From`). Authentication challenges use
/// structured [`Error::Invalid`](crate::Error::Invalid) values with a canonical resource,
/// so the Run can retain a connection finding and re-list after consent.
/// Tool calls return definitive failures as results and report delivery failures through the
/// application error type. `replay_safe` comes from the Run's pinned tool contract.
#[async_trait]
pub trait PluginSessions: Send + Sync {
	/// A view that attributes new sessions to the Tenant holding them.
	fn for_tenant(&self, _tenant: &str) -> Option<Arc<dyn PluginSessions>> {
		None
	}

	/// `tools/list` over the Run's session, opening it when needed.
	async fn list(
		&self,
		outside: &mut crate::OutsideTx,
		run: Uuid,
		server: &PluginServer,
		config: &RemoteServer,
		auth: Option<&CallSecret>,
	) -> Result<Vec<ListedTool>>;
	/// `tools/call` over the Run's session. When the session had to be (re)opened, the
	/// implementation lists tools first and refuses with `OutsideRefusal::CapabilityChanged`
	/// if the tool's schema digest differs from `schema_digest`. The result mirrors
	/// [`ToolTransport`]: `{"is_error":true,"content":…}` for an MCP error result, otherwise the
	/// serialized result.
	#[allow(clippy::too_many_arguments)]
	async fn call(
		&self,
		outside: &mut crate::OutsideTx,
		run: Uuid,
		server: &PluginServer,
		config: &RemoteServer,
		tool: &str,
		schema_digest: &str,
		replay_safe: bool,
		arguments: Value,
		key: &str,
		auth: Option<&CallSecret>,
	) -> Result<Value>;
	/// One wire round only. Modern input requests are returned to the harness;
	/// legacy requests are delivered to `inputs` while the call remains open.
	#[allow(clippy::too_many_arguments)]
	async fn round(
		&self,
		outside: &mut crate::OutsideTx,
		run: Uuid,
		server: &PluginServer,
		config: &RemoteServer,
		tool: &str,
		schema_digest: &str,
		replay_safe: bool,
		arguments: Value,
		key: &str,
		checkpoint: Option<&aidash_domain::agent_plugin::interaction::CallCheckpoint>,
		inputs: Option<Arc<dyn PluginInputs>>,
		auth: Option<&CallSecret>,
	) -> Result<aidash_domain::agent_plugin::interaction::ToolRound> {
		let _ = (checkpoint, inputs);
		self.call(
			outside,
			run,
			server,
			config,
			tool,
			schema_digest,
			replay_safe,
			arguments,
			key,
			auth,
		)
		.await
		.map(aidash_domain::agent_plugin::interaction::ToolRound::Complete)
	}
	/// Ends every session of the Run.
	async fn close(&self, outside: &mut crate::OutsideTx, run: Uuid);
	/// The Run's sessions with the stdio servers of its Agent Plugins, when this host runs them
	/// in Execution Pods (ADR 0073). Without them a stdio server stays unavailable.
	fn stdio(&self) -> Option<Arc<dyn StdioPluginSessions>> {
		None
	}
}

/// One Run's sessions with the stdio servers of its Agent Plugins, each a process in the
/// Execution Pod of the Run's Scratch Space, started on first use (ADR 0073).
#[async_trait]
pub trait StdioPluginSessions: Send + Sync {
	/// `tools/list` over the server's session, starting it when needed. An ordinary failure is
	/// [`Error::Invalid`](crate::Error::Invalid) carrying a cause code.
	async fn list(
		&self,
		outside: &mut crate::OutsideTx,
		run: Uuid,
		server: &PluginServer,
		config: &StdioServer,
	) -> Result<Vec<ListedTool>>;
	/// `tools/call` over the server's session, with [`PluginSessions::call`]'s result shape. A
	/// session started for this call first refuses with `OutsideRefusal::CapabilityChanged`
	/// when the tool's schema digest moved. A failure before the request reached the server is
	/// [`Error::ToolNotDelivered`](crate::Error::ToolNotDelivered); a lost answer is
	/// [`Error::Upstream`](crate::Error::Upstream) and is never sent again.
	#[allow(clippy::too_many_arguments)]
	async fn call(
		&self,
		outside: &mut crate::OutsideTx,
		run: Uuid,
		server: &PluginServer,
		config: &StdioServer,
		tool: &str,
		schema_digest: &str,
		replay_safe: bool,
		arguments: Value,
		key: &str,
	) -> Result<Value>;
}

/// Stdio sessions use the Run's admitted Execution Pod.
pub use crate::ports::capabilities::pod_operations::PodContext as StdioPod;

/// What a Run's stdio sessions need from the Deployment, under the Run's authority.
#[async_trait]
pub trait StdioPluginHost: Send + Sync {
	/// The Execution Pod of the Run's Scratch Space. `None` when this Deployment runs none.
	async fn pod(&self, outside: &mut crate::OutsideTx) -> Result<Option<StdioPod>>;
	/// Whether the Tenant approves the built-in `mcp_stdio` group on this Node.
	async fn approved(&self, outside: &mut crate::OutsideTx) -> Result<bool>;
	/// The gates a bound shell call passes at dispatch: capabilities admission, a writable
	/// Subnode, `tool.invoke` for the Run's principals on the `mcp_stdio` operation, and the
	/// Sandboxed tool usage gate. A refusal is
	/// [`Error::Refused`](crate::Error::Refused) or [`Error::ForbiddenBecause`](crate::Error::ForbiddenBecause).
	async fn admit_call(&self, outside: &mut crate::OutsideTx) -> Result<()>;
	/// Recheck the Run, tool and Catalog approval without admitting usage twice.
	async fn recheck_call(&self, outside: &mut crate::OutsideTx) -> Result<()>;
	/// The files of the Tenant's stored plugin copy.
	async fn plugin_files(
		&self,
		outside: &mut crate::OutsideTx,
		digest: &str,
	) -> Result<Vec<PluginFile>>;
	/// The plugin's saved `${PLUGIN_DATA}`, paths relative to the data directory.
	async fn load_data(
		&self,
		outside: &mut crate::OutsideTx,
		pod: &StdioPod,
		plugin: &PluginName,
	) -> Result<Option<Vec<PluginFile>>>;
	/// Replace the plugin's saved `${PLUGIN_DATA}` with checked content, all or nothing.
	async fn save_data(
		&self,
		outside: &mut crate::OutsideTx,
		pod: &StdioPod,
		plugin: &PluginName,
		files: Vec<PluginFile>,
	) -> Result<()>;
	/// Record in the Run's events that the plugin's data was not saved; the previous version
	/// stays.
	async fn data_not_saved(&self, plugin: &PluginName, cause: &str);
}

/// A legacy server may ask only while its logical call is open. An adapter
/// rejects overlapping requests before it calls this port.
#[async_trait]
pub trait PluginInputs: Send + Sync {
	async fn request(
		&self,
		id: String,
		request: aidash_domain::agent_plugin::interaction::InputRequest,
	) -> Result<Value>;
}

/// Implementations bind one execution identity before any read or mutation.
/// Memory and task operations must retain their policy locks and durable writes.
#[async_trait]
pub trait ToolOperations: Send + Sync {
	/// A receiving Node's executor may itself be a Work Queue recipient.
	fn is_remote_receiver(&self) -> bool {
		false
	}
	/// The Deployment executing the tool, which may differ from the Run's Home.
	fn deployment(&self) -> aidash_domain::nodes::DeploymentId;

	/// Execute one cell in this Run's isolated Journal Query session.
	async fn journal_query(
		&self,
		_outside: &mut crate::OutsideTx,
		_code: &str,
		_target_run: Option<Uuid>,
		_range: Option<(u64, u64)>,
		_key: &str,
	) -> Result<Value> {
		Err(crate::Error::Internal(
			"this host does not implement the operation".into(),
		))
	}
	/// Read this Run's resolved Journal, under its execution authority.
	async fn journal(
		&self,
		_outside: &mut crate::OutsideTx,
		_target_run: Option<Uuid>,
		_range: Option<(u64, u64)>,
	) -> Result<Vec<aidash_domain::context::journal_export::JournalLine>> {
		Err(crate::Error::Internal(
			"this host does not implement the operation".into(),
		))
	}
	async fn subnode_command(
		&self,
		outside: &mut crate::OutsideTx,
		key: &str,
		command: &crate::subnodes::Command,
	) -> Result<Value>;
	async fn subnode_create(
		&self,
		outside: &mut crate::OutsideTx,
		key: &str,
		input: &crate::subnodes::Create,
	) -> Result<aidash_domain::subnodes::Subnode>;
	/// A remote Run asks its Home to use personal authentication. `None` means
	/// Home has no personal authentication and the local shared/anonymous path applies.
	async fn connection_call(
		&self,
		_outside: &mut crate::OutsideTx,
		_call: &aidash_domain::identity::commands::connections::ConnectionCall,
	) -> Result<Option<Value>> {
		Ok(None)
	}

	/// Cloud shares an anonymous allowance across unrelated Tenants.
	fn allows_anonymous_preinstalled_calls(&self) -> bool {
		true
	}

	/// Only locally owned Runs whose chain root is a person can request a connection.
	async fn connection_person(&self, _outside: &mut crate::OutsideTx) -> Result<bool> {
		Ok(false)
	}
	async fn registered_skills(&self) -> Result<Vec<EntityRef>>;
	async fn skill_files(&self, reference: &EntityRef) -> Result<Vec<SkillFile>>;
	async fn discover(
		&self,
		outside: &mut crate::OutsideTx,
		search: &Search,
		target: Option<&aidash_domain::nodes::NodeAddress>,
	) -> Result<Value>;
	async fn create_task(
		&self,
		outside: &mut crate::OutsideTx,
		key: &str,
		input: &NewTask,
	) -> Result<Task>;
	async fn assign(
		&self,
		outside: &mut crate::OutsideTx,
		id: Uuid,
		policy: &str,
		reason: &str,
		draft: Option<&aidash_domain::generation::policy::Draft>,
	) -> Result<Value>;
	async fn set_child_goal(
		&self,
		_outside: &mut crate::OutsideTx,
		_key: &str,
		_task: Uuid,
		_goal: &str,
	) -> Result<()> {
		Err(crate::Error::Internal(
			"this host does not implement the operation".into(),
		))
	}
	/// Check the separately bound delegation before a combined create and assign hands on a Task.
	async fn authorize_delegation(
		&self,
		_outside: &mut crate::OutsideTx,
		_call: &aidash_domain::provider::ToolCall,
		_contract: &aidash_domain::tool::ToolContract,
	) -> Result<()> {
		Err(crate::Error::Internal(
			"this host does not implement the operation".into(),
		))
	}
	async fn delegate_with_key(
		&self,
		outside: &mut crate::OutsideTx,
		key: &str,
		id: Uuid,
		node: &str,
		agent: &EntityRef,
		_selection: Option<&aidash_domain::TaskModel>,
	) -> Result<Value>;
	async fn deliverable_note(
		&self,
		_outside: &mut crate::OutsideTx,
		_key: &str,
		_input: &aidash_domain::deliverable::OutsideVersion,
	) -> Result<()> {
		Err(crate::Error::Internal(
			"this host does not implement the operation".into(),
		))
	}
	async fn message(&self, outside: &mut crate::OutsideTx, key: &str, content: &str)
	-> Result<()>;
	/// `descriptions` holds the Image Description of each attached image, by path.
	/// Files sent to another Home return the bytes its Tenant storage has left
	/// after taking them, when it has a limit (#1168 decision 11).
	async fn message_with_files(
		&self,
		outside: &mut crate::OutsideTx,
		key: &str,
		content: &str,
		files: &[String],
		descriptions: &std::collections::BTreeMap<String, String>,
	) -> Result<Option<u64>> {
		let _ = descriptions;
		if files.is_empty() {
			self.message(outside, key, content).await.map(|()| None)
		} else {
			Err(crate::Error::Invalid(
				"message attachments unavailable".into(),
			))
		}
	}
	async fn attachment(
		&self,
		_outside: &mut crate::OutsideTx,
		_id: &str,
		_model_input: bool,
	) -> Result<Value> {
		Err(crate::Error::Invalid("attachment reads unavailable".into()))
	}
	async fn attachment_copy(
		&self,
		_outside: &mut crate::OutsideTx,
		_input: Value,
	) -> Result<Value> {
		Err(crate::Error::Invalid(
			"attachment copying unavailable".into(),
		))
	}
	async fn observation(
		&self,
		outside: &mut crate::OutsideTx,
		offset: usize,
		limit: usize,
	) -> Result<Value>;
	async fn read_record_chunk(
		&self,
		outside: &mut crate::OutsideTx,
		kind: &str,
		id: &str,
		offset: usize,
		maximum: usize,
	) -> Result<Value>;
	async fn read_subnode_record_chunk(
		&self,
		_outside: &mut crate::OutsideTx,
		_thread: Uuid,
		_kind: &str,
		_id: &str,
		_offset: usize,
		_maximum: usize,
	) -> Result<Value> {
		Err(crate::Error::Internal(
			"this host does not implement the operation".into(),
		))
	}
	/// Search the Run's Thread under its current authority.
	async fn thread_search(&self, _outside: &mut crate::OutsideTx, _input: Value) -> Result<Value> {
		Err(crate::Error::Internal(
			"this host does not implement the operation".into(),
		))
	}
	/// Books the next event of a Duty Trigger for this Run (#1011, decision
	/// B): the event then wakes this Run instead of starting a new Task.
	async fn book_trigger(&self, _outside: &mut crate::OutsideTx, _trigger: Uuid) -> Result<Value> {
		Err(crate::Error::Invalid(
			"Duty events are unavailable to this Run".into(),
		))
	}
	/// A Duty tool call (#1011, ADR 0134). The Home acts for the person at the
	/// root of the Run's chain and refuses a federated Run and a Run whose
	/// chain starts at no person.
	async fn duty(
		&self,
		_outside: &mut crate::OutsideTx,
		_key: &str,
		_operation: &str,
		_input: Value,
	) -> Result<Value> {
		Err(crate::Error::Invalid(
			"Duties are unavailable to this Run".into(),
		))
	}
	/// A Node tool call (#1012, ADR 0143). The Home acts for the person at the
	/// root of the Run's chain and refuses a federated Run and a Run whose
	/// chain starts at no person.
	async fn conduct(
		&self,
		_outside: &mut crate::OutsideTx,
		_operation: &str,
		_input: Value,
		_key: &str,
	) -> Result<Value> {
		Err(crate::Error::Internal(
			"this host does not implement the operation".into(),
		))
	}
	/// Whether Aidash committed what the call `key` of a
	/// [`RECORDED_CALLS`](aidash_domain::tool::conductor::RECORDED_CALLS) operation changes.
	async fn conducted(
		&self,
		_outside: &mut crate::OutsideTx,
		_operation: &str,
		_input: Value,
		_key: &str,
	) -> Result<super::execution::CallRecord> {
		Ok(super::execution::CallRecord::Unknown)
	}
	async fn configure(
		&self,
		_outside: &mut crate::OutsideTx,
		_operation: &str,
		_input: Value,
	) -> Result<Value> {
		Err(crate::Error::Internal(
			"this host does not implement the operation".into(),
		))
	}
	async fn node(
		&self,
		_outside: &mut crate::OutsideTx,
		_key: &str,
		_operation: &str,
		_input: Value,
	) -> Result<Value> {
		Err(crate::Error::Invalid(
			"Nodes are unavailable to this Run".into(),
		))
	}
	/// A Versioned Collections tool call (#1655). The Home enforces Tenant/Node
	/// scope and collection permissions for the calling Run.
	async fn collection(
		&self,
		_outside: &mut crate::OutsideTx,
		_key: &str,
		_name: &str,
		_input: Value,
	) -> Result<Value> {
		Err(crate::Error::Invalid(
			"Collections are unavailable to this Run".into(),
		))
	}
	/// Runs a Script tool the Agent called, in this Run's own Execution Pod, and
	/// waits for its answer (#1657 d9). `key` names the journaled tool call.
	async fn script_tool(
		&self,
		_outside: &mut crate::OutsideTx,
		_key: &str,
		_tool: &EntityRef,
		_input: Value,
	) -> Result<Value> {
		Err(crate::Error::Invalid(
			"Script tools are unavailable to this Run".into(),
		))
	}
	async fn memory_lookup(
		&self,
		_outside: &mut crate::OutsideTx,
		_request: aidash_domain::memory::lookup::Lookup,
		_ere: Option<aidash_domain::memory::ere::Ere>,
	) -> Result<aidash_domain::memory::lookup::Data> {
		Err(crate::Error::Internal(
			"this host does not implement the operation".into(),
		))
	}
	async fn memory_amend(
		&self,
		_outside: &mut crate::OutsideTx,
		_key: &str,
		_edit: &aidash_domain::memory::edit::Amend,
	) -> Result<Value> {
		Err(crate::Error::Internal(
			"this host does not implement the operation".into(),
		))
	}
	async fn ask_participant(
		&self,
		_outside: &mut crate::OutsideTx,
		_participant: &str,
		_kind: &str,
		_prompt: &str,
		_key: &str,
	) -> Result<HumanRequest> {
		Err(crate::Error::Internal(
			"this host does not implement the operation".into(),
		))
	}
	/// Ask a person what became of tool call `call`, whose answer was lost.
	async fn ask_lost_call(
		&self,
		_outside: &mut crate::OutsideTx,
		_call: &str,
		_prompt: &str,
		_key: &str,
	) -> Result<HumanRequest> {
		Err(crate::Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::CapabilityUnapproved,
		))
	}
	async fn human_request(
		&self,
		outside: &mut crate::OutsideTx,
		kind: &str,
		prompt: &str,
		key: &str,
	) -> Result<HumanRequest>;
	/// Model-visible specifications of the Run's aliased tool Bindings, by alias,
	/// exactly as dispatch advertises them (`bound_specification`).
	async fn binding_specifications(&self) -> Result<BTreeMap<String, ToolSpec>>;
	/// Constrain discovery to the same Run authority as dispatch.
	async fn filter_exposure_specifications(
		&self,
		_outside: &mut crate::OutsideTx,
		_specs: &mut BTreeMap<String, ToolSpec>,
	) -> Result<()> {
		Ok(())
	}
	/// Intrinsic tools present in this Run: Subnode coordination tools, and
	/// Journal retrieval tools once the Run has offloaded material or a
	/// handed Journal range.
	async fn intrinsic_subnode_specifications(
		&self,
		_outside: &mut crate::OutsideTx,
	) -> Result<BTreeMap<String, ToolSpec>> {
		Ok(BTreeMap::new())
	}
	/// Direct Skills pinned for the Run. Empty when Skills are off, nothing is
	/// pinned, or this placement has no local authority.
	async fn direct_skills(&self, outside: &mut crate::OutsideTx) -> Result<Vec<DirectSkill>>;
	/// Bytes of one file of a pinned direct Skill; `None` for a file declared
	/// binary at pinning. A Skill digest other than the pinned one is
	/// `Conflict("CAPABILITY_CHANGED")`.
	async fn direct_skill_file(
		&self,
		outside: &mut crate::OutsideTx,
		skill_id: Uuid,
		digest: &str,
		path: &str,
	) -> Result<Option<Vec<u8>>>;
	/// Encoded-byte cap of one Skill asset chunk: the resource profile's `read_bytes`.
	fn skill_read_bytes(&self) -> Result<usize>;
	/// The chain-root person's OAuth Connection, or `connection_required` when none applies.
	async fn connection(
		&self,
		_outside: &mut crate::OutsideTx,
		_resource: &str,
		_call: SecretCall,
		_key: &str,
	) -> Result<CallSecret> {
		Err(crate::Error::Invalid(
			aidash_domain::oauth_connections::CONNECTION_REQUIRED.into(),
		))
	}

	/// Resolve a Preinstalled service key, with absence distinct from a
	/// registered key that cannot be used.
	async fn preinstalled_secret(
		&self,
		outside: &mut crate::OutsideTx,
		name: &str,
		endpoint: &str,
		owner: aidash_domain::tool::SecretOwner,
		call: SecretCall,
		key: &str,
	) -> Result<Option<CallSecret>> {
		self.tenant_secret_for(outside, name, endpoint, owner, call, key)
			.await
			.map(Some)
	}

	/// The Run's Tenant's Tenant Secret `name` for one call to `endpoint`.
	/// `call` names the destination, methods and subject the broker must
	/// authorize. A missing or deleted Tenant Secret, or one that does not
	/// record the endpoint's host, is `secret_unavailable`. A placement with no
	/// Secret Store of its own holds none. `key` is the invocation the call
	/// records its Tenant Secret id, version and host on.
	async fn tenant_secret(
		&self,
		_outside: &mut crate::OutsideTx,
		_name: &str,
		_endpoint: &str,
		_call: SecretCall,
		_key: &str,
	) -> Result<CallSecret> {
		Err(crate::Error::Invalid(
			aidash_domain::tenant_secrets::UNAVAILABLE.into(),
		))
	}
	/// Resolve a named secret using the Run's chain-root person when one exists.
	/// An ownerless adapter may use shared secrets only for `Any`.
	async fn tenant_secret_for(
		&self,
		outside: &mut crate::OutsideTx,
		name: &str,
		endpoint: &str,
		owner: aidash_domain::tool::SecretOwner,
		call: SecretCall,
		key: &str,
	) -> Result<CallSecret> {
		if owner == aidash_domain::tool::SecretOwner::Personal {
			return Err(crate::tenant_secrets::personal_required(name));
		}
		self.tenant_secret(outside, name, endpoint, call, key).await
	}
}
