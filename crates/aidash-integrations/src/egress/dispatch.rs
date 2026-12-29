//! Bind a proxy request to one committed external operation, including the
//! bytes of a streaming upload. Neither a proxy token nor an HTTP header can
//! mint a DispatchPermit.
use super::*;
use aidash_domain::{RunAuthority, external_operations::DispatchPermit, ids::OperationId};
use serde::{Deserialize, Serialize};

/// What the proxy can verify before reading a body. The query and headers
/// themselves never enter the operation record.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceRequest {
	pub service: String,
	pub method: String,
	pub path: String,
	pub query_digest: Option<String>,
	pub headers_digest: String,
	pub content_length: Option<u64>,
}

impl ServiceRequest {
	pub fn new<B>(service: &str, path: &str, request: &Request<B>) -> Self {
		let headers = attachment::filtered(request.headers(), "");
		let mut names = headers.keys().collect::<Vec<_>>();
		names.sort_unstable_by(|left, right| left.as_str().cmp(right.as_str()));
		let mut digest = Sha256::new();
		for name in names {
			for value in headers.get_all(name) {
				for part in [name.as_str().as_bytes(), value.as_bytes()] {
					digest.update((part.len() as u64).to_be_bytes());
					digest.update(part);
				}
			}
		}
		Self {
			service: service.into(),
			method: request.method().to_string(),
			path: path.into(),
			query_digest: request
				.uri()
				.query()
				.map(|query| format!("{:x}", Sha256::digest(query))),
			headers_digest: format!("{:x}", digest.finalize()),
			content_length: headers
				.get("content-length")
				.and_then(|v| v.to_str().ok()?.parse().ok()),
		}
	}

	/// The operation target identifies the request inside this Connection.
	pub fn target(&self) -> String {
		match &self.query_digest {
			Some(digest) => format!("/{}?{digest}", self.path),
			None => format!("/{}", self.path),
		}
	}
}

/// A pre-authorized segment of at most BATCH_BYTES. HTTP framing need not
/// match segment boundaries. Verify a whole segment before releasing it.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UploadChunk {
	pub bytes: usize,
	pub sha256: String,
}

impl UploadChunk {
	pub fn of(bytes: &[u8]) -> Self {
		Self {
			bytes: bytes.len(),
			sha256: format!("{:x}", Sha256::digest(bytes)),
		}
	}
}

/// Canonical arguments of a proxy operation. The server obtains the manifest
/// from the reserved payload, never from a declaration by the sending Pod.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceArguments {
	pub request: ServiceRequest,
	pub upload: Vec<UploadChunk>,
}

#[async_trait::async_trait]
pub trait ServiceDispatch: Send + Sync {
	/// Match an existing reservation for this execution. Return the unique
	/// permit only after committing WorkspaceState::dispatch_external, with
	/// the HTTP method as operation and request.target() as target.
	async fn dispatch(
		&self,
		scope: &ScopeSettings,
		request: &ServiceRequest,
	) -> crate::Result<DispatchPermit>;
}

fn revoked() -> crate::Error {
	crate::Error::ForbiddenBecause(aidash_domain::ForbiddenReason::AuthorityChanged)
}

/// A fresh lookup may narrow policy, never upgrade the original credential.
pub(super) async fn live_scope(
	scopes: &dyn EgressScopes,
	original: &ScopeSettings,
	token: &str,
) -> crate::Result<ScopeSettings> {
	let current = scopes.check_active(original, token).await?;
	if current.id != original.id
		|| current.execution_generation != original.execution_generation
		|| current.execution_generation == aidash_domain::ExecutionGeneration::FIRST
	{
		return Err(revoked());
	}
	Ok(current)
}

pub(super) async fn check_service(
	scopes: &dyn EgressScopes,
	scope: &ScopeSettings,
	token: &str,
	service: &str,
	meter: &dyn Meter,
) -> crate::Result<()> {
	if !live_scope(scopes, scope, token)
		.await?
		.permits_service(service)
	{
		return Err(revoked());
	}
	meter.check_active().await
}

pub(super) async fn admit_service(
	scopes: &dyn EgressScopes,
	dispatch: &dyn ServiceDispatch,
	scope: &ScopeSettings,
	token: &str,
	request: &ServiceRequest,
) -> crate::Result<ExternalAdmission> {
	let current = live_scope(scopes, scope, token).await?;
	if !scope.permits_service(&request.service) || !current.permits_service(&request.service) {
		return Err(revoked());
	}
	let permit = dispatch.dispatch(&current, request).await?;
	let authority = permit.authority();
	if authority.workspace_id != scope.id.workspace_id
		|| authority.run_id != scope.id.run_id
		|| authority.generation != scope.execution_generation
		|| permit.call().operation != request.method
		|| permit.call().target != request.target()
	{
		return Err(revoked());
	}
	let dispatch = permit.dispatch();
	let admission = scopes
		.admit_external(token, &request.service, permit)
		.await?;
	if let ExternalAdmission::Admitted(call) = &admission
		&& call.permit.dispatch() != dispatch
	{
		return Err(revoked());
	}
	Ok(admission)
}

pub(super) fn authorize_upload(
	permit: DispatchPermit,
	request: &ServiceRequest,
	destination: &Url,
) -> Option<Vec<UploadChunk>> {
	if destination.host_str()? != permit.call().destination {
		return None;
	}
	let args: ServiceArguments = serde_json::from_value(permit.into_arguments()).ok()?;
	if &args.request != request {
		return None;
	}
	let size = args.upload.iter().try_fold(0u64, |total, chunk| {
		if !(1..=BATCH_BYTES as usize).contains(&chunk.bytes) {
			return None;
		}
		total.checked_add(chunk.bytes as u64)
	})?;
	if request.content_length.is_some_and(|length| length != size) {
		return None;
	}
	Some(args.upload)
}

/// The Workspace Connection of the authenticated ACP operation. The
/// gateway keeps the original generation for the lifetime of the stream.
pub struct ExternalAgentGatewayAdmission {
	pub authority: RunAuthority,
	pub destination: aidash_domain::keyless::Destination,
	pub expires_at: chrono::DateTime<chrono::Utc>,
	pub credential: Option<secrecy::SecretString>,
	pub attach: aidash_capability::workspace_secret::Attach,
	pub route: Option<aidash_application::workspace_secrets::SecretRoute>,
}

#[async_trait::async_trait]
pub trait ExternalAgentAuthority: Send + Sync {
	async fn admit_external_agent_gateway(
		&self,
		operation_id: OperationId,
		token: &str,
		method: &str,
		path: &str,
	) -> crate::Result<ExternalAgentGatewayAdmission>;
	async fn external_agent_gateway_active(
		&self,
		operation_id: OperationId,
		authority: &RunAuthority,
	) -> crate::Result<()>;
}
