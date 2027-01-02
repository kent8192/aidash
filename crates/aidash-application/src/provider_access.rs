//! Per-call provider access. Key Material never crosses Tenant metadata.
use crate::{Error, Result};
use aidash_domain::keyless::{Destination, PermittedOrigins};
use aidash_domain::plan_connections::{Disposition, Failure, Pin, Scope};
use aidash_domain::provider_credentials::Provider;
use aidash_domain::{ForbiddenReason, RunAuthority, TenantId, WorkspaceId};
use async_trait::async_trait;
use secrecy::SecretString;
use std::sync::Arc;
use uuid::Uuid;

#[derive(Debug, Clone)]
pub struct Context {
	/// Current policy evaluated immediately before this call; never an admitted snapshot.
	pub data_protection: aidash_domain::data_protection::DataProtection,
	/// The Tenant that owns the credential.
	pub tenant_id: TenantId,
	/// The Workspace the call works in; none for the Tenant Configurator, which
	/// works in no Workspace.
	pub workspace_id: Option<WorkspaceId>,
	pub run: Option<RunAuthority>,
	pub maintenance: Option<MaintenancePurpose>,
	/// The answer of the Tenant Configurator that the call is for.
	pub turn: Option<ConfiguratorTurn>,
	/// Admission pins an ID, not a Secret Manager version or a mutable binding.
	pub provider_credential_id: Option<Uuid>,
	/// Approved per-invocation model and bounds; populated by the inference adapter.
	pub inference: Option<Inference>,
}
impl Default for Context {
	/// A keyless probe has no spending authority. A real credential needs a Tenant
	/// and an admitted Run, a maintenance purpose or a Configurator's turn.
	fn default() -> Self {
		Self {
			data_protection: aidash_domain::data_protection::DataProtection {
				level: aidash_domain::data_protection::Level::ZeroDataRetention,
				..Default::default()
			},
			tenant_id: TenantId::new(Uuid::nil()),
			workspace_id: None,
			run: None,
			maintenance: None,
			turn: None,
			provider_credential_id: None,
			inference: None,
		}
	}
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConfiguratorTurn {
	pub session: Uuid,
	/// The message that the answer becomes.
	pub message: Uuid,
}
#[derive(Debug, Clone)]
pub struct Inference {
	pub provider_tools: Vec<aidash_domain::tool::provider_tools::PinnedTool>,
	pub model: String,
	pub operations: Vec<Operation>,
	pub max_output_tokens: Option<u32>,
	/// Requests the signed authority to send explicit `cache_control` breakpoints.
	pub cache_breakpoints: bool,
	/// Requests signed authority for `"ttl":"1h"` on explicit breakpoints (ADR 0267).
	pub extended_cache_ttl: bool,
	pub call: Option<Uuid>,
}
pub use aidash_capability::{Maintenance as MaintenancePurpose, Operation};
/// Where a model-provider call gets its bearer. There is no environment source:
/// model-provider keys come only from the Tenant's Provider Credentials (ADR 0006),
/// and plan usage only from the Personal Tenant Owner's grant (ADR 0285).
#[derive(Debug, Clone)]
pub enum Source {
	/// The configured endpoint is called without a key.
	Keyless,
	/// The Tenant's Provider Credential for this Provider Catalog entry.
	Tenant { provider: String },
	/// The ChatGPT Plan Connection pinned for a call of a Personal Tenant.
	Plan { provider: String },
}
impl Source {
	/// A configuration names at most one grant; validation rejects both.
	pub fn configured(
		provider_credential: &Option<String>,
		plan_connection: &Option<String>,
	) -> Self {
		match (provider_credential, plan_connection) {
			(_, Some(provider)) => Self::Plan {
				provider: provider.clone(),
			},
			(Some(provider), None) => Self::Tenant {
				provider: provider.clone(),
			},
			(None, None) => Self::Keyless,
		}
	}
}
#[derive(Debug)]
pub struct Access {
	pub endpoint: String,
	pub bearer: SecretString,
	/// How a Keyless endpoint may connect (ADR 0036); `None` for a Provider
	/// Catalog endpoint.
	pub keyless: Option<Destination>,
	/// `endpoint` is the Tenant Secret broker's, which adds the key to the call, and `bearer` is
	/// the token of that one call (ADR 0095).
	pub forwarded: bool,
}
impl Access {
	/// `bearer` is what the endpoint itself asks for.
	pub fn direct(endpoint: String, bearer: SecretString) -> Self {
		Self {
			endpoint,
			bearer,
			keyless: None,
			forwarded: false,
		}
	}

	/// The broker that keeps the key takes the call for the provider.
	pub fn forwarded(route: crate::workspace_secrets::SecretRoute) -> Self {
		Self {
			endpoint: route.base.into(),
			bearer: route.token,
			keyless: None,
			forwarded: true,
		}
	}
}
#[async_trait]
pub trait ProviderAccess: Send + Sync {
	/// Reload current Workspace policy before constructing a request.
	async fn data_protection(
		&self,
		_outside: &mut crate::OutsideTx,
		context: &Context,
	) -> Result<aidash_domain::data_protection::DataProtection> {
		Ok(context.data_protection)
	}

	/// Persist/reload the Run's sole provider container before signing any shell request.
	/// Adapters without a durable Run repository cannot enable shell.
	async fn provider_container(
		&self,
		_outside: &mut crate::OutsideTx,
		_context: &Context,
		_network_policy: &serde_json::Value,
	) -> Result<String> {
		Err(Error::Invalid("PROVIDER_CONTAINER_UNAVAILABLE".into()))
	}

	async fn resolve(
		&self,
		outside: &mut crate::OutsideTx,
		context: &Context,
		endpoint: &str,
		source: &Source,
	) -> Result<Access>;
	/// Whether `resolve` would find an active credential, without minting a
	/// Capability Token or reading Key Material. Callers use it to fail before
	/// they reserve allowances. There is no default: `resolve` does both.
	async fn check(
		&self,
		outside: &mut crate::OutsideTx,
		context: &Context,
		endpoint: &str,
		source: &Source,
	) -> Result<()>;
	/// Reports a rejected plan call so the Run's Plan Connection can be
	/// refreshed or marked ineligible. Returns `true` when a forced refresh
	/// produced a new token that the caller may retry with once.
	async fn plan_rejected(
		&self,
		_outside: &mut crate::OutsideTx,
		_context: &Context,
		_disposition: aidash_domain::plan_connections::Disposition,
	) -> Result<bool> {
		Ok(false)
	}
}
/// Access without a Secret Store: Keyless endpoints only, limited
/// to public addresses except the Deployment's permitted private origins.
#[derive(Debug, Clone, Default)]
pub struct KeylessAccess {
	/// Shared by every clone. Production code sets it once at startup; only
	/// test builds can add to it later (`permit_origin_of`).
	origins: Arc<std::sync::RwLock<PermittedOrigins>>,
	/// Explicit Deployment ownership declaration, separate from network access.
	/// Shared like `origins`; only test builds add to it later
	/// (`declare_hosted_origin_of`).
	hosted_origins: Arc<std::sync::RwLock<PermittedOrigins>>,
}
impl KeylessAccess {
	pub fn permitting(origins: PermittedOrigins) -> Self {
		Self {
			origins: Arc::new(std::sync::RwLock::new(origins)),
			hosted_origins: Arc::default(),
		}
	}
	pub fn with_deployment_hosted(mut self, origins: PermittedOrigins) -> Self {
		self.hosted_origins = Arc::new(std::sync::RwLock::new(origins));
		self
	}
	pub fn data_protection_destination(
		&self,
		endpoint: &str,
	) -> Result<aidash_domain::data_protection::Destination> {
		let origin = url::Url::parse(endpoint)
			.map_err(|_| Error::Invalid("invalid model endpoint URL".into()))?
			.origin()
			.ascii_serialization();
		let hosted = self
			.hosted_origins
			.read()
			.expect("Deployment-hosted origins lock")
			.permits(&origin);
		Ok(if hosted {
			aidash_domain::data_protection::Destination::DeploymentHosted
		} else {
			aidash_domain::data_protection::Destination::WorkspaceKeyless
		})
	}
	/// Permit the origin of `url` for this access and every clone of it, as an
	/// Deployment Administrator would permit a private model server. Test fixtures start after
	/// the runtime that holds this access, so they cannot be listed up front.
	#[cfg(any(test, feature = "test-support"))]
	pub fn permit_origin_of(&self, url: &str) -> Result<()> {
		let origin = url::Url::parse(url)
			.map_err(|_| Error::Invalid("invalid fixture URL".into()))?
			.origin()
			.ascii_serialization();
		let added = PermittedOrigins::parse([origin])?;
		let mut origins = self.origins.write().expect("Keyless origins lock");
		*origins = std::mem::take(&mut *origins).with(added);
		Ok(())
	}
	/// Declare the origin of `url` a model server the Deployment runs itself,
	/// for this access and every clone of it, as a Deployment Administrator
	/// would list it in `hosted_model_origins`.
	#[cfg(any(test, feature = "test-support"))]
	pub fn declare_hosted_origin_of(&self, url: &str) -> Result<()> {
		let origin = url::Url::parse(url)
			.map_err(|_| Error::Invalid("invalid fixture URL".into()))?
			.origin()
			.ascii_serialization();
		let added = PermittedOrigins::parse([origin])?;
		let mut hosted = self
			.hosted_origins
			.write()
			.expect("Deployment-hosted origins lock");
		*hosted = std::mem::take(&mut *hosted).with(added);
		Ok(())
	}
	/// How `endpoint` may connect under the Deployment's permitted origins.
	pub fn destination(&self, endpoint: &str) -> Result<Destination> {
		let origins = self.origins.read().expect("Keyless origins lock");
		Ok(aidash_domain::keyless::destination(endpoint, &origins)?)
	}

	/// The permitted origins, so that a test can configure a child process alike.
	#[cfg(any(test, feature = "test-support"))]
	pub fn permitted_origins(&self) -> Vec<String> {
		let origins = self.origins.read().expect("Keyless origins lock");
		origins.iter().map(str::to_owned).collect()
	}

	/// The Deployment-hosted origins, so that a test can configure a child process alike.
	#[cfg(any(test, feature = "test-support"))]
	pub fn hosted_origins(&self) -> Vec<String> {
		let hosted = self
			.hosted_origins
			.read()
			.expect("Deployment-hosted origins lock");
		hosted.iter().map(str::to_owned).collect()
	}
}
#[async_trait]
impl ProviderAccess for KeylessAccess {
	async fn resolve(
		&self,
		outside: &mut crate::OutsideTx,
		context: &Context,
		endpoint: &str,
		source: &Source,
	) -> Result<Access> {
		outside.require_disposed("KeylessAccess::resolve")?;
		outside.assert_current_task("KeylessAccess::resolve");
		match source {
			Source::Keyless => {}
			Source::Tenant { .. } => {
				return Err(Error::Invalid("Secret Store is not configured".into()));
			}
			Source::Plan { .. } => {
				return Err(Error::Plan(
					aidash_domain::plan_connections::Failure::NotConnected,
				));
			}
		}
		let destination = self.destination(endpoint)?;
		if destination == Destination::Forbidden {
			tracing::warn!(
				"Keyless endpoint refused: a non-public address outside the permitted private origins"
			);
			return Err(Error::ForbiddenBecause(ForbiddenReason::NotGranted));
		}
		context
			.data_protection
			.permits(self.data_protection_destination(endpoint)?)?;
		Ok(Access {
			keyless: Some(destination),
			..Access::direct(endpoint.into(), String::new().into())
		})
	}
	/// Keyless access holds no Key Material and mints no token, so checking it
	/// is resolving it.
	async fn check(
		&self,
		outside: &mut crate::OutsideTx,
		context: &Context,
		endpoint: &str,
		source: &Source,
	) -> Result<()> {
		self.resolve(outside, context, endpoint, source)
			.await
			.map(|_| ())
	}
}

/// Reads only one explicitly pinned version of Key Material.
#[async_trait]
pub trait KeyMaterialReader: Send + Sync {
	async fn read(
		&self,
		outside: &mut crate::OutsideTx,
		tenant_id: TenantId,
		resource: &str,
		version: &str,
	) -> Result<SecretString>;
	/// [`Self::read`] on a root of its own, for a caller that cannot have the
	/// token: a transport refreshes its secret route in a task it owns.
	async fn read_isolated(
		&self,
		tenant_id: TenantId,
		resource: &str,
		version: &str,
	) -> Result<SecretString>;
}

/// Worker-local minting port. It receives validated metadata, never Key Material.
#[async_trait]
pub trait TokenIssuer: Send + Sync {
	async fn mint(
		&self,
		outside: &mut crate::OutsideTx,
		context: &Context,
		credential: &aidash_domain::provider_credentials::ProviderCredential,
	) -> Result<Access>;
}
/// Calls reload current metadata for the admitted ID before each mint or pinned read.
/// Cloud mints through the Credential Broker; self-hosted PostgreSQL Stores read
/// the pin locally. Without either, credential access fails closed.
pub struct CredentialAccess {
	pub keyless: KeylessAccess,
	pub repository: Arc<dyn crate::provider_credentials::Repository>,
	pub reader: Option<Arc<dyn KeyMaterialReader>>,
	pub issuer: Option<Arc<dyn TokenIssuer>>,
}
impl CredentialAccess {
	/// Current metadata and pinned version of the credential a call may use.
	async fn active(
		&self,
		outside: &mut crate::OutsideTx,
		context: &Context,
		endpoint: &str,
		provider: &str,
	) -> Result<(
		aidash_domain::provider_credentials::ProviderCredential,
		String,
	)> {
		let provider = aidash_domain::provider_credentials::Provider::credential(provider)?;
		let users = [
			context.run.is_some(),
			context.maintenance.is_some(),
			context.turn.is_some(),
		];
		if context.tenant_id.get().is_nil()
			|| users.into_iter().filter(|is_one| *is_one).count() != 1
			|| endpoint != provider.base_url()
		{
			return Err(Error::Invalid(
				"Provider Credential requires a Tenant and one Run, maintenance purpose or \
				 Configurator's turn"
					.into(),
			));
		}
		// The Configurator works in no Workspace. Its session checks its administrator before
		// each call.
		if context.workspace_id.is_some() == context.turn.is_some() {
			return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
		}
		if let Some(authority) = context.run {
			if Some(authority.workspace_id) != context.workspace_id
				|| authority.generation.get() == 0
			{
				return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
			}
			outside
				.exclusive(async || self.repository.check_run(authority).await)
				.await?;
		}
		let id = if context.maintenance.is_some() {
			let bound = outside
				.exclusive(async || self.repository.bindings(context.tenant_id).await)
				.await?
				.into_iter()
				.find(|binding| {
					binding.tenant_id == context.tenant_id && binding.provider == provider
				})
				.and_then(|binding| binding.provider_credential_id)
				.ok_or_else(|| Error::Invalid("Provider Credential binding is missing".into()))?;
			if context
				.provider_credential_id
				.is_some_and(|pinned| pinned != bound)
			{
				return Err(Error::ForbiddenBecause(ForbiddenReason::AuthorityChanged));
			}
			bound
		} else {
			context.provider_credential_id.ok_or_else(|| {
				Error::Invalid("Provider Credential access has no resolved ID".into())
			})?
		};
		let row = outside
			.exclusive(async || self.repository.get(context.tenant_id, id).await)
			.await?;
		if row.tenant_id != context.tenant_id
			|| row.id != id
			|| row.provider != provider
			|| row.base_url != provider.base_url()
		{
			return Err(Error::Invalid(
				"Provider Credential does not match the admitted Tenant and provider".into(),
			));
		}
		// Reload the current pin on every call: rotation takes effect immediately;
		// a later binding change cannot alter the ID admitted for this Run.
		let version = row.require_active()?.to_owned();
		Ok((row, version))
	}
}
#[async_trait]
impl ProviderAccess for CredentialAccess {
	async fn resolve(
		&self,
		outside: &mut crate::OutsideTx,
		context: &Context,
		endpoint: &str,
		source: &Source,
	) -> Result<Access> {
		let Source::Tenant { provider } = source else {
			return self
				.keyless
				.resolve(outside, context, endpoint, source)
				.await;
		};
		let (row, version) = self.active(outside, context, endpoint, provider).await?;
		if let Some(issuer) = &self.issuer {
			return issuer.mint(outside, context, &row).await;
		}
		let reader = self
			.reader
			.as_ref()
			.ok_or_else(|| Error::Invalid("credential broker not configured".into()))?;
		let bearer = reader
			.read(outside, context.tenant_id, &row.secret_resource, &version)
			.await?;
		Ok(Access::direct(row.provider.base_url().into(), bearer))
	}
	async fn check(
		&self,
		outside: &mut crate::OutsideTx,
		context: &Context,
		endpoint: &str,
		source: &Source,
	) -> Result<()> {
		let Source::Tenant { provider } = source else {
			return self.keyless.check(outside, context, endpoint, source).await;
		};
		if self.issuer.is_none() && self.reader.is_none() {
			return Err(Error::Invalid("credential broker not configured".into()));
		}
		self.active(outside, context, endpoint, provider)
			.await
			.map(|_| ())
	}
}
/// The admitted ChatGPT connection of a Personal Tenant's Run, or of its
/// Configurator. This access has no Provider Credential or keyless fallback. The
/// Pin also binds the account across a reconnect, while the repository fences
/// takeovers on every call.
pub struct PlanAccess {
	pub service: Arc<crate::plan_connections::Service>,
	pub scope: Scope,
	pub pin: Pin,
	/// The Run that uses the plan; none for the Tenant Configurator.
	pub authority: Option<RunAuthority>,
}

impl PlanAccess {
	async fn admitted(&self, outside: &mut crate::OutsideTx, context: &Context) -> Result<()> {
		if context.tenant_id != self.scope.tenant_id()
			|| self.authority.map(|authority| authority.workspace_id) != context.workspace_id
		{
			return Err(Error::Plan(Failure::PersonalTenantOnly));
		}
		if context.run != self.authority
			|| context.maintenance.is_some()
			|| context.provider_credential_id.is_some()
		{
			return Err(Error::ForbiddenBecause(ForbiddenReason::AuthorityChanged));
		}
		context
			.data_protection
			.permits(aidash_domain::data_protection::Destination::PlanConnection)?;
		match self.authority {
			Some(authority) => {
				self.service
					.repository
					.check_run(outside, &self.scope, authority, &self.pin)
					.await
			}
			None => Ok(()),
		}
	}
	fn destination(endpoint: &str, source: &Source) -> Result<()> {
		if matches!(source,Source::Plan {provider} if provider == Provider::Chatgpt.id())
			&& endpoint == Provider::Chatgpt.base_url()
		{
			Ok(())
		} else {
			Err(Error::Plan(Failure::Misconfigured))
		}
	}
}

#[async_trait]
impl ProviderAccess for PlanAccess {
	async fn check(
		&self,
		outside: &mut crate::OutsideTx,
		context: &Context,
		endpoint: &str,
		source: &Source,
	) -> Result<()> {
		Self::destination(endpoint, source)?;
		self.admitted(outside, context).await?;
		self.service.usable(outside, &self.scope, &self.pin).await
	}
	async fn resolve(
		&self,
		outside: &mut crate::OutsideTx,
		context: &Context,
		endpoint: &str,
		source: &Source,
	) -> Result<Access> {
		Self::destination(endpoint, source)?;
		self.admitted(outside, context).await?;
		let bearer = self.service.bearer(outside, &self.scope, &self.pin).await?;
		// A refresh can outlive the lease that entered this call.
		self.admitted(outside, context).await?;
		Ok(Access::direct(endpoint.into(), bearer))
	}
	async fn plan_rejected(
		&self,
		outside: &mut crate::OutsideTx,
		context: &Context,
		disposition: Disposition,
	) -> Result<bool> {
		self.admitted(outside, context).await?;
		match disposition {
			Disposition::RefreshThenReconnect => {
				self.service
					.refresh_rejected(outside, &self.scope, &self.pin)
					.await
			}
			Disposition::MarkIneligible => self
				.service
				.mark_ineligible(outside, &self.scope, &self.pin)
				.await
				.map(|()| false),
			Disposition::Fail(_) | Disposition::Transient => Ok(false),
		}
	}
}

#[cfg(test)]
mod tests;
