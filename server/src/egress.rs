//! A signed Run identity never suffices on its own. Recheck the actual
//! lease, grant and membership in the original Workspace.
use crate::{Store, database};
use aidash_application::{
	Error, OutsideTx, Result,
	coordination::WorkspaceState,
	egress::{EgressScopes, ExternalAdmission, ScopeAuthority, ScopeSettings},
	external_operations::DispatchDecision,
	ports::WorkspaceRepository,
	tenants::TenantDirectory,
};
use aidash_domain::{
	ForbiddenReason, RunAuthority, TaskId, TenantId,
	consent::CallEffect,
	egress::{AllowedHosts, ScopeId},
	external_operations::{DispatchPermit, OperationState},
};
use aidash_integrations::egress::{
	GatewaySettings, ServiceArguments, ServiceDispatch, ServiceRequest,
};
use aidash_runner_protocol::EgressCredential;
use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use hmac::{Hmac, Mac};
use secrecy::{ExposeSecret, SecretString};
use sha2::Sha256;
use std::{ffi::OsStr, sync::Arc};
use tokio::{net::TcpListener, sync::watch};

#[path = "apps/execution/repositories/scope_egress.rs"]
mod scopes;
use scopes::DurableScopes;
#[cfg(test)]
mod tests;

pub(crate) async fn enforce(
	revocations: aidash_integrations::egress::Revocations,
	mut events: tokio::sync::mpsc::Receiver<aidash_integrations::nats::WakeEvent>,
	mut stop: watch::Receiver<bool>,
) -> crate::Result<()> {
	use aidash_integrations::nats::WakeEvent;
	while !*stop.borrow() {
		tokio::select! {
			_ = stop.changed() => break,
			event = events.recv() => match event {
				Some(WakeEvent::Enforcement(signal)) => revocations.revoke(
					signal.workspace_id.into(),signal.run_id.into(),signal.execution_generation
				),
				Some(_) => {},
				None => break,
			}
		}
	}
	Ok(())
}

fn denied() -> Error {
	Error::ForbiddenBecause(ForbiddenReason::AuthorityChanged)
}

fn mac(store: &Store, signed: &str) -> Result<Hmac<Sha256>> {
	let mut mac = Hmac::new_from_slice(store.identity.signing_key()?)
		.map_err(|_| Error::Internal("Run signing key".into()))?;
	mac.update(signed.as_bytes());
	Ok(mac)
}

fn sign(store: &Store, signed: &str) -> Result<SecretString> {
	let signature = URL_SAFE_NO_PAD.encode(mac(store, signed)?.finalize().into_bytes());
	Ok(format!("{signed}.{signature}").into())
}

pub fn issue(store: &Store, auth: RunAuthority) -> Result<SecretString> {
	let payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&auth)?);
	sign(store, &format!("run.v1.{payload}"))
}

/// What a process in a Pod shows the Egress gateway, and nobody else: the server's own routes
/// refuse it. The Runner reads the Tenant in it to find the gateway with the Tenant's IP address.
pub(crate) fn issue_for_pod(
	store: &Store,
	tenant: TenantId,
	auth: RunAuthority,
) -> Result<SecretString> {
	let tenant = URL_SAFE_NO_PAD.encode(tenant.to_string());
	let payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&auth)?);
	sign(store, &format!("aidash-run-v1.egress.{tenant}.{payload}"))
}

/// The way out for a process that a Run starts in its Execution Pod. `None` if this Deployment has
/// no Egress gateway: the Runner refuses a credential then, and the process has no network.
pub(crate) async fn pod_credential(
	store: &Store,
	outside: &mut OutsideTx,
	auth: RunAuthority,
) -> Result<Option<EgressCredential>> {
	let Some(path) = std::env::var_os("AIDASH_CAPABILITY_PROFILE") else {
		return Ok(None);
	};
	let profile = tokio::fs::read(path)
		.await
		.map_err(|_| Error::Unavailable("Runner profile".into()))?;
	if !has_gateway(&serde_json::from_slice(&profile)?) {
		return Ok(None);
	}
	let tenant = store
		.workspace_tenant(outside, auth.workspace_id)
		.await?
		.ok_or_else(denied)?;
	let credential = issue_for_pod(store, tenant, auth)?;
	Ok(Some(EgressCredential(
		credential.expose_secret().to_owned(),
	)))
}

fn has_gateway(profile: &serde_json::Value) -> bool {
	profile["egress"]["endpoint"]
		.as_str()
		.is_some_and(|endpoint| !endpoint.is_empty())
}

fn verify(store: &Store, token: &str) -> Result<RunAuthority> {
	let (signed, signature) = token
		.rsplit_once('.')
		.filter(|_| token.len() <= 512)
		.ok_or(Error::Unauthorized)?;
	let payload = match signed.split('.').collect::<Vec<_>>()[..] {
		["run", "v1", payload] | ["aidash-run-v1", "egress", _, payload] => payload,
		_ => return Err(Error::Unauthorized),
	};
	mac(store, signed)?
		.verify_slice(
			&URL_SAFE_NO_PAD
				.decode(signature)
				.map_err(|_| Error::Unauthorized)?,
		)
		.map_err(|_| Error::Unauthorized)?;
	serde_json::from_slice(
		&URL_SAFE_NO_PAD
			.decode(payload)
			.map_err(|_| Error::Unauthorized)?,
	)
	.map_err(|_| Error::Unauthorized)
}

/// Whether the operator lets a Workspace connect to every public host. They do unless they say
/// otherwise, and a value that is no clear yes says otherwise.
fn operator_allows_all(set: Option<&OsStr>) -> bool {
	set.is_none_or(|value| {
		value
			.to_str()
			.is_some_and(|value| value == "1" || value.eq_ignore_ascii_case("true"))
	})
}

/// What a credential of the Run reaches at least: no host at all.
pub(crate) fn scope(auth: RunAuthority) -> ScopeSettings {
	ScopeSettings {
		id: ScopeId {
			workspace_id: auth.workspace_id,
			run_id: auth.run_id,
		},
		execution_generation: auth.generation,
		services: None,
		allowed_hosts: AllowedHosts::none(),
		budget: Default::default(),
		anomaly: Default::default(),
		operator_allows_all: false,
		tunnel_limits: Default::default(),
	}
}

/// The hosts that `credential` reaches through the gateway.
#[cfg(test)]
pub(crate) async fn reached(
	store: &Store,
	outside: &mut OutsideTx,
	credential: &str,
) -> Result<AllowedHosts> {
	let scopes = DurableScopes {
		store: store.clone(),
		tools: None,
	};
	let (_, settings) = scopes.settings(outside, credential).await?;
	Ok(settings.allowed_hosts)
}

fn task_of(state: &WorkspaceState, id: ScopeId) -> Result<TaskId> {
	state
		.tasks
		.values()
		.find(|task| task.runs.contains_key(&id.run_id))
		.map(|task| task.task.id)
		.ok_or_else(denied)
}

pub async fn authenticate(
	store: &Store,
	outside: &mut OutsideTx,
	credential: &str,
) -> Result<RunAuthority> {
	let (auth, _) = resolve(store, outside, credential).await?;
	Ok(auth)
}

/// The Run that a credential belongs to, and what it reaches.
async fn resolve(
	store: &Store,
	outside: &mut OutsideTx,
	credential: &str,
) -> Result<(RunAuthority, ScopeSettings)> {
	let auth = verify(store, credential)?;
	let set = std::env::var_os("AIDASH_EGRESS_ALLOW_ALL");
	let operator_allows_all = operator_allows_all(set.as_deref());
	store
		.read_task(
			outside,
			auth.workspace_id,
			auth.task_id,
			move |state, now| {
				let mut scope = scope(auth);
				state.check_egress(&scope, auth.task_id, now)?;
				scope.allowed_hosts = state.allowed_hosts(auth, now)?;
				scope.operator_allows_all = operator_allows_all;
				Ok((auth, scope))
			},
		)
		.await
}

/// Only a reservation with the right upload manifest can be dispatched.
/// Several requests can have the same path. Never guess between two approvals.
#[async_trait]
impl ServiceDispatch for DurableScopes {
	async fn dispatch(
		&self,
		settings: &ScopeSettings,
		request: &ServiceRequest,
	) -> Result<DispatchPermit> {
		if !settings.permits_service(&request.service) {
			return Err(denied());
		}
		let (store, settings, request) = (self.store.clone(), settings.clone(), request.clone());
		database::provider_io::try_isolated_root(move |outside| {
			Box::pin(async move {
				let ws = settings.id.workspace_id;
				store
					.transact(outside, ws, move |state, now| {
						let task_id = task_of(state, settings.id)?;
						state.check_egress(&settings, task_id, now)?;
						let auth = RunAuthority {
							workspace_id: ws,
							task_id,
							run_id: settings.id.run_id,
							generation: settings.execution_generation,
						};
						let mut matches = state.task(task_id)?.operations.iter().filter(|op| {
							op.state == OperationState::Reserved
								&& op.dispatcher_run_id == auth.run_id
								&& op.key.connection_id.to_string() == request.service
								&& op.call().operation == request.method
								&& op.call().target == request.target()
								&& serde_json::from_value::<ServiceArguments>(
									op.arguments_json.clone(),
								)
								.is_ok_and(|args| args.request == request)
						});
						let id = matches.next().ok_or_else(denied)?.id;
						if matches.next().is_some() {
							return Err(denied());
						}
						state.dispatch_external(auth, id, CallEffect::Uncertain, now)
					})
					.await
			})
		})
		.await
		.map_err(|e| Error::Internal(e.to_string()))?
		.and_then(|decision| match decision {
			DispatchDecision::Send(permit) => Ok(*permit),
			DispatchDecision::ConsentRequired(_) => Err(denied()),
		})
	}
}

async fn gateway(store: Store) -> Result<(Arc<DurableScopes>, GatewaySettings)> {
	let agents = crate::acp::authority(store.clone()).await?;
	let tenant_groups = crate::registry::Runner::egress_tenant_groups(&store);
	let revocations = store.revocations.clone();
	let scopes = Arc::new(DurableScopes { store, tools: None });
	let settings = GatewaySettings {
		services: Some(scopes.clone()),
		agents,
		revocations,
		group: std::env::var("AIDASH_EGRESS_IP_GROUP").ok(),
		tenant_groups,
		..Default::default()
	};
	Ok((scopes, settings))
}

pub async fn serve(
	store: Store,
	listener: TcpListener,
	stopping: watch::Receiver<bool>,
) -> crate::Result<()> {
	let (scopes, settings) = gateway(store.clone()).await?;
	crate::registry::serve_gateway(store, listener, stopping, scopes, settings).await
}

/// WorkspaceTools consumes a transport receipt itself (including MCP protocol
/// validation). Its byte meter cannot settle the operation from HTTP status.
struct ToolScope {
	scopes: DurableScopes,
	token: SecretString,
}

#[async_trait]
impl ScopeAuthority for ToolScope {
	async fn authenticate(&self, credential: &str) -> Result<ScopeSettings> {
		if !aidash_application::egress::credentials_match(self.token.expose_secret(), credential) {
			return Err(denied());
		}
		self.scopes.resolve(credential).await
	}
	async fn current(&self, scope: &ScopeSettings) -> Result<ScopeSettings> {
		self.scopes
			.check_active(scope, self.token.expose_secret())
			.await
	}
	async fn admit_external(
		&self,
		scope: &ScopeSettings,
		service: &str,
		permit: DispatchPermit,
	) -> Result<ExternalAdmission> {
		self.current(scope).await?;
		self.scopes
			.admit_external(self.token.expose_secret(), service, permit)
			.await
	}
}

pub(crate) fn transport(
	store: &Store,
	tenant: TenantId,
	auth: RunAuthority,
	expected: aidash_domain::ExactCall,
	configuration: aidash_domain::tool::ToolConfig,
	origins: aidash_application::provider_access::KeylessAccess,
	clients: aidash_integrations::tools::ToolClients,
) -> Result<aidash_integrations::tools::WorkspaceTools> {
	let credential = issue(store, auth)?;
	let authority = Arc::new(ToolScope {
		scopes: DurableScopes {
			store: store.clone(),
			tools: Some(origins.clone()),
		},
		token: credential.clone(),
	});
	let tools = aidash_integrations::tools::HttpTools::new(tenant, origins, clients);
	Ok(aidash_integrations::tools::WorkspaceTools {
		tools,
		authority,
		credential,
		service: expected.connection_id.to_string(),
		expected,
		configuration,
	})
}
