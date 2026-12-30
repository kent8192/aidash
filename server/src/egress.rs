//! A signed Run identity never suffices on its own. Recheck the actual
//! lease, grant, membership and budget in the original Workspace.
use crate::{Store, database};
use aidash_application::{
	Error, OutsideTx, Result,
	coordination::WorkspaceState,
	egress::{EgressScopes, ExternalAdmission, ScopeAuthority, ScopeSettings},
	external_operations::DispatchDecision,
	ports::WorkspaceRepository,
};
use aidash_domain::{
	ForbiddenReason, RunAuthority, TaskId, TenantId,
	consent::CallEffect,
	egress::ScopeId,
	external_operations::{DispatchPermit, OperationState},
};
use aidash_integrations::egress::{
	GatewaySettings, ServiceArguments, ServiceDispatch, ServiceRequest,
};
use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use hmac::{Hmac, Mac};
use secrecy::{ExposeSecret, SecretString};
use sha2::Sha256;
use std::sync::Arc;
use tokio::{net::TcpListener, sync::watch};

#[path = "apps/execution/repositories/scope_egress.rs"]
mod scopes;
use scopes::DurableScopes;
#[cfg(test)]
mod tests;

fn denied() -> Error {
	Error::ForbiddenBecause(ForbiddenReason::AuthorityChanged)
}

fn mac(store: &Store, payload: &str) -> Result<Hmac<Sha256>> {
	let mut mac = Hmac::new_from_slice(store.identity.signing_key()?)
		.map_err(|_| Error::Internal("Run signing key".into()))?;
	mac.update(b"run.v1.");
	mac.update(payload.as_bytes());
	Ok(mac)
}

pub fn issue(store: &Store, auth: RunAuthority) -> Result<SecretString> {
	let payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&auth)?);
	let signature = URL_SAFE_NO_PAD.encode(mac(store, &payload)?.finalize().into_bytes());
	Ok(format!("run.v1.{payload}.{signature}").into())
}

fn verify(store: &Store, token: &str) -> Result<RunAuthority> {
	let (payload, signature) = token
		.strip_prefix("run.v1.")
		.filter(|s| s.len() <= 512)
		.and_then(|s| s.split_once('.'))
		.ok_or(Error::Unauthorized)?;
	mac(store, payload)?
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

pub(crate) fn scope(auth: RunAuthority) -> ScopeSettings {
	ScopeSettings {
		id: ScopeId {
			workspace_id: auth.workspace_id,
			run_id: auth.run_id,
		},
		execution_generation: auth.generation,
		services: None,
		allowed_hosts: Default::default(),
		budget: Default::default(),
		anomaly: Default::default(),
		operator_allows_all: false,
		tunnel_limits: Default::default(),
	}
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
	let auth = verify(store, credential)?;
	store
		.transact(outside, auth.workspace_id, move |state, now| {
			state.check_egress(&scope(auth), auth.task_id, now)?;
			Ok(auth)
		})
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
	let revocations = store.revocations.clone();
	let scopes = Arc::new(DurableScopes { store, tools: None });
	let settings = GatewaySettings {
		services: Some(scopes.clone()),
		agents: Some(agents),
		revocations,
		group: std::env::var("AIDASH_EGRESS_IP_GROUP").ok(),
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
