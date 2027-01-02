//! Each test has its own operation, pinned package and disposable storage.
//! A trial never mounts an Agent's saved Plugin data or enables the package.
use super::*;
use crate::models::TenantConnections;
use aidash_capability::workspace_secret::{Attach, SecretSubject};
use aidash_domain::agent_plugin::{
	AgentPluginRef, McpServer, PluginFile, RemoteServer, check::TrialCall,
};
use aidash_integrations::{
	plugin_trial::{IsolatedPluginTrialHost, Isolation, TrialEnvironment},
	runner::{PluginAccess, PluginAction, PodLease, RunnerHttp, StdioHost},
	tools::ToolClients,
};
use aidash_runner_protocol::{EgressCredential, PodReceipt};
use app::{
	ports::tools::{PluginServer, SessionScope, StdioInvocation, TrialPlace},
	workspace_secrets::{
		BearerSource, CallSecret, ConnectionRecord, Resolved, SecretCall, SecretRoute,
		SecretRouteSource, endpoint_destination, forward_rest,
	},
};
use async_trait::async_trait;
use secrecy::SecretString;
use std::sync::{
	Arc,
	atomic::{AtomicBool, Ordering},
};
use tokio::sync::Mutex;

pub(crate) fn host(store: &Store) -> Result<IsolatedPluginTrialHost> {
	let entries = std::env::var("AIDASH_KEYLESS_PRIVATE_ORIGINS").unwrap_or_default();
	let permitted = aidash_domain::keyless::PermittedOrigins::parse(
		entries
			.split(',')
			.map(str::trim)
			.filter(|entry| !entry.is_empty()),
	)?;
	Ok(IsolatedPluginTrialHost {
		origins: app::provider_access::KeylessAccess::permitting(permitted),
		clients: ToolClients::new()?,
		environment: Arc::new(Environment {
			store: store.clone(),
			trial: Mutex::default(),
		}),
	})
}

struct Environment {
	store: Store,
	trial: Mutex<Option<Arc<Trial>>>,
}

struct Trial {
	store: Store,
	scope: SessionScope,
	reader: Reader,
	tenant: TenantId,
	package: AgentPluginRef,
	expires: DateTime<Utc>,
	closed: AtomicBool,
	runner: Option<Runner>,
	pod: Mutex<Option<PodReceipt>>,
	pending: Mutex<Vec<TrialCall>>,
}

impl Trial {
	async fn check(
		&self,
		outside: &mut OutsideTx,
		scope: SessionScope,
		server: &PluginServer,
	) -> app::Result<()> {
		if self.scope != scope
			|| server.digest != self.package.digest
			|| server.plugin != self.package.name
			|| !self.package.servers.contains_key(&server.server)
			|| self.closed.load(Ordering::Acquire)
		{
			return Err(denied().into());
		}
		self.authorized(outside).await
	}

	/// Whoever asked for the trial has to be allowed to until it ends.
	async fn authorized(&self, outside: &mut OutsideTx) -> app::Result<()> {
		if Utc::now() >= self.expires {
			return Err(denied().into());
		}
		match self.reader {
			Reader::Tenant(by) => administrate(&self.store, outside, by, async |_, _| Ok(())).await,
			reader => reader.read(&self.store, outside, async |_, _| Ok(())).await,
		}
	}

	async fn consume(&self, server: &PluginServer, call: StdioInvocation<'_>) -> app::Result<()> {
		let mut pending = self.pending.lock().await;
		let index = pending
			.iter()
			.position(|c| {
				c.server == server.server && c.tool == call.tool && &c.arguments == call.arguments
			})
			.ok_or_else(denied)?;
		pending.remove(index);
		Ok(())
	}

	async fn remote(
		&self,
		outside: &mut OutsideTx,
		server: &PluginServer,
		config: &RemoteServer,
	) -> app::Result<(String, String, TenantConnections)> {
		if !matches!(self.package.servers.get(&server.server),Some(McpServer::Remote(saved)) if saved == config)
		{
			return Err(denied().into());
		}
		self.check(outside, self.scope, server).await?;
		let host = aidash_domain::workspace_secrets::endpoint_host(config.url.as_str())?;
		let target = config
			.url
			.port()
			.map_or_else(|| host.clone(), |port| format!("{host}:{port}"));
		let place = self.scope.place();
		let managed = self.store.connection_broker.is_some();
		let row = self
			.reader
			.read(&self.store, outside, async |tx, tenant| {
				let now = crate::store::clock(tx).await?;
				let mut found = None;
				for row in TenantConnections::rows(tx, tenant.get()).await? {
					let connection = crate::store::registry::connection(row.clone())?;
					let scope = &connection.scope;
					let usable = row.state == "active"
						&& row.revoked_at.is_none()
						&& (row.access_expires_at.is_none_or(|t| t > now)
							|| managed
								&& row.settings["oauth"] == true
								&& row.settings["refresh"] == true)
						&& scope.destinations.contains(&target)
						&& scope.operations.contains("tools/list")
						&& match place {
							TrialPlace::Tenant(_) => true,
							TrialPlace::Workspace(ws) => scope.workspace_scope.permits(ws),
						};
					if usable && found.replace(row).is_some() {
						return Err(denied());
					}
				}
				found.ok_or_else(denied)
			})
			.await?;
		// The allowlist checks the host with port. CallSecret checks a
		// bare host and the full canonical resource separately.
		Ok((host, target, row))
	}

	fn bound(&self, row: &TenantConnections) -> bool {
		row.credential_resource.is_some() || row.settings.get("secret").is_some()
	}
}

struct Credential {
	trial: Arc<Trial>,
	server: PluginServer,
	config: RemoteServer,
	connection: Uuid,
	revision: i64,
	oauth: Option<(String, i64)>,
	invalid: AtomicBool,
}

impl Credential {
	async fn resolve(&self) -> app::Result<Resolved> {
		if self.invalid.load(Ordering::Acquire) {
			return Err(denied().into());
		}
		let (trial, connection, revision, oauth, server, config) = (
			self.trial.clone(),
			self.connection,
			self.revision,
			self.oauth.clone(),
			self.server.clone(),
			self.config.clone(),
		);
		try_isolated_root(move |outside| {
			Box::pin(async move {
				let (_, destination, row) = trial.remote(outside, &server, &config).await?;
				let tenant = trial.tenant;
				let managed = trial.store.connection_broker.is_some();
				// A brokered OAuth refresh advances the pin on this same
				// Connection. Every request rechecks the live destination.
				let refreshed = oauth.is_some_and(|(resource, generation)| {
					row.settings["oauth"] == true
						&& row.credential_resource.as_ref() == Some(&resource)
						&& row.refresh_generation > generation
						&& row.revision > revision
				});
				if row.id != connection
					|| !trial.bound(&row)
					|| (row.revision != revision && !refreshed)
				{
					return Err(denied().into());
				}
				if managed {
					let id = trial.scope.id();
					let subject = match trial.reader {
						Reader::Workspace(_, Principal::Run(auth)) => {
							crate::identity::run_subject(tenant, auth, id)
						}
						_ => SecretSubject::Workbench {
							tenant_id: tenant,
							call: id,
						},
					};
					let call = SecretCall {
						destination: endpoint_destination(config.url.as_str())?,
						methods: vec!["GET".into(), "POST".into(), "DELETE".into()],
						attach: Attach::Bearer,
						subject,
						max_response_bytes: None,
					};
					return crate::identity::forward(
						&trial.store,
						outside,
						tenant,
						connection.into(),
						call,
					)
					.await
					.map(Resolved::Brokered);
				}
				let (host, value) = crate::identity::credential(
					&trial.store,
					outside,
					tenant,
					connection.into(),
					&destination,
				)
				.await?;
				if host != destination {
					return Err(denied().into());
				}
				Ok(Resolved::Value(value))
			})
		})
		.await
		.map_err(|_| app::Error::Unavailable("Worker draining".into()))?
	}
}

#[async_trait]
impl BearerSource for Credential {
	fn tenant_id(&self) -> TenantId {
		self.trial.tenant
	}

	async fn bearer(&self) -> app::Result<SecretString> {
		match self.resolve().await? {
			Resolved::Value(value) => Ok(value),
			Resolved::Brokered(_) => Err(denied().into()),
		}
	}

	async fn invalidate(&self) {
		self.invalid.store(true, Ordering::Release);
	}
}

#[async_trait]
impl SecretRouteSource for Credential {
	fn tenant_id(&self) -> TenantId {
		self.trial.tenant
	}

	async fn route(&self) -> app::Result<SecretRoute> {
		match self.resolve().await? {
			Resolved::Brokered(route) => Ok(route),
			Resolved::Value(_) => Err(denied().into()),
		}
	}

	async fn invalidate(&self) {
		self.invalid.store(true, Ordering::Release);
	}
}

#[async_trait]
impl PluginAccess for Trial {
	async fn admit(
		&self,
		outside: &mut OutsideTx,
		scope: SessionScope,
		server: &PluginServer,
		action: PluginAction<'_>,
	) -> app::Result<(PodLease, Option<EgressCredential>)> {
		let runner = self
			.runner
			.as_ref()
			.ok_or_else(|| app::Error::Unavailable("Runner disabled".into()))?;
		if matches!(action, PluginAction::Stop(_)) && scope == self.scope {
			return Ok((runner::lease(scope), None));
		}
		self.check(outside, scope, server).await?;
		if let PluginAction::Invoke(call) = action {
			self.consume(server, call).await?;
		}
		let mut pod = self.pod.lock().await;
		if pod.is_none() {
			let lease = runner::lease_at(scope, self.expires);
			let (_, receipt) = runner.ensure_pod(&self.store, outside, &lease, 1).await?;
			*pod = Some(receipt);
			self.check(outside, scope, server).await?;
		}
		// No proxy credentials or Workspace Secrets enter a local trial.
		Ok((runner::lease_at(scope, self.expires), None))
	}
}

impl Environment {
	async fn current(&self, scope: SessionScope) -> app::Result<Arc<Trial>> {
		self.trial
			.lock()
			.await
			.clone()
			.filter(|t| t.scope == scope)
			.ok_or_else(|| denied().into())
	}
}

#[async_trait]
impl TrialEnvironment for Environment {
	async fn isolate(
		&self,
		outside: &mut OutsideTx,
		by: By,
		scope: SessionScope,
		package: &AgentPluginRef,
		files: &[PluginFile],
		calls: &[TrialCall],
	) -> app::Result<Isolation> {
		let reader = Reader::from(by);
		let mut slot = self.trial.lock().await;
		if slot.is_some() {
			return Err(denied().into());
		}
		let tenant = reader
			.read(&self.store, outside, async |_, tenant| Ok(tenant))
			.await?;
		let runner = Runner::configured().await?;
		// Skill-only and remote checks do not require an execution backend.
		// PluginAccess refuses every stdio request before I/O when disabled.
		let http = runner.as_ref().map(|r| r.http.clone()).unwrap_or_else(|| {
			Arc::new(RunnerHttp {
				endpoint: String::new(),
				tls: Default::default(),
			})
		});
		let trial = Arc::new(Trial {
			store: self.store.clone(),
			scope,
			reader,
			tenant,
			package: package.clone(),
			runner,
			pod: Mutex::default(),
			pending: Mutex::new(calls.to_vec()),
			expires: Utc::now() + chrono::Duration::minutes(10),
			closed: AtomicBool::new(false),
		});
		trial.authorized(outside).await?;
		let host = StdioHost::new(scope, files.to_vec(), http, trial.clone())?;
		*slot = Some(trial);
		Ok(Isolation {
			tenant_id: tenant,
			host: Arc::new(host),
		})
	}

	async fn connection(
		&self,
		outside: &mut OutsideTx,
		scope: SessionScope,
		server: &PluginServer,
		config: &RemoteServer,
	) -> app::Result<Option<CallSecret>> {
		let trial = self.current(scope).await?;
		let (host, _, row) = trial.remote(outside, server, config).await?;
		if !trial.bound(&row) {
			return Ok(None);
		}
		let resource = aidash_domain::oauth_connections::canonical_resource(config.url.as_str())
			.map_err(|_| denied())?;
		let record = ConnectionRecord {
			id: row.id,
			resource,
			host,
		};
		let source = Arc::new(Credential {
			oauth: row
				.credential_resource
				.filter(|_| {
					trial.store.connection_broker.is_some() && row.settings["oauth"] == true
				})
				.map(|resource| (resource, row.refresh_generation)),
			trial,
			server: server.clone(),
			config: config.clone(),
			connection: row.id,
			revision: row.revision,
			invalid: AtomicBool::new(false),
		});
		Ok(Some(if source.trial.store.connection_broker.is_some() {
			CallSecret::BrokeredConnection {
				record,
				source,
				rest: forward_rest(config.url.as_str())?,
			}
		} else {
			CallSecret::Connection { record, source }
		}))
	}

	async fn admit_call(
		&self,
		outside: &mut OutsideTx,
		scope: SessionScope,
		server: &PluginServer,
		config: &RemoteServer,
		auth: Option<&CallSecret>,
		call: StdioInvocation<'_>,
	) -> app::Result<()> {
		let trial = self.current(scope).await?;
		let (host, _, row) = trial.remote(outside, server, config).await?;
		// Only the person requesting this exact trial can consent to an
		// external call. A Run cannot use a trial to bypass Task approval.
		let operations: Vec<String> = serde_json::from_value(row.operations.clone())?;
		if matches!(trial.reader, Reader::Workspace(_, Principal::Run(_)))
			|| !operations.iter().any(|op| op == call.tool)
		{
			return Err(denied().into());
		}
		match auth {
			Some(
				CallSecret::Connection { record, .. }
				| CallSecret::BrokeredConnection { record, .. },
			) if trial.bound(&row)
				&& matches!(auth, Some(CallSecret::BrokeredConnection { .. }))
					== trial.store.connection_broker.is_some()
				&& record.id == row.id
				&& record.host == host
				&& aidash_domain::oauth_connections::canonical_resource(config.url.as_str())
					.is_ok_and(|url| url == record.resource) => {}
			None if !trial.bound(&row) => {}
			_ => return Err(denied().into()),
		}
		trial.consume(server, call).await
	}

	async fn discard(&self, outside: &mut OutsideTx, scope: SessionScope) -> app::Result<()> {
		let trial = self.current(scope).await?;
		trial.closed.store(true, Ordering::Release);
		let mut pod = trial.pod.lock().await;
		if let (Some(receipt), Some(runner)) = (pod.as_ref(), &trial.runner) {
			let lease = runner::lease(scope);
			runner
				.http
				.pod(&lease)
				.stop(outside, &scope.id().to_string())
				.await?;
			if let Err(err) = runner
				.http
				.pod(&lease)
				.release(outside, receipt.claim_uid.clone())
				.await
			{
				if aidash_integrations::runner::RunnerRefusal::of(&err).is_some_and(|r| {
					r.code == aidash_runner_protocol::ExecutionPodErrorCode::PurgeUnconfirmed
				}) {
					tokio::time::sleep(std::time::Duration::from_secs(2)).await;
					let retry_lease = runner::lease(scope);
					runner
						.http
						.pod(&retry_lease)
						.release(outside, receipt.claim_uid.clone())
						.await?;
				} else {
					return Err(err);
				}
			}
			*pod = None;
		}
		Ok(())
	}
}
