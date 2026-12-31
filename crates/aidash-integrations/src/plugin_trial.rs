//! Disposable Plugin checks over the same MCP clients as a Run (ADR 0289).
//! The application drives loading, Skill validation, listing, calls and the
//! report. This adapter never saves, enables or publishes anything.
use crate::{Error, Result, plugin_sessions::McpPluginSessions, tools::ToolClients};
use aidash_application::{
	OutsideTx,
	plugin_stdio::StdioSessions,
	plugins::{Caller, PluginTrialHost},
	ports::tools::{
		PluginServer, PluginSessions, SessionScope, StdioInvocation, StdioPluginHost,
		StdioPluginSessions, TrialPlace,
	},
	provider_access::KeylessAccess,
	workspace_secrets::CallSecret,
};
use aidash_domain::{
	ForbiddenReason, TenantId,
	agent_plugin::{
		self, AgentPluginRef, ListedTool, McpServer, PluginFile, RemoteServer, StdioServer,
		check::TrialCall,
	},
	identity::Principal,
};
use async_trait::async_trait;
use serde_json::Value;
use std::sync::Arc;
use tokio::sync::RwLock;
use uuid::Uuid;

/// What a registered trial works with.
pub struct Isolation {
	/// The Tenant the trial belongs to. It may use this one's Connections alone.
	pub tenant_id: TenantId,
	/// The Runner host of its stdio servers.
	pub host: Arc<dyn StdioPluginHost>,
}

/// Server-owned access to current policy and disposable Runner storage.
#[async_trait]
pub trait TrialEnvironment: Send + Sync {
	/// Register this unique trial under the caller's current authority. Bind a
	/// Runner host to these files and exact calls only, with no persistent Plugin data. Allocate
	/// a Pod lazily on stdio start and expire abandoned trials on cancellation.
	async fn isolate(
		&self,
		outside: &mut OutsideTx,
		by: Caller,
		scope: SessionScope,
		package: &AgentPluginRef,
		files: &[PluginFile],
		calls: &[TrialCall],
	) -> Result<Isolation>;

	/// Check the live trial and destination before opening or reusing a session.
	/// Only return None when anonymous access is explicitly permitted.
	async fn connection(
		&self,
		outside: &mut OutsideTx,
		scope: SessionScope,
		server: &PluginServer,
		config: &RemoteServer,
	) -> Result<Option<CallSecret>>;

	/// After handshake and schema verification, recheck current access, the
	/// exact Connection and consent, and the dispatch right before sending.
	async fn admit_call(
		&self,
		outside: &mut OutsideTx,
		scope: SessionScope,
		server: &PluginServer,
		config: &RemoteServer,
		auth: Option<&CallSecret>,
		call: StdioInvocation<'_>,
	) -> Result<()>;

	/// Revoke trial access and discard the private area, retrying idempotently.
	async fn discard(&self, outside: &mut OutsideTx, scope: SessionScope) -> Result<()>;
}

pub struct IsolatedPluginTrialHost {
	pub origins: KeylessAccess,
	pub clients: ToolClients,
	pub environment: Arc<dyn TrialEnvironment>,
}

fn wrong_scope() -> Error {
	Error::ForbiddenBecause(ForbiddenReason::WrongScope)
}

#[async_trait]
impl PluginTrialHost for IsolatedPluginTrialHost {
	async fn isolate(
		&self,
		outside: &mut OutsideTx,
		by: Caller,
		scope: SessionScope,
		package: &AgentPluginRef,
		files: &[PluginFile],
		calls: &[TrialCall],
	) -> Result<Arc<dyn PluginSessions>> {
		let SessionScope::Trial { place, id } = scope else {
			return Err(wrong_scope());
		};
		let expected = match by {
			Caller::Tenant(access) => {
				access.require_administrator(access.tenant_id())?;
				TrialPlace::Tenant(access.tenant_id())
			}
			// The environment reads whether they may do it now.
			Caller::Workspace(workspace, by) => {
				if matches!(by, Principal::Run(run) if run.workspace_id != workspace) {
					return Err(wrong_scope());
				}
				TrialPlace::Workspace(workspace)
			}
		};
		if place != expected || id.is_nil() {
			return Err(wrong_scope());
		}
		package.validate()?;
		let loaded = agent_plugin::load(files).map_err(aidash_domain::Error::from)?;
		if AgentPluginRef::of(&loaded, &package.source) != *package {
			return Err(Error::Conflict("Plugin package changed".into()));
		}
		let Isolation { tenant_id, host } = self
			.environment
			.isolate(outside, by, scope, package, files, calls)
			.await?;
		if matches!(place, TrialPlace::Tenant(tenant) if tenant != tenant_id) {
			self.environment.discard(outside, scope).await?;
			return Err(wrong_scope());
		}
		Ok(Arc::new(Trial {
			scope,
			package: Arc::new(package.clone()),
			environment: self.environment.clone(),
			remote: McpPluginSessions::new(self.origins.clone(), self.clients.clone()).trial(
				tenant_id,
				scope,
				self.environment.clone(),
			),
			local: Arc::new(StdioSessions::bind(scope, host)),
			state: Arc::new(RwLock::new(State::Open)),
		}))
	}
}

enum State {
	Open,
	Closing,
	Closed,
}

#[derive(Clone)]
struct Trial {
	scope: SessionScope,
	package: Arc<AgentPluginRef>,
	environment: Arc<dyn TrialEnvironment>,
	remote: McpPluginSessions,
	local: Arc<StdioSessions>,
	state: Arc<RwLock<State>>,
}

impl Trial {
	async fn enter(
		&self,
		id: Uuid,
		server: &PluginServer,
		config: McpServer,
	) -> Result<tokio::sync::RwLockReadGuard<'_, State>> {
		let state = self.state.read().await;
		if !matches!(*state, State::Open)
			|| id != self.scope.id()
			|| server.plugin != self.package.name
			|| server.digest != self.package.digest
			|| self.package.servers.get(&server.server) != Some(&config)
		{
			return Err(wrong_scope());
		}
		Ok(state)
	}

	async fn finish(&self, outside: &mut OutsideTx) -> Result<()> {
		let mut state = self.state.write().await;
		if matches!(*state, State::Closed) {
			return Ok(());
		}
		*state = State::Closing;
		self.remote.close(outside, self.scope.id()).await;
		let stopped = self.local.close(outside).await;
		self.environment.discard(outside, self.scope).await?;
		stopped?;
		*state = State::Closed;
		Ok(())
	}
}

#[async_trait]
impl PluginSessions for Trial {
	async fn list(
		&self,
		outside: &mut OutsideTx,
		id: Uuid,
		server: &PluginServer,
		config: &RemoteServer,
		auth: Option<&CallSecret>,
	) -> Result<Vec<ListedTool>> {
		if auth.is_some() {
			return Err(wrong_scope());
		}
		let _guard = self
			.enter(id, server, McpServer::Remote(config.clone()))
			.await?;
		let connection = self
			.environment
			.connection(outside, self.scope, server, config)
			.await?;
		self.remote
			.list(outside, id, server, config, connection.as_ref())
			.await
	}

	async fn call(
		&self,
		outside: &mut OutsideTx,
		id: Uuid,
		server: &PluginServer,
		config: &RemoteServer,
		tool: &str,
		schema_digest: &str,
		_replay_safe: bool,
		arguments: Value,
		key: &str,
		auth: Option<&CallSecret>,
	) -> Result<Value> {
		if auth.is_some() {
			return Err(wrong_scope());
		}
		let _guard = self
			.enter(id, server, McpServer::Remote(config.clone()))
			.await?;
		let connection = self
			.environment
			.connection(outside, self.scope, server, config)
			.await?;
		self.remote
			.call(
				outside,
				id,
				server,
				config,
				tool,
				schema_digest,
				false,
				arguments,
				key,
				connection.as_ref(),
			)
			.await
	}

	async fn close(&self, outside: &mut OutsideTx, id: Uuid) {
		if id == self.scope.id()
			&& let Err(error) = self.finish(outside).await
		{
			tracing::error!(%id, %error, "Plugin trial cleanup failed");
		}
	}

	fn stdio(&self) -> Option<Arc<dyn StdioPluginSessions>> {
		Some(Arc::new(self.clone()))
	}
}

#[async_trait]
impl StdioPluginSessions for Trial {
	async fn close(&self, outside: &mut OutsideTx) -> Result<()> {
		self.finish(outside).await
	}

	async fn list(
		&self,
		outside: &mut OutsideTx,
		id: Uuid,
		server: &PluginServer,
		config: &StdioServer,
	) -> Result<Vec<ListedTool>> {
		let _guard = self
			.enter(id, server, McpServer::Stdio(config.clone()))
			.await?;
		self.local.list(outside, id, server, config).await
	}

	async fn call(
		&self,
		outside: &mut OutsideTx,
		id: Uuid,
		server: &PluginServer,
		config: &StdioServer,
		tool: &str,
		schema_digest: &str,
		_replay_safe: bool,
		arguments: Value,
		key: &str,
	) -> Result<Value> {
		let _guard = self
			.enter(id, server, McpServer::Stdio(config.clone()))
			.await?;
		self.local
			.call(
				outside,
				id,
				server,
				config,
				tool,
				schema_digest,
				false,
				arguments,
				key,
			)
			.await
	}
}
