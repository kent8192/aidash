//! Resolve MCP authentication only from the local Run's chain-root person.
use aidash_application::oauth_connections::{Owner, Service};
use aidash_application::ports::tools::{ListFailure, PluginInputs, PluginServer, PluginSessions};
use aidash_application::tenant_secrets::{
	BearerSource, CallSecret, ConnectionRecord, SecretCall, SecretRoute, SecretRouteSource,
};
use aidash_application::{Error, Result};
use aidash_domain::{
	Run,
	agent_plugin::{
		ListedTool, RemoteServer,
		interaction::{CallCheckpoint, ToolRound},
	},
};
use async_trait::async_trait;
use secrecy::SecretString;
use serde_json::Value;
use std::sync::Arc;
use uuid::Uuid;

struct Source {
	id: Uuid,
	service: Arc<Service>,
	owner: Owner,
	resource: String,
}
#[async_trait]
impl BearerSource for Source {
	async fn bearer(&self) -> Result<SecretString> {
		// The transport asks from inside its call, so the lookup has its own root.
		let (service, owner, resource) = (
			self.service.clone(),
			self.owner.clone(),
			self.resource.clone(),
		);
		let bearer = crate::database::provider_io::try_isolated_root(move |outside| {
			Box::pin(async move { service.bearer(outside, &owner, &resource).await })
		})
		.await
		.map_err(|_| Error::Unavailable("connection lookup draining".into()))??;
		if bearer.connection != self.id {
			// Disconnect + reconnect must not silently change the invocation's recorded owner grant.
			return Err(Error::Invalid(
				aidash_domain::oauth_connections::CONNECTION_REQUIRED.into(),
			));
		}
		Ok(bearer.access_token)
	}
	async fn invalidate(&self) {
		// `bearer` rechecks durable state and surfaces any refresh failure on retry.
		let _ = self.service.invalidate(&self.owner, &self.resource).await;
	}
}

struct BrokerSource {
	id: Uuid,
	service: Arc<Service>,
	owner: Owner,
	resource: String,
	call: SecretCall,
}
#[async_trait]
impl SecretRouteSource for BrokerSource {
	async fn route(&self) -> Result<SecretRoute> {
		// Like `bearer`, a transport asks for this from inside its call.
		let (service, owner, resource, id, call) = (
			self.service.clone(),
			self.owner.clone(),
			self.resource.clone(),
			self.id,
			self.call.clone(),
		);
		crate::database::provider_io::try_isolated_root(move |outside| {
			Box::pin(async move {
				service
					.brokered_route_for(outside, &owner, &resource, id, call)
					.await
			})
		})
		.await
		.map_err(|_| Error::Unavailable("connection lookup draining".into()))?
	}
	async fn invalidate(&self) {
		let _ = self.service.invalidate(&self.owner, &self.resource).await;
	}
}

pub(crate) async fn connection(
	outside: &mut aidash_application::OutsideTx,
	store: &crate::store::Store,
	run: &Run,
	scope: &aidash_application::tenancy::TenancyScope,
	resource: &str,
	call: SecretCall,
	key: &str,
) -> Result<CallSecret> {
	let required = || Error::Invalid(aidash_domain::oauth_connections::CONNECTION_REQUIRED.into());
	let owner =
		crate::apps::identity::repositories::oauth_connections::owner_of_run(outside, store, run)
			.await?
			.ok_or_else(required)?;
	if scope
		.tenant_name()
		.is_none_or(|tenant| tenant.as_str() != owner.tenant)
	{
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::WrongScope,
		));
	}
	let auth = for_owner(outside, store, &owner, resource, call).await?;
	let (CallSecret::Connection { record, .. } | CallSecret::BrokeredConnection { record, .. }) =
		&auth
	else {
		unreachable!("connection source")
	};
	if !key.is_empty() {
		store.invocation_connection(scope, key, record).await?;
	}
	Ok(auth)
}

/// Home-side dispatch already verified the authoritative grant's chain-root person.
pub(crate) async fn for_owner(
	outside: &mut aidash_application::OutsideTx,
	store: &crate::store::Store,
	owner: &Owner,
	resource: &str,
	call: SecretCall,
) -> Result<CallSecret> {
	let required = || Error::Invalid(aidash_domain::oauth_connections::CONNECTION_REQUIRED.into());
	let service = store.oauth_connections.as_ref().ok_or_else(required)?;
	let resource = aidash_domain::oauth_connections::canonical_resource(resource)?;
	let id = if service.calls.is_some() {
		service.brokered_connection(owner, &resource).await?
	} else {
		service.bearer(outside, owner, &resource).await?.connection
	};
	let record = ConnectionRecord {
		id,
		host: reqwest::Url::parse(&resource)
			.map_err(|_| required())?
			.host_str()
			.ok_or_else(required)?
			.into(),
		resource: resource.clone(),
	};
	if service.calls.is_some() {
		return Ok(CallSecret::BrokeredConnection {
			record,
			rest: if aidash_domain::oauth_connections::validate_destination(
				&resource,
				&format!(
					"{}{}",
					call.destination.origin, call.destination.path_prefix
				),
			)
			.is_ok()
			{
				String::new()
			} else {
				aidash_application::tenant_secrets::connection_forward_rest(
					&resource,
					&call.destination,
				)?
			},
			source: Arc::new(BrokerSource {
				id,
				service: service.clone(),
				owner: owner.clone(),
				resource,
				call,
			}),
		});
	}
	Ok(CallSecret::Connection {
		record,
		source: Arc::new(Source {
			id,
			service: service.clone(),
			owner: owner.clone(),
			resource,
		}),
	})
}

/// The API process uses the same memory pressure signal as the Egress replica.
struct SessionMemory(aidash_integrations::egress::ReplicaMemoryPressure);

impl SessionMemory {
	fn start() -> Arc<Self> {
		let memory = Arc::new(Self(Default::default()));
		memory.0.sample();
		// Sample at the Egress replica's cadence (ADR 0150) for the lifetime of the signal.
		// The process owns the signal across Tokio runtime shutdowns.
		let sampled = Arc::downgrade(&memory);
		std::thread::spawn(move || {
			loop {
				std::thread::sleep(std::time::Duration::from_secs(1));
				let Some(memory) = sampled.upgrade() else {
					break;
				};
				memory.0.sample();
			}
		});
		memory
	}
}

impl aidash_application::ports::tools::McpMemoryShortage for SessionMemory {
	fn memory_short(&self) -> bool {
		self.0.is_short()
	}
}

pub(crate) fn session_manager(
	store: &crate::store::Store,
) -> aidash_integrations::plugin_sessions::McpPluginSessions {
	static SIGNAL: std::sync::OnceLock<Arc<SessionMemory>> = std::sync::OnceLock::new();
	store
		.plugin_sessions
		.as_ref()
		.clone()
		.with_memory_shortage(SIGNAL.get_or_init(SessionMemory::start).clone())
}

/// The application uses one session port for listing and dispatch; this decorator binds both to
/// the same Run. Workbench keeps the undecorated port and has no person's credentials.
pub(crate) struct Sessions {
	pub store: crate::store::Store,
	pub home: crate::federation::Home,
	pub run: Run,
	pub scope: aidash_application::tenancy::TenancyScope,
	/// The Run's stdio sessions in its Execution Pod, when the step holds its authority.
	pub stdio: Option<Arc<dyn aidash_application::ports::tools::StdioPluginSessions>>,
}
impl Sessions {
	async fn endpoint_call<T>(
		&self,
		server: &PluginServer,
		config: &RemoteServer,
		auth: Option<&CallSecret>,
		timeout: chrono::Duration,
		operation: impl std::future::Future<Output = Result<T>> + Send,
	) -> Result<T> {
		let tenant = self
			.scope
			.tenant_name()
			.ok_or(Error::Internal("a Run store has no Tenant scope".into()))?;
		let credential = match auth {
			Some(
				CallSecret::Connection { record, .. }
				| CallSecret::BrokeredConnection { record, .. },
			) => record.id.to_string(),
			Some(CallSecret::Value { record, .. } | CallSecret::Brokered { record, .. }) => {
				record.id.to_string()
			}
			None => String::new(),
		};
		let gate = super::outages::Gate::new(
			&self.store.pool,
			tenant.as_str(),
			"MCP endpoint",
			&[config.url.as_str(), &server.digest, &credential],
			self.run.id,
		);
		let gate_admit = gate.clone();
		let ticket = crate::database::provider_io::try_isolated_root_scoped(move |outside| {
			Box::pin(async move { gate_admit.admit(outside, timeout).await })
		})
		.await
		.map_err(|_| Error::Conflict("node is draining".into()))?
		.value?;
		let result = operation.await;
		let failure = match &result {
			Err(Error::ToolNotDelivered {
				retry_after: Some(delay),
				..
			}) => Some((
				"rate_limit",
				chrono::Duration::from_std(*delay)
					.unwrap_or(chrono::Duration::days(2))
					.min(chrono::Duration::days(2)),
			)),
			Err(Error::Port(source))
				if matches!(
					source.downcast_ref::<ListFailure>(),
					Some(ListFailure::Unreachable | ListFailure::ListingTimeout)
				) =>
			{
				Some(("unavailable", chrono::Duration::zero()))
			}
			_ => None,
		};
		if let Some((reason, minimum)) = failure {
			if let Some(wait) =
				crate::database::provider_io::try_isolated_root_scoped(move |outside| {
					Box::pin(async move { gate.failed(outside, ticket, reason, minimum).await })
				})
				.await
				.map_err(|_| Error::Conflict("node is draining".into()))?
				.value?
			{
				return Err(Error::Port(Box::new(wait)));
			}
		} else if result.is_ok() {
			crate::database::provider_io::try_isolated_root_scoped(move |outside| {
				Box::pin(async move { gate.answered(outside, ticket).await })
			})
			.await
			.map_err(|_| Error::Conflict("node is draining".into()))?;
		} else {
			crate::database::provider_io::try_isolated_root_scoped(move |outside| {
				Box::pin(async move { gate.yield_retry(outside, ticket).await })
			})
			.await
			.map_err(|_| Error::Conflict("node is draining".into()))?;
		}
		result
	}

	fn local_sessions(&self) -> Result<aidash_integrations::plugin_sessions::McpPluginSessions> {
		let tenant = self
			.scope
			.tenant_name()
			.ok_or(Error::Internal("a Run store has no Tenant scope".into()))?;
		Ok(session_manager(&self.store).scoped(tenant.as_str()))
	}

	#[allow(clippy::too_many_arguments)] // Mirrors the pinned server and complete logical wire round.
	async fn proxy(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: Uuid,
		server: &PluginServer,
		config: &RemoteServer,
		tool: &str,
		digest: Option<&str>,
		arguments: Value,
		key: &str,
		list: bool,
	) -> Result<Option<Value>> {
		use aidash_domain::identity::commands::connections::{self, ConnectionCall, Kind, ToolKey};
		if run != self.run.id {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
		if self.home.local() {
			return Ok(None);
		}
		// Agent Plugins never run remotely (registry/bindings.rs), so Home resolves only an
		// OAuth Connection here; an endpoint that cannot be an OAuth resource uses the local
		// transport.
		let Ok(resource) =
			aidash_domain::oauth_connections::canonical_resource(config.url.as_str())
		else {
			return Ok(None);
		};
		let call = ConnectionCall {
			tool_key: ToolKey::Plugin {
				plugin: server.plugin.clone(),
				digest: server.digest.clone(),
				server: server.server.clone(),
				schema_digest: digest.map(Into::into),
			},
			resource,
			tool_name: tool.into(),
			arguments,
			idempotency_key: key.into(),
			kind: Kind::Connection,
			secret_name: None,
		};
		let value: Value = self
			.home
			.command(
				outside,
				if list {
					connections::LIST
				} else {
					connections::CALL
				},
				serde_json::to_value(call)?,
			)
			.await?;
		aidash_application::tools::connection_outcome(value, list)
	}

	/// The secret the Agent definition names for this server, if any.
	fn server_secret(
		&self,
		server: &PluginServer,
	) -> Result<Option<aidash_domain::agent_plugin::ServerSecret>> {
		let Some(snapshot) = &self.run.context.binding_snapshot else {
			return Ok(None);
		};
		let agent = aidash_application::plugin_tools::agent_bindings(snapshot)?;
		Ok(agent
			.agent_plugin_settings
			.get(&server.plugin)
			.and_then(|servers| servers.get(&server.server))
			.and_then(|settings| settings.secret.clone()))
	}

	/// The chain-root person's OAuth Connection when the server offers OAuth, otherwise the pasted
	/// secret the Agent definition names (ADR 0100, ADR 0073 amended 2026-11-16), with the plugin
	/// header that secret replaces removed from `config`. No secret named means no credential.
	async fn auth(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: Uuid,
		server: &PluginServer,
		config: &RemoteServer,
		key: &str,
	) -> Result<(Option<CallSecret>, RemoteServer)> {
		if run != self.run.id {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
		let call = |attach| -> Result<SecretCall> {
			Ok(SecretCall {
				destination: aidash_application::tenant_secrets::endpoint_destination(
					config.url.as_str(),
				)?,
				methods: vec!["POST".into(), "GET".into(), "DELETE".into()],
				attach,
				subject: aidash_capability::tenant_secret::SecretSubject::Run {
					run: self.run.id.to_string(),
					call: Uuid::new_v4(),
				},
				max_response_bytes: None,
			})
		};
		// Endpoints such as `http://ollama.lan:11434/mcp` or one with a query stay usable
		// without a Connection; only an OAuth resource can hold one.
		if let Ok(resource) =
			aidash_domain::oauth_connections::canonical_resource(config.url.as_str())
		{
			let call = call(aidash_capability::tenant_secret::Attach::Bearer)?;
			match connection(
				outside,
				&self.store,
				&self.run,
				&self.scope,
				&resource,
				call,
				key,
			)
			.await
			{
				Ok(auth) => return Ok((Some(auth), config.clone())),
				Err(Error::Invalid(code))
					if code == aidash_domain::oauth_connections::CONNECTION_REQUIRED => {}
				Err(error) => return Err(error),
			}
		}
		let Some(secret) = self.server_secret(server)? else {
			return Ok((None, config.clone()));
		};
		let call = call(attach(&secret))?;
		let auth = crate::apps::execution::repositories::tools::run_secret(
			outside,
			&self.store,
			&self.run,
			&self.scope,
			&secret.name,
			config.url.as_str(),
			secret.owner,
			call,
		)
		.await?;
		// A call that carried a Tenant Secret records which one, its pinned version and its host.
		if !key.is_empty()
			&& let Some(record) = auth.record()
		{
			self.store
				.invocation_secret(&self.scope, key, record)
				.await?;
		}
		let mut config = config.clone();
		config.headers = secret.replace_in(&config.headers);
		Ok((Some(auth), config))
	}
}

/// How the Credential Broker, or a self-hosted transport, attaches a server's pasted secret:
/// `Authorization` carries `Bearer <value>` unless the definition chose `form: raw`, which sends
/// the raw value as an ordinary `Authorization` header; any other header carries the raw value.
pub(crate) fn attach(
	secret: &aidash_domain::agent_plugin::ServerSecret,
) -> aidash_capability::tenant_secret::Attach {
	if secret.bearer() {
		aidash_capability::tenant_secret::Attach::Bearer
	} else {
		aidash_capability::tenant_secret::Attach::Header {
			name: secret.header.clone(),
		}
	}
}

/// A missing personal secret is a tool result the model reads, exactly as for a Registry tool;
/// any other failure stays an error.
fn secret_refusal(error: Error) -> Result<Value> {
	aidash_application::tenant_secrets::personal_error_value(&error).ok_or(error)
}
#[async_trait]
impl PluginSessions for Sessions {
	async fn list(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: Uuid,
		server: &PluginServer,
		config: &RemoteServer,
		_auth: Option<&CallSecret>,
	) -> Result<Vec<ListedTool>> {
		if let Some(value) = self
			.proxy(
				outside,
				run,
				server,
				config,
				"",
				None,
				serde_json::json!({}),
				"",
				true,
			)
			.await?
		{
			if let Some(code) = value["error"].as_str() {
				for failure in [ListFailure::ListingTooLarge, ListFailure::ListingTimeout] {
					if code == failure.code() {
						return Err(failure.into());
					}
				}
			}
			if value.get("error").is_some() {
				return Err(Error::Invalid(value.to_string()));
			}
			return Ok(serde_json::from_value(value)?);
		}
		let (auth, config) = self.auth(outside, run, server, config, "").await?;
		let sessions = self.local_sessions()?;
		self.endpoint_call(
			server,
			&config,
			auth.as_ref(),
			chrono::Duration::seconds(15),
			sessions.list(outside, run, server, &config, auth.as_ref()),
		)
		.await
	}
	async fn call(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: Uuid,
		server: &PluginServer,
		config: &RemoteServer,
		tool: &str,
		schema_digest: &str,
		replay_safe: bool,
		arguments: Value,
		key: &str,
		_auth: Option<&CallSecret>,
	) -> Result<Value> {
		if let Some(value) = self
			.proxy(
				outside,
				run,
				server,
				config,
				tool,
				Some(schema_digest),
				arguments.clone(),
				key,
				false,
			)
			.await?
		{
			return Ok(value);
		}
		let (auth, config) = match self.auth(outside, run, server, config, key).await {
			Ok(auth) => auth,
			Err(error) => return secret_refusal(error),
		};
		let sessions = self.local_sessions()?;
		self.endpoint_call(
			server,
			&config,
			auth.as_ref(),
			chrono::Duration::minutes(5),
			sessions.call(
				outside,
				run,
				server,
				&config,
				tool,
				schema_digest,
				replay_safe,
				arguments,
				key,
				auth.as_ref(),
			),
		)
		.await
	}
	async fn round(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: Uuid,
		server: &PluginServer,
		config: &RemoteServer,
		tool: &str,
		schema_digest: &str,
		replay_safe: bool,
		arguments: Value,
		key: &str,
		checkpoint: Option<&CallCheckpoint>,
		inputs: Option<Arc<dyn PluginInputs>>,
		_auth: Option<&CallSecret>,
	) -> Result<ToolRound> {
		if !self.home.local()
			&& checkpoint.is_some_and(|c| c.input.is_some() || c.continuation_sends > 0)
		{
			return Ok(ToolRound::Complete(
				aidash_domain::tool::outside::OutsideRefusal::RemoteConnectionRefused.mark(
					// An earlier round of this call reached the server.
					aidash_domain::tool::outside::Ended::sent(replay_safe),
					serde_json::json!({"error":"connection_remote_refused"}),
				),
			));
		}
		if let Some(value) = self
			.proxy(
				outside,
				run,
				server,
				config,
				tool,
				Some(schema_digest),
				arguments.clone(),
				key,
				false,
			)
			.await?
		{
			return Ok(ToolRound::Complete(value));
		}
		let (auth, config) = match self.auth(outside, run, server, config, key).await {
			Ok(auth) => auth,
			Err(error) => return secret_refusal(error).map(ToolRound::Complete),
		};
		let sessions = self.local_sessions()?;
		let operation = sessions.round(
			outside,
			run,
			server,
			&config,
			tool,
			schema_digest,
			replay_safe,
			arguments,
			key,
			checkpoint,
			inputs,
			auth.as_ref(),
		);
		// A continuing server request already owns an effect and its checkpoint.
		if checkpoint.is_some_and(|checkpoint| {
			checkpoint.input.is_some() || checkpoint.continuation_sends > 0
		}) {
			return operation.await;
		}
		self.endpoint_call(
			server,
			&config,
			auth.as_ref(),
			chrono::Duration::minutes(5),
			operation,
		)
		.await
	}
	async fn close(&self, outside: &mut aidash_application::OutsideTx, run: Uuid) {
		// The browser first: the stdio close stops every Runner MCP session, the browser's too.
		self.store.browser_sessions.close(outside, run).await;
		self.store.plugin_sessions.close(outside, run).await;
		self.store.stdio_sessions.close(outside, run).await;
	}
	fn stdio(&self) -> Option<Arc<dyn aidash_application::ports::tools::StdioPluginSessions>> {
		self.stdio.clone()
	}
}

#[cfg(test)]
mod tests {
	use super::SessionMemory;

	#[test]
	fn mcp_session_memory_sampler_starts_without_a_tokio_runtime() {
		let initialize = std::thread::spawn(SessionMemory::start);
		assert!(initialize.join().is_ok());
	}
}
