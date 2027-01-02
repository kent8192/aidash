//! Tool effects retain the execution identity and the original idempotency keys.
use crate::Result;
use crate::workspace_secrets::CallSecret;
use aidash_domain::{
	RunAuthority, TenantId, WorkspaceId,
	agent_plugin::{ListedTool, PluginName, RemoteServer, ServerName, StdioServer},
	tool::ToolConfig,
};
use async_trait::async_trait;
use serde_json::Value;
use std::sync::Arc;
use uuid::Uuid;

#[async_trait]
pub trait ToolTransport: Send + Sync {
	/// Only for known reads. Mutations go through the exact-call operation port.
	/// `secret` is the Tenant's OAuth Connection, or the named Workspace Secret already checked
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
#[error("MCP session fair share is {share} sessions per Workspace while replica memory is short")]
pub struct McpSessionMemoryShort {
	pub share: usize,
}

impl McpSessionMemoryShort {
	pub const CODE: &str = "mcp_session_memory_short";
}

/// Bound by the host to one Workspace and execution generation, or a disposable test.
/// A Run's MCP sessions with the remote servers of its Agent Plugins. `auth` carries the
/// Tenant's Connection; a cached session reads a fresh bearer per request.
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
	/// A view that attributes new sessions to the Workspace holding them.
	fn for_workspace(&self, _workspace: WorkspaceId) -> Option<Arc<dyn PluginSessions>> {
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
	async fn close(&self, outside: &mut crate::OutsideTx) -> crate::Result<()>;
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

/// One isolated stdio process for a Run or a disposable Plugin trial. The
/// adapter fences *all* I/O by this scope, including the stop of a stale worker.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SessionScope {
	Run(RunAuthority),
	Trial { place: TrialPlace, id: Uuid },
}

/// Where a disposable trial belongs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TrialPlace {
	/// A package in the Registry. No Workspace has a part in it.
	Tenant(TenantId),
	Workspace(WorkspaceId),
}

impl SessionScope {
	pub fn id(self) -> Uuid {
		match self {
			Self::Run(authority) => authority.run_id.get(),
			Self::Trial { id, .. } => id,
		}
	}
	pub fn place(self) -> TrialPlace {
		match self {
			Self::Run(authority) => TrialPlace::Workspace(authority.workspace_id),
			Self::Trial { place, .. } => place,
		}
	}
}

#[derive(Clone, Debug)]
pub struct StdioStart {
	pub scope: SessionScope,
	pub operation_id: Uuid,
	pub server: PluginServer,
	pub launch: aidash_domain::agent_plugin::stdio_session::Launch,
}

/// Operations of the Run's isolated Execution Pod. A trial has no access to
/// persistent Plugin data. A run shares its private data area only with
/// sessions of the exact same Plugin. Closing a session never publishes data.
#[async_trait]
pub trait StdioPluginHost: Send + Sync {
	/// Recheck current access, package pin, execution generation and Egress.
	/// With a call, also check the operation's dispatch right and exact input.
	async fn admit(
		&self,
		outside: &mut crate::OutsideTx,
		scope: SessionScope,
		server: &PluginServer,
		call: Option<StdioInvocation<'_>>,
	) -> Result<()>;
	/// Prepare the private tree from the given digest, refuse a mismatched
	/// package or launch configuration, and start the process in isolation.
	async fn start(&self, outside: &mut crate::OutsideTx, start: &StdioStart) -> Result<()>;
	/// A transport error after a possible send must leave the effect unknown.
	async fn exchange(
		&self,
		outside: &mut crate::OutsideTx,
		scope: SessionScope,
		operation_id: Uuid,
		message: Value,
		timeout_seconds: u32,
	) -> Result<Value>;
	/// Fence delayed starts and confirm process termination before returning.
	async fn stop(
		&self,
		outside: &mut crate::OutsideTx,
		scope: SessionScope,
		operation_id: Uuid,
	) -> Result<()>;
}

#[derive(Clone, Copy)]
pub struct StdioInvocation<'a> {
	pub tool: &'a str,
	pub schema_digest: &'a str,
	pub arguments: &'a Value,
	pub operation_key: &'a str,
}

/// An adapter for tools already bound to a Run. Recheck its authority and
/// access at each invocation. Only explicit calls can retrieve Workspace Memory.
#[async_trait]
pub trait ToolOperations: Send + Sync {
	async fn invoke(
		&self,
		outside: &mut crate::OutsideTx,
		authority: RunAuthority,
		call: &aidash_domain::provider::ToolCall,
		key: &str,
	) -> Result<Value>;
}
