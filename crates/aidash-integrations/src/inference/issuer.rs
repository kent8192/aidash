//! Credential Broker adapter. Signing key material stays with the
//! injected signer (KMS in Enterprise).
use crate::{Error, Result};
use aidash_application::{
	OutsideTx,
	provider_access::{Access, Context, Inference, TokenIssuer},
};
use aidash_capability::{
	Claims, DataProtectionRequirement, Maintenance, Operation, OutputLimit, ProviderTool,
	TOKEN_TTL_SECS, TokenSigner, TokenSubject,
};
use aidash_domain::{
	ForbiddenReason,
	data_protection::{Destination, Requirement},
	provider_credentials::{ProviderCredential, validate_model_id},
	tool::provider_tools,
};
use std::sync::Arc;
use uuid::Uuid;

/// Whose signing key an issuer holds. Each key speaks for its own calls alone, and the broker
/// refuses it for the other's.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Signs {
	/// The Worker's, for Runs and for maintenance.
	Workspaces,
	/// The server's, for the answers of the Tenant Configurator.
	Configurator,
}

pub struct CapabilityIssuer {
	signs: Signs,
	endpoint: String,
	issuer: String,
	audience: String,
	resource_prefix: String,
	signer: Arc<dyn TokenSigner>,
}

fn wrong_scope() -> Error {
	Error::ForbiddenBecause(ForbiddenReason::WrongScope)
}

impl CapabilityIssuer {
	/// The broker's audience is the environment that owns the BYOK secret prefix.
	pub fn new(
		endpoint: String,
		issuer: String,
		audience: String,
		byok_project: String,
		signer: Arc<dyn TokenSigner>,
	) -> Result<Self> {
		aidash_domain::configuration::validate_endpoint(&endpoint)?;
		let url = url::Url::parse(&endpoint)
			.map_err(|_| Error::Invalid("invalid Credential Broker URL".into()))?;
		let loopback = match url.host() {
			Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
			Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
			_ => false,
		};
		if (url.scheme() != "https" && !loopback)
			|| url.path() != "/api/v1"
			|| issuer.trim().is_empty()
			|| issuer.len() > 256
			|| audience.is_empty()
			|| audience.len() > 16
			|| !audience
				.bytes()
				.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
			|| byok_project.is_empty()
			|| !byok_project
				.bytes()
				.all(|b| b.is_ascii_alphanumeric() || b == b'-')
			|| signer.kid().trim().is_empty()
		{
			return Err(Error::Invalid(
				"invalid Credential Broker configuration".into(),
			));
		}
		Ok(Self {
			signs: Signs::Workspaces,
			endpoint,
			issuer,
			resource_prefix: format!("projects/{byok_project}/secrets/aidash-{audience}-cred-"),
			audience,
			signer,
		})
	}

	/// Of the server, which signs for the Tenant Configurator and for nothing else.
	pub fn for_configurator(self) -> Self {
		Self {
			signs: Signs::Configurator,
			..self
		}
	}

	fn claims(&self, context: &Context, credential: &ProviderCredential) -> Result<Claims> {
		let workspace_id = context.workspace_id.map(|id| id.get());
		let provider = credential.provider.require_credential()?;
		let resource = format!("{}{}", self.resource_prefix, credential.id);
		if workspace_id.is_some_and(|id| id.is_nil())
			|| context.tenant_id.get().is_nil()
			|| credential.tenant_id != context.tenant_id
			|| credential.id.is_nil()
			|| context
				.provider_credential_id
				.is_some_and(|id| id != credential.id)
			|| credential.base_url != provider.base_url()
			|| credential.secret_resource != resource
		{
			return Err(wrong_scope());
		}
		let version = credential
			.require_active()?
			.strip_prefix(&format!("{resource}/versions/"))
			.filter(|v| aidash_capability::connection::version_valid(v))
			.ok_or_else(wrong_scope)?;
		let scope = context.inference.as_ref().ok_or_else(wrong_scope)?;
		validate_model_id(&scope.model)?;
		let [operation] = scope.operations.as_slice() else {
			return Err(wrong_scope());
		};
		let is_pinned = context.provider_credential_id.is_some();
		let sub = match (self.signs, context.run, context.maintenance, context.turn) {
			(Signs::Workspaces, Some(_), None, None) if is_pinned => {
				TokenSubject::Run(super::run_subject(context)?)
			}
			(Signs::Configurator, None, None, Some(_)) if is_pinned => {
				if !matches!(operation, Operation::Chat | Operation::Discovery)
					|| scope.max_output_tokens.is_none()
					|| !scope.provider_tools.is_empty()
				{
					return Err(wrong_scope());
				}
				TokenSubject::Configurator(super::turn_subject(context)?)
			}
			(Signs::Workspaces, None, Some(maintenance), None) => {
				let permitted = match maintenance {
					Maintenance::ScriptTool => {
						matches!(operation, Operation::Chat | Operation::Discovery)
					}
					Maintenance::ReferenceIndexing
					| Maintenance::MemoryIndexing
					| Maintenance::MemoryRetrieval => *operation == Operation::Embeddings,
				};
				if !permitted
					|| scope.max_output_tokens.is_none()
					|| scope.cache_breakpoints
					|| !scope.provider_tools.is_empty()
				{
					return Err(wrong_scope());
				}
				TokenSubject::Maintenance {
					workspace_id: workspace_id.ok_or_else(wrong_scope)?,
					maintenance,
				}
			}
			_ => return Err(wrong_scope()),
		};
		let (output_limit, max_output_tokens) = limits(scope, *operation)?;
		let provider_tools = signed_tools(context, scope)?;
		let data_protection = match context.data_protection.permits(Destination::OpenRouter)? {
			Requirement::Zdr => DataProtectionRequirement::Zdr,
			Requirement::SafetyRetention => DataProtectionRequirement::SafetyRetention,
			Requirement::NoTraining => DataProtectionRequirement::NoTraining,
			Requirement::None => DataProtectionRequirement::None,
		};
		let iat = chrono::Utc::now().timestamp() as u64;
		Ok(Claims {
			provider_tools,
			data_protection,
			iss: self.issuer.clone(),
			aud: self.audience.clone(),
			iat,
			exp: iat + TOKEN_TTL_SECS,
			jti: Uuid::new_v4(),
			kid: self.signer.kid().into(),
			tenant_id: context.tenant_id,
			workspace_id,
			provider: provider.id().into(),
			credential: credential.id,
			version: version.into(),
			sub,
			ops: scope.operations.clone(),
			model: scope.model.clone(),
			output_limit,
			max_output_tokens,
			cache_breakpoints: scope.cache_breakpoints,
			extended_cache_ttl: scope.extended_cache_ttl,
		})
	}
}

fn limits(scope: &Inference, operation: Operation) -> Result<(Option<OutputLimit>, Option<u64>)> {
	if scope.max_output_tokens == Some(0)
		|| (operation != Operation::Chat
			&& (scope.cache_breakpoints || !scope.provider_tools.is_empty()))
		|| (scope.extended_cache_ttl
			&& (!scope.cache_breakpoints
				|| !aidash_domain::model::EXTENDED_CACHE_TTL_PREFIXES
					.iter()
					.any(|prefix| scope.model.starts_with(prefix))))
	{
		return Err(wrong_scope());
	}
	match (operation, scope.max_output_tokens) {
		(Operation::Chat, cap) => Ok((
			Some(cap.map_or(OutputLimit::ModelDefault, |n| OutputLimit::Capped(n.into()))),
			None,
		)),
		(Operation::Discovery, Some(1)) => Ok((None, Some(1))),
		(Operation::Embeddings, Some(n)) => Ok((None, Some(n.into()))),
		_ => Err(wrong_scope()),
	}
}

fn signed_tools(context: &Context, scope: &Inference) -> Result<Vec<ProviderTool>> {
	if scope.provider_tools.is_empty() {
		return Ok(vec![]);
	}
	context.data_protection.permits(Destination::ProviderTool)?;
	if scope.provider_tools.len() > 32 {
		return Err(wrong_scope());
	}
	// Validate the actual wire bindings, including the Run's shell container ID.
	let mut envelope = serde_json::json!({"model":scope.model});
	provider_tools::append(&mut envelope, &scope.provider_tools);
	super::validate_provider_tools_slice(&envelope, &scope.provider_tools)?;
	Ok(scope
		.provider_tools
		.iter()
		.map(|tool| ProviderTool {
			tool_type: tool.tool_type.clone(),
			parameters_digest: tool.digest(),
			max_tool_calls: tool.binding.max_tool_calls,
		})
		.collect())
}

#[async_trait::async_trait]
impl TokenIssuer for CapabilityIssuer {
	async fn mint(
		&self,
		outside: &mut OutsideTx,
		context: &Context,
		credential: &ProviderCredential,
	) -> Result<Access> {
		let claims = self.claims(context, credential)?;
		let bearer = outside
			.exclusive(async || aidash_capability::mint(&claims, self.signer.as_ref()).await)
			.await
			.map_err(|_| Error::Unavailable("Capability Token signing unavailable".into()))?;
		Ok(Access::direct(self.endpoint.clone(), bearer))
	}
}

#[cfg(test)]
mod tests;
