//! A Run's MCP sessions with the remote servers of its Agent Plugins (ADR 0073). A session
//! outlives the harness step that opened it, so the sessions live in one process-wide map that
//! opens a missing entry on demand and gives up idle ones.
use crate::plugin_trial::TrialEnvironment;
use crate::{
	Error, Result,
	tools::{TOOL_TIMEOUT, ToolClients},
};
use aidash_application::ports::tools::{SessionScope, StdioInvocation, TrialPlace};
use aidash_application::{
	ports::tools::PluginInputs,
	workspace_secrets::{CallSecret, SecretRouteSource},
};
use aidash_application::{
	ports::tools::{
		ListFailure, McpMemoryShortage, McpSessionMemoryShort, PluginServer, PluginSessions,
	},
	provider_access::KeylessAccess,
};
use aidash_capability::workspace_secret::Attach;
use aidash_domain::agent_plugin::interaction::{
	CallCheckpoint, InputRequest, RequiredInput, ToolRound,
};
use aidash_domain::agent_plugin::{
	ListedTool, PluginName, RemoteServer, ServerName, schema_digest,
};
use aidash_domain::tool::outside::{Ended, OutsideRefusal, mcp::McpFailure};
use aidash_domain::{ForbiddenReason, RunAuthority, TenantId, WorkspaceId};
use async_trait::async_trait;
use reqwest::header::{HeaderName, HeaderValue};
#[allow(deprecated)] // Both accepted MCP revisions still require sampling.
use rmcp::{
	ClientHandler, ErrorData,
	model::{
		CallToolResponse, ClientConfig, CreateMessageRequestParams, CreateMessageResult,
		ElicitRequestParams, ElicitResult,
	},
	service::RequestContext,
};
use rmcp::{
	ClientLifecycleMode, ClientServiceExt, RoleClient,
	model::{CallToolRequestParams, PaginatedRequestParams},
	service::{ClientInitializeError, RunningService, ServiceError},
	transport::{
		StreamableHttpClientTransport, streamable_http_client::StreamableHttpClientTransportConfig,
	},
};
use rmcp_modern as rmcp;
use serde_json::Value;
use std::{
	collections::HashMap,
	sync::{Arc, Mutex, MutexGuard, PoisonError},
	time::{Duration, Instant},
};
use tokio::time::timeout;
use uuid::Uuid;

#[derive(Default)]
struct ActiveCall {
	open: bool,
	input: Option<Arc<dyn PluginInputs>>,
}
#[derive(Default)]
struct Inputs {
	progress: Arc<crate::tools::auth::CallProgress>,
	sequence: std::sync::atomic::AtomicU64,
	active: Arc<Mutex<ActiveCall>>,
	serial: tokio::sync::Mutex<()>,
}
struct InputScope(Arc<Mutex<ActiveCall>>);
impl InputScope {
	fn inputs(&self, input: Option<Arc<dyn PluginInputs>>) {
		self.0.lock().unwrap_or_else(PoisonError::into_inner).input = input;
	}
}
impl Drop for InputScope {
	fn drop(&mut self) {
		*self.0.lock().unwrap_or_else(PoisonError::into_inner) = ActiveCall::default();
	}
}
impl Inputs {
	fn enter(
		&self,
		input: Option<Arc<dyn PluginInputs>>,
		previously_accepted: bool,
	) -> Result<InputScope> {
		let mut active = self.active.lock().unwrap_or_else(PoisonError::into_inner);
		if active.open {
			return Err(McpFailure::CallOverlap.error().into());
		}
		self.progress.begin(previously_accepted);
		*active = ActiveCall { open: true, input };
		Ok(InputScope(self.active.clone()))
	}
	async fn request(
		&self,
		id: String,
		method: &str,
		params: Value,
	) -> std::result::Result<Value, ErrorData> {
		let _serial = self
			.serial
			.try_lock()
			.map_err(|_| ErrorData::invalid_request("MCP_INPUT_OVERLAP", None))?;
		let input = self
			.active
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.input
			.clone()
			.ok_or_else(|| ErrorData::invalid_request("MCP_INPUT_DENIED", None))?;
		input
			.request(
				format!(
					"{}:{id}",
					self.sequence
						.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
				),
				InputRequest {
					method: method.into(),
					params,
				},
			)
			.await
			.map_err(|_| ErrorData::internal_error("MCP input was refused or failed", None))
	}
}
#[allow(deprecated)] // Sampling remains part of Aidash's client contract.
impl ClientHandler for Inputs {
	async fn list_roots(
		&self,
		_context: RequestContext<RoleClient>,
	) -> std::result::Result<rmcp::model::ListRootsResult, ErrorData> {
		Err(ErrorData::method_not_found::<
			rmcp::model::ListRootsRequestMethod,
		>())
	}
	fn get_info(&self) -> ClientConfig {
		serde_json::from_value(serde_json::json!({
			"protocolVersion":"2026-07-28", "capabilities":{"sampling":{},"elicitation":{"form":{}}},
			"clientInfo":{"name":"aidash","version":env!("CARGO_PKG_VERSION")}
		}))
		.expect("static MCP client configuration")
	}
	async fn create_message(
		&self,
		params: CreateMessageRequestParams,
		context: RequestContext<RoleClient>,
	) -> std::result::Result<CreateMessageResult, ErrorData> {
		let raw = serde_json::to_value(params)
			.map_err(|_| ErrorData::invalid_params("MCP_SAMPLING_INVALID", None))?;
		let value = self
			.request(context.id.to_string(), "sampling/createMessage", raw)
			.await?;
		serde_json::from_value(value)
			.map_err(|_| ErrorData::internal_error("MCP sampling response invalid", None))
	}
	async fn create_elicitation(
		&self,
		params: ElicitRequestParams,
		context: RequestContext<RoleClient>,
	) -> std::result::Result<ElicitResult, ErrorData> {
		let raw = serde_json::to_value(params)
			.map_err(|_| ErrorData::invalid_params("MCP_ELICITATION_INVALID", None))?;
		let value = self
			.request(context.id.to_string(), "elicitation/create", raw)
			.await?;
		serde_json::from_value(value)
			.map_err(|_| ErrorData::internal_error("MCP elicitation response invalid", None))
	}
}

// Reclaim backing session resources after 10 minutes without use by a Run.
const IDLE_LIMIT: Duration = Duration::from_secs(10 * 60);

mod wire;
use wire::{BoundedClient, call_error, initialization_error, listing_error};

type Service = RunningService<RoleClient, Inputs>;
type Failure = wire::Failure;
type Attempt<T> = std::result::Result<T, Fault>;

/// Every Run of the process shares one instance, through an `Arc`.
#[derive(Clone)]
pub struct McpPluginSessions {
	origins: KeylessAccess,
	clients: ToolClients,
	state: Arc<Mutex<State>>,
	view: View,
	memory: Option<Arc<dyn McpMemoryShortage>>,
}

/// Whom the sessions serve. The Tenant is the one whose credentials they may carry.
#[derive(Clone)]
enum View {
	Pool,
	Workspace(TenantId, WorkspaceId),
	Bound(TenantId, SessionScope),
	Trial(TenantId, SessionScope, Arc<dyn TrialEnvironment>),
}

const _: () = {
	const fn shared<T: Send + Sync>() {}
	shared::<McpPluginSessions>();
};

/// A broker route source is bound to one call. Its token is renewable, but
/// reusing its transport with another source would mint for the wrong call.
#[derive(Clone)]
struct RouteSource(Arc<dyn SecretRouteSource>);

impl PartialEq for RouteSource {
	fn eq(&self, other: &Self) -> bool {
		Arc::ptr_eq(&self.0, &other.0)
	}
}
impl Eq for RouteSource {}
impl std::hash::Hash for RouteSource {
	fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
		std::ptr::hash(Arc::as_ptr(&self.0).cast::<()>(), state);
	}
}

/// Keep the attachment policy with the pinned identity, never the value.
#[derive(Clone, PartialEq, Eq, Hash)]
enum Credential {
	Connection(Uuid),
	BrokeredConnection(Uuid, RouteSource, String),
	Secret(Uuid, String, Option<String>),
	Brokered(Uuid, String, RouteSource, String),
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct Key {
	scope: SessionScope,
	connection: Option<Credential>,
	plugin: PluginName,
	digest: String,
	server: ServerName,
}

impl Key {
	fn with_auth(mut self, auth: Option<&CallSecret>) -> Self {
		self.connection = match auth {
			Some(CallSecret::Connection { record, .. }) => Some(Credential::Connection(record.id)),
			Some(CallSecret::BrokeredConnection {
				record,
				source,
				rest,
			}) => Some(Credential::BrokeredConnection(
				record.id,
				RouteSource(source.clone()),
				rest.clone(),
			)),
			Some(CallSecret::Value { record, attach, .. }) => {
				let header = match attach {
					Attach::Bearer => None,
					Attach::Basic { username } => Some(format!("basic:{username}")),
					Attach::Header { name } => Some(name.clone()),
				};
				Some(Credential::Secret(
					record.id,
					record.version.clone(),
					header,
				))
			}
			Some(CallSecret::Brokered {
				record,
				source,
				rest,
			}) => Some(Credential::Brokered(
				record.id,
				record.version.clone(),
				RouteSource(source.clone()),
				rest.clone(),
			)),
			None => None,
		};
		self
	}
	fn new(scope: SessionScope, server: &PluginServer) -> Self {
		Self {
			scope,
			connection: None,
			plugin: server.plugin.clone(),
			digest: server.digest.clone(),
			server: server.server.clone(),
		}
	}
}

struct Entry {
	service: Arc<Service>,
	used: Instant,
}

/// Only synchronous methods touch it, so the lock is never held across network I/O.
struct State {
	entries: HashMap<Key, Entry>,
	idle: Duration,
	reaping: bool,
}

impl State {
	/// The session if it is still usable, which counts as using it.
	fn live(&mut self, key: &Key) -> Option<Arc<Service>> {
		let entry = self.entries.get_mut(key)?;
		if (entry.used.elapsed() <= self.idle || Arc::strong_count(&entry.service) > 1)
			&& !entry.service.is_closed()
			&& !entry.service.is_transport_closed()
		{
			entry.used = Instant::now();
			return Some(entry.service.clone());
		}
		self.entries.remove(key);
		None
	}

	/// Dropping a session cancels it, and its worker then ends the server-side session.
	fn sweep(&mut self) {
		let idle = self.idle;
		self.entries.retain(|_, entry| {
			(entry.used.elapsed() <= idle || Arc::strong_count(&entry.service) > 1)
				&& !entry.service.is_closed()
				&& !entry.service.is_transport_closed()
		});
	}

	/// When replica memory is short, a Workspace already holding more than the mean must wait
	/// for its sessions to close or for memory to recover (ADR 0150).
	fn admit(&self, place: TrialPlace, memory_short: bool) -> Result<()> {
		if memory_short {
			let places: std::collections::HashSet<_> =
				self.entries.keys().map(|key| key.scope.place()).collect();
			let share = (self.entries.len() / places.len().max(1)).max(1);
			let held = self
				.entries
				.keys()
				.filter(|key| key.scope.place() == place)
				.count();
			if held > share {
				return Err(Error::Port(Box::new(McpSessionMemoryShort { share })));
			}
		}
		Ok(())
	}

	/// Keep the first live session. Recheck admission under the map lock after the handshake.
	fn adopt(
		&mut self,
		key: Key,
		service: Arc<Service>,
		memory_short: bool,
	) -> Result<Arc<Service>> {
		self.sweep();
		if let Some(existing) = self.live(&key) {
			return Ok(existing);
		}
		self.admit(key.scope.place(), memory_short)?;
		self.entries.insert(
			key,
			Entry {
				service: service.clone(),
				used: Instant::now(),
			},
		);
		Ok(service)
	}

	fn touch(&mut self, key: &Key, service: &Arc<Service>) {
		if let Some(entry) = self
			.entries
			.get_mut(key)
			.filter(|entry| Arc::ptr_eq(&entry.service, service))
		{
			entry.used = Instant::now();
		}
	}

	/// Removes `service` only, never a newer session that took its place.
	fn forget(&mut self, key: &Key, service: &Arc<Service>) {
		if self
			.entries
			.get(key)
			.is_some_and(|entry| Arc::ptr_eq(&entry.service, service))
		{
			self.entries.remove(key);
		}
	}

	fn take_scope(&mut self, scope: SessionScope) -> Vec<Arc<Service>> {
		self.sweep();
		let mut taken = Vec::new();
		self.entries.retain(|key, entry| {
			let ours = key.scope == scope;
			if ours {
				taken.push(entry.service.clone());
			}
			!ours
		});
		taken
	}
}

impl McpPluginSessions {
	pub fn new(origins: KeylessAccess, clients: ToolClients) -> Self {
		Self::with_idle(origins, clients, IDLE_LIMIT)
	}

	fn with_idle(origins: KeylessAccess, clients: ToolClients, idle: Duration) -> Self {
		Self {
			origins,
			clients,
			state: Arc::new(Mutex::new(State {
				entries: HashMap::new(),
				idle,
				reaping: false,
			})),
			view: View::Pool,
			memory: None,
		}
	}

	pub fn with_memory_shortage(mut self, memory: Arc<dyn McpMemoryShortage>) -> Self {
		self.memory = Some(memory);
		self
	}

	/// A Workspace's short-lived attach listings. Use `bind` for a leased Run.
	pub fn scoped(&self, tenant: TenantId, workspace: WorkspaceId) -> Self {
		Self {
			view: View::Workspace(tenant, workspace),
			..self.clone()
		}
	}

	/// A stale close can never cancel the replacement generation's session.
	pub fn bind(&self, tenant: TenantId, run: RunAuthority) -> Self {
		Self {
			view: View::Bound(tenant, SessionScope::Run(run)),
			..self.clone()
		}
	}

	pub(crate) fn trial(
		mut self,
		tenant: TenantId,
		scope: SessionScope,
		environment: Arc<dyn TrialEnvironment>,
	) -> Self {
		self.view = View::Trial(tenant, scope, environment);
		self
	}

	fn scope(&self, id: Uuid) -> Result<(TenantId, SessionScope)> {
		match self.view {
			View::Bound(tenant, scope) | View::Trial(tenant, scope, _) if scope.id() == id => {
				Ok((tenant, scope))
			}
			View::Workspace(tenant, workspace) => Ok((
				tenant,
				SessionScope::Trial {
					place: TrialPlace::Workspace(workspace),
					id,
				},
			)),
			_ => Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope)),
		}
	}

	fn key(&self, run: Uuid, server: &PluginServer, auth: Option<&CallSecret>) -> Result<Key> {
		let (tenant, scope) = self.scope(run)?;
		crate::tools::auth::validate_tenant(auth, tenant)?;
		Ok(Key::new(scope, server).with_auth(auth))
	}

	fn memory_short(&self) -> bool {
		self.memory
			.as_ref()
			.is_some_and(|memory| memory.memory_short())
	}

	fn state(&self) -> MutexGuard<'_, State> {
		self.state.lock().unwrap_or_else(PoisonError::into_inner)
	}

	/// The Run's session with the server. A refused destination fails before any I/O.
	async fn session(
		&self,
		key: &Key,
		config: &RemoteServer,
		auth: Option<&CallSecret>,
		previously_accepted: bool,
	) -> Attempt<Arc<Service>> {
		crate::tools::auth::validate(auth, config.url.as_str()).map_err(Fault::Early)?;
		{
			let memory_short = self.memory_short();
			let mut state = self.state();
			if let Some(service) = state.live(key) {
				return Ok(service);
			}
			state.sweep();
			state
				.admit(key.scope.place(), memory_short)
				.map_err(Fault::Early)?;
		}
		let client = self
			.clients
			.select_mcp(&self.origins, config.url.as_str(), auth)
			.map_err(Fault::Early)?;
		let service = open(client, config, auth, previously_accepted).await?;
		let memory_short = self.memory_short();
		let service = self
			.state()
			.adopt(key.clone(), Arc::new(service), memory_short)
			.map_err(Fault::Early)?;
		self.expire_when_idle();
		Ok(service)
	}

	/// One deadline task closes quiet deployments too. Its weak reference keeps neither the owner
	/// nor any service alive, and it stops when the map empties.
	fn expire_when_idle(&self) {
		{
			let mut state = self.state();
			if state.reaping {
				return;
			}
			state.reaping = true;
		}
		let state = Arc::downgrade(&self.state);
		tokio::spawn(async move {
			loop {
				let delay = {
					let Some(state) = state.upgrade() else {
						return;
					};
					let mut state = state.lock().unwrap_or_else(PoisonError::into_inner);
					state.sweep();
					if state.entries.is_empty() {
						state.reaping = false;
						return;
					}
					state
						.entries
						.values()
						.filter(|entry| Arc::strong_count(&entry.service) == 1)
						.map(|entry| state.idle.saturating_sub(entry.used.elapsed()))
						.min()
						// Live calls and input waits retain their services. Completion refreshes
						// `used`, so checking within one idle interval cannot miss that deadline.
						.unwrap_or(state.idle)
						.max(Duration::from_millis(1))
				};
				tokio::time::sleep(delay).await;
			}
		});
	}
}

impl McpPluginSessions {
	async fn list_once(
		&self,
		run: Uuid,
		server: &PluginServer,
		config: &RemoteServer,
		auth: Option<&CallSecret>,
	) -> Result<Vec<ListedTool>> {
		let key = self.key(run, server, auth)?;
		let service = self
			.session(&key, config, auth, false)
			.await
			.map_err(Fault::for_list)?;
		let _scope = service.service().enter(None, false)?;
		let result = list_tools(&service).await;
		self.state().touch(&key, &service);
		result.map_err(|fault| {
			// The Run pins nothing from a server that failed to list, so nothing will use the session.
			self.state().forget(&key, &service);
			fault.for_list()
		})
	}

	#[allow(clippy::too_many_arguments)] // Keeps the port's complete wire-round identity and checkpoint together.
	async fn round_once(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: Uuid,
		server: &PluginServer,
		config: &RemoteServer,
		tool: &str,
		expected_digest: &str,
		replay_safe: bool,
		arguments: Value,
		operation_key: &str,
		checkpoint: Option<&CallCheckpoint>,
		inputs: Option<Arc<dyn PluginInputs>>,
		auth: Option<&CallSecret>,
	) -> Result<ToolRound> {
		let params = arguments
			.as_object()
			.ok_or_else(|| Error::from(OutsideRefusal::ArgumentsNotObject.error()))?;
		let previously_accepted = checkpoint.is_some_and(|checkpoint| {
			checkpoint.input.is_some() || checkpoint.continuation_sends > 0
		});
		let key = self.key(run, server, auth)?;
		let service = match outside
			.exclusive(async || self.session(&key, config, auth, previously_accepted).await)
			.await
		{
			Ok(service) => service,
			Err(fault) => {
				return crate::tools::tool_setup_failure(fault.for_call(), replay_safe)
					.map(ToolRound::Complete);
			}
		};
		let scope = match service.service().enter(None, previously_accepted) {
			Ok(scope) => scope,
			Err(error) => {
				return after_earlier_rounds(Err(error), previously_accepted, replay_safe)
					.map(ToolRound::Complete);
			}
		};
		if let Err(fault) = outside
			.exclusive(async || verify(&service, tool, expected_digest).await)
			.await
		{
			self.state().forget(&key, &service);
			let setup = crate::tools::tool_setup_failure(fault.for_call(), replay_safe);
			return after_earlier_rounds(setup, previously_accepted, replay_safe)
				.map(ToolRound::Complete);
		}
		if let View::Trial(_, trial, environment) = &self.view {
			environment
				.admit_call(
					outside,
					*trial,
					server,
					config,
					auth,
					StdioInvocation {
						tool,
						schema_digest: expected_digest,
						arguments: &arguments,
						operation_key,
					},
				)
				.await?;
		}
		// Schema verification cannot elicit or sample; only the tool call may use these ports.
		scope.inputs(inputs);
		let mut request =
			CallToolRequestParams::new(tool.to_owned()).with_arguments(params.clone());
		if let Some(checkpoint) = checkpoint
			&& let Some(input) = &checkpoint.input
		{
			if checkpoint.next_input().is_some() {
				// An earlier round was sent and answered.
				return Ok(after_send(McpFailure::InputIncomplete, replay_safe));
			}
			request.request_state = input.request_state.clone();
			request.input_responses =
				(!input.requests.is_empty()).then(|| checkpoint.responses.clone());
		}
		// Session recovery never replays a sent tool request, except a definitive
		// HTTP 401 before execution; the outer authentication layer retries that once. A lost result is
		// reconciled through the invocation journal, including Read-only tools.
		let result = outside
			.exclusive(async || service.call_tool_once(request).await)
			.await;
		self.state().touch(&key, &service);
		match result {
			Ok(CallToolResponse::Complete(result)) => {
				Ok(ToolRound::Complete(wire::result_value(result)?))
			}
			Ok(CallToolResponse::InputRequired(result)) => {
				let requests = result
					.input_requests
					.unwrap_or_default()
					.into_iter()
					.map(|(id, request)| {
						let raw = serde_json::to_value(request)?;
						Ok((
							id,
							InputRequest {
								method: raw["method"].as_str().unwrap_or_default().into(),
								params: raw["params"].clone(),
							},
						))
					})
					.collect::<Result<_>>()?;
				let input = RequiredInput {
					request_state: result.request_state,
					requests,
				};
				if let Err(error) = input.validate() {
					let Some(failure) = McpFailure::of(&error) else {
						return Err(error.into());
					};
					return Ok(after_send(failure, replay_safe));
				}
				Ok(ToolRound::InputRequired(input))
			}
			Ok(_) => Ok(after_send(McpFailure::TasksUnsupported, replay_safe)),
			Err(ServiceError::McpError(error)) => {
				crate::tools::mcp_protocol_result(error.code.0, &error.message, replay_safe)
					.map(ToolRound::Complete)
			}
			Err(error) => {
				self.state().forget(&key, &service);
				crate::tools::tool_service_failure(call_error(&error), replay_safe)
					.map(ToolRound::Complete)
			}
		}
	}
}

/// The answer of a round that ends in `failure` after the server already has the call.
fn after_send(failure: McpFailure, replay_safe: bool) -> ToolRound {
	ToolRound::Complete(OutsideRefusal::Mcp(failure).receipt(Ended::sent(replay_safe)))
}

/// A refusal met after an earlier round of the call was sent can no longer say that nothing
/// ran, so it is answered with a receipt.
fn after_earlier_rounds(
	result: Result<Value>,
	previously_accepted: bool,
	replay_safe: bool,
) -> Result<Value> {
	match result {
		Err(Error::ToolRefused(refusal)) if previously_accepted => {
			match OutsideRefusal::named(&refusal) {
				Some(outside) => Ok(outside.clone().receipt(Ended::sent(replay_safe))),
				None => Err(Error::ToolRefused(refusal)),
			}
		}
		other => other,
	}
}

/// Waits for the server-side session to end when no call still holds it; otherwise the last
/// holder's drop cancels it.
async fn end(service: Arc<Service>) {
	service.cancellation_token().cancel();
	if let Ok(service) = Arc::try_unwrap(service) {
		let _ = service.cancel().await;
	}
}

async fn open(
	client: &reqwest::Client,
	config: &RemoteServer,
	auth: Option<&CallSecret>,
	previously_accepted: bool,
) -> Attempt<Service> {
	let invalid = || Fault::Early(OutsideRefusal::HeaderInvalid.error().into());
	let mut headers = HashMap::new();
	for header in &config.headers {
		headers.insert(
			HeaderName::from_bytes(header.name.as_bytes()).map_err(|_| invalid())?,
			HeaderValue::from_str(&header.value).map_err(|_| invalid())?,
		);
	}
	let mut transport_config =
		StreamableHttpClientTransportConfig::with_uri(config.url.as_str()).custom_headers(headers);
	transport_config.reinit_on_expired_session = false;
	transport_config.max_sse_event_size = 256_000;
	let inputs = Inputs::default();
	inputs.progress.begin(previously_accepted);
	let transport = StreamableHttpClientTransport::with_client(
		BoundedClient::new(client.clone(), auth, inputs.progress.clone()).map_err(Fault::Early)?,
		transport_config,
	);
	timeout(
		TOOL_TIMEOUT,
		inputs.serve_with_lifecycle(
			transport,
			ClientLifecycleMode::Auto {
				preferred_versions: vec![rmcp::model::ProtocolVersion::LATEST],
				legacy_version: Some(
					serde_json::from_value(serde_json::json!("2025-06-18"))
						.expect("supported legacy MCP revision"),
				),
			},
		),
	)
	.await
	.map_err(|_| Fault::Timeout)?
	.map_err(|error| Fault::Init(Box::new(error)))
}

/// Every tool of the server, within the shared deadline and byte budget.
async fn list_tools(service: &Service) -> Attempt<Vec<ListedTool>> {
	let tools = aidash_application::mcp_listing::list(|cursor| async move {
		let page = service
			.list_tools(Some(PaginatedRequestParams::default().with_cursor(cursor)))
			.await
			.map_err(|error| {
				let mapped = listing_error(&error);
				if matches!(&mapped, Error::Port(source) if source.is::<ListFailure>()) {
					Fault::Early(mapped)
				} else {
					Fault::Service(error)
				}
			})?;
		Ok::<_, Fault>(aidash_application::mcp_listing::Page {
			tools: page.tools,
			next_cursor: page.next_cursor,
		})
	})
	.await?;
	Ok(tools
		.into_iter()
		.map(|tool| ListedTool {
			name: tool.name.into_owned(),
			description: tool.description.map(std::borrow::Cow::into_owned),
			input_schema: Value::Object((*tool.input_schema).clone()),
		})
		.collect())
}

/// The tool the Run pinned must still be listed with the schema it pinned.
async fn verify(service: &Service, tool: &str, expected_digest: &str) -> Attempt<()> {
	let listed = list_tools(service).await?;
	match listed.iter().find(|listed| listed.name == tool) {
		Some(listed) if schema_digest(&listed.input_schema) == expected_digest => Ok(()),
		_ => Err(Fault::Early(
			OutsideRefusal::CapabilityChanged {
				tool: tool.to_owned(),
			}
			.error()
			.into(),
		)),
	}
}

/// What went wrong with a session, before the operation maps it to the port's errors.
enum Fault {
	/// Already an application error: a refused destination, an invalid argument or header, or a
	/// changed capability.
	Early(Error),
	Init(Box<ClientInitializeError>),
	Service(ServiceError),
	Timeout,
}

impl From<ListFailure> for Fault {
	fn from(failure: ListFailure) -> Self {
		Self::Early(failure.into())
	}
}

impl Fault {
	/// A refused destination is [`Error::ForbiddenBecause`]; anything else is the cause code of a
	/// [`ListFailure`].
	fn for_list(self) -> Error {
		match self {
			Self::Early(error) => error,
			Self::Init(error) => match initialization_error(&error) {
				error @ Error::ForbiddenBecause(_) => error,
				error if crate::tools::auth::is_connection(&error) => error,
				error if crate::tools::auth::error_value(&error).is_some() => error,
				_ if unreachable(&error) => ListFailure::Unreachable.into(),
				_ => ListFailure::InitializeFailed.into(),
			},
			Self::Service(error) => match call_error(&error) {
				error @ Error::ForbiddenBecause(_) => error,
				error if crate::tools::auth::is_connection(&error) => error,
				error if crate::tools::auth::error_value(&error).is_some() => error,
				_ => service_failure(&error).into(),
			},
			Self::Timeout => ListFailure::Unreachable.into(),
		}
	}

	/// The mapping `HttpTools` gives an MCP call.
	fn for_call(self) -> Error {
		match self {
			Self::Early(error) => error,
			Self::Init(error) => initialization_error(&error),
			Self::Service(error) => call_error(&error),
			Self::Timeout => Error::upstream(
				aidash_application::upstream::Service::Plugin,
				"call Plugin session",
				"MCP request timed out",
			),
		}
	}
}

fn transport_failure(error: &ServiceError) -> Option<&Failure> {
	match error {
		ServiceError::TransportSend(source) => source.error.downcast_ref::<Failure>(),
		_ => None,
	}
}

/// The server could not be reached at all, as opposed to answering unusably.
fn unreachable(error: &ClientInitializeError) -> bool {
	if let ClientInitializeError::LegacyFallbackFailed { fallback, .. } = error {
		return unreachable(fallback);
	}
	let ClientInitializeError::TransportError { error, .. } = error else {
		return false;
	};
	match error.error.downcast_ref::<Failure>() {
		Some(Failure::Client(wire::WireError::Http(source))) => {
			source.is_connect() || source.is_timeout()
		}
		Some(Failure::Io(_)) => true,
		_ => false,
	}
}

fn service_failure(error: &ServiceError) -> ListFailure {
	match error {
		ServiceError::TransportSend(_) => match transport_failure(error) {
			Some(
				Failure::UnexpectedServerResponse(_)
				| Failure::UnexpectedContentType(_)
				| Failure::Deserialize(_)
				| Failure::Sse(_),
			) => ListFailure::InvalidResponse,
			_ => ListFailure::Unreachable,
		},
		ServiceError::TransportClosed | ServiceError::Timeout { .. } => ListFailure::Unreachable,
		_ => ListFailure::InvalidResponse,
	}
}

#[async_trait]
impl PluginSessions for McpPluginSessions {
	fn for_workspace(&self, workspace: WorkspaceId) -> Option<Arc<dyn PluginSessions>> {
		match self.view {
			// The pool does not know whose credentials a Workspace may use: see `scoped`.
			View::Workspace(_, current) if current == workspace => Some(Arc::new(self.clone())),
			View::Bound(_, scope) if scope.place() == TrialPlace::Workspace(workspace) => {
				Some(Arc::new(self.clone()))
			}
			_ => None,
		}
	}

	async fn list(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: Uuid,
		server: &PluginServer,
		config: &RemoteServer,
		auth: Option<&CallSecret>,
	) -> Result<Vec<ListedTool>> {
		let result = outside
			.exclusive(async || self.list_once(run, server, config, auth).await)
			.await;
		if let Err(error) = &result
			&& crate::tools::auth::retry(error, auth).await
		{
			return outside
				.exclusive(async || self.list_once(run, server, config, auth).await)
				.await
				.map_err(|error| crate::tools::auth::finish(error, auth));
		}
		result.map_err(|error| crate::tools::auth::finish(error, auth))
	}
	async fn call(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: Uuid,
		server: &PluginServer,
		config: &RemoteServer,
		tool: &str,
		expected_digest: &str,
		replay_safe: bool,
		arguments: Value,
		key: &str,
		auth: Option<&CallSecret>,
	) -> Result<Value> {
		match outside
			.deadline(TOOL_TIMEOUT)
			.run(self.round(
				outside,
				run,
				server,
				config,
				tool,
				expected_digest,
				replay_safe,
				arguments,
				key,
				None,
				None,
				auth,
			))
			.await
			.map_err(|_| Fault::Timeout.for_call())??
		{
			ToolRound::Complete(value) => Ok(value),
			// No input can be given here, and the server already has the call.
			ToolRound::InputRequired(_) => {
				Ok(OutsideRefusal::Mcp(McpFailure::InputDenied).receipt(Ended::sent(replay_safe)))
			}
		}
	}
	async fn round(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: Uuid,
		server: &PluginServer,
		config: &RemoteServer,
		tool: &str,
		expected_digest: &str,
		replay_safe: bool,
		arguments: Value,
		key: &str,
		checkpoint: Option<&CallCheckpoint>,
		inputs: Option<Arc<dyn PluginInputs>>,
		auth: Option<&CallSecret>,
	) -> Result<ToolRound> {
		let mut result = self
			.round_once(
				outside,
				run,
				server,
				config,
				tool,
				expected_digest,
				replay_safe,
				arguments.clone(),
				key,
				checkpoint,
				inputs.clone(),
				auth,
			)
			.await;
		if let Err(error) = &result
			&& !matches!(self.view, View::Trial(..))
			&& crate::tools::auth::retry(error, auth).await
		{
			result = self
				.round_once(
					outside,
					run,
					server,
					config,
					tool,
					expected_digest,
					replay_safe,
					arguments,
					key,
					checkpoint,
					inputs,
					auth,
				)
				.await;
		}
		match result {
			Err(error) => {
				let error = crate::tools::auth::finish(error, auth);
				crate::tools::auth::error_value(&error)
					.map(ToolRound::Complete)
					.ok_or(error)
			}
			value => value,
		}
	}

	async fn close(&self, outside: &mut aidash_application::OutsideTx, run: Uuid) {
		let Ok((_, scope)) = self.scope(run) else {
			return;
		};
		let ended = self.state().take_scope(scope);
		let mut group = aidash_application::TaskGroup::new();
		for session in ended {
			group.spawn(outside, end(session));
		}
		let _ = group.join_all_ordered().await;
	}
}

#[cfg(test)]
mod tests;
