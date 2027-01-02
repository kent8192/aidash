//! Tenant secret Capability Tokens (ADR 0095): a kind of token of its own that
//! names one Tenant secret at one version and the only destination it may reach.
//! The broker never accepts one kind as the other.
use crate::{
	Failure, KeyMaterialError, PublicKeys, RunSubject, SignError, TOKEN_TTL_SECS, TokenSigner,
	TurnSubject, connection::version_valid, jws,
};
use aidash_domain::ids::TenantId;
use secrecy::SecretString;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;
use zeroize::Zeroizing;

pub mod sealed;

/// The broker alone may read a sealed Tenant secret version. The bytes are
/// opened with `sealed::open`; a caller never receives the value.
#[async_trait::async_trait]
pub trait SealedSecretSource: Send + Sync {
	async fn access(
		&self,
		tenant_id: TenantId,
		secret: &str,
		version: &str,
	) -> Result<Zeroizing<Vec<u8>>, KeyMaterialError>;
}

/// The JWS `typ` of a token that authorizes one call that carries a Tenant secret.
pub const SECRET_TOKEN_TYPE: &str = "aidash-secret-call+jwt";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Destination {
	/// `https://host[:port]`, lowercase, without a path.
	pub origin: String,
	/// Starts and ends with `/`; the broker forwards only paths under it.
	pub path_prefix: String,
}

/// How the broker attaches the value to the forwarded request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Attach {
	/// `Authorization: Bearer <value>`.
	Bearer,
	/// `Authorization: Basic base64(<username>:<value>)`.
	Basic { username: String },
	/// `<name>: <value>`; the name follows the External service header rules.
	Header { name: String },
}
impl Attach {
	pub fn header(&self) -> &str {
		match self {
			Self::Bearer | Self::Basic { .. } => "authorization",
			Self::Header { name } => name,
		}
	}
}

/// Who makes a call. A Run works in one Workspace, and requests from its private Scratch Space use
/// its execution generation like every other tool call. Anything outside a Run acts for the Tenant.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum SecretSubject {
	Run(RunSubject),
	/// An answer of the Tenant Configurator that spends the key of a model maker.
	Configurator(TurnSubject),
	/// An operation outside a Run, such as an OAuth exchange.
	Operation {
		operation: Uuid,
		tenant_id: TenantId,
	},
	/// A Workbench test call.
	Workbench {
		tenant_id: TenantId,
		call: Uuid,
	},
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SecretClaims {
	pub iss: String,
	pub aud: String,
	pub iat: u64,
	pub exp: u64,
	pub jti: Uuid,
	pub kid: String,
	/// The Tenant whose Registry holds the secret.
	pub tenant_id: TenantId,
	/// The Workspace that the call is for. A call for the Registry itself has none.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub workspace_id: Option<Uuid>,
	/// The Tenant secret id.
	pub secret_id: Uuid,
	/// The pinned Secret Store version.
	pub version: String,
	pub destination: Destination,
	pub methods: Vec<String>,
	pub attach: Attach,
	pub sub: SecretSubject,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub max_response_bytes: Option<u64>,
}
impl SecretClaims {
	/// The checks that need neither the signature nor the issuer, audience or
	/// clock. `PublicKeys::verify_secret` adds those, and an issuer may use this
	/// to refuse claims a broker would reject.
	pub fn validate(&self) -> Result<(), Failure> {
		if self.tenant_id.get().is_nil() {
			return Err(Failure::Tenant);
		}
		if self.workspace_id.is_some_and(|id| id.is_nil()) {
			return Err(Failure::Workspace);
		}
		if self.secret_id.is_nil() || !version_valid(&self.version) {
			return Err(Failure::ClaimViolation);
		}
		match &self.sub {
			SecretSubject::Run(subject) => subject.validate(self.tenant_id, self.workspace_id)?,
			SecretSubject::Configurator(subject) => {
				subject.validate(self.tenant_id, self.workspace_id)?;
			}
			SecretSubject::Operation { tenant_id, .. }
			| SecretSubject::Workbench { tenant_id, .. }
				if *tenant_id != self.tenant_id =>
			{
				return Err(Failure::Tenant);
			}
			SecretSubject::Operation { operation, .. } if operation.is_nil() => {
				return Err(Failure::ClaimViolation);
			}
			SecretSubject::Workbench { call, .. } if call.is_nil() => {
				return Err(Failure::ClaimViolation);
			}
			_ => {}
		}
		if self.destination.validated_origin().is_none() {
			return Err(Failure::Destination);
		}
		if !methods_valid(&self.methods) {
			return Err(Failure::Method);
		}
		match &self.attach {
			Attach::Bearer => {}
			Attach::Basic { username } => {
				if username.is_empty()
					|| username.len() > 256
					|| username.contains(':')
					|| username.chars().any(char::is_control)
				{
					return Err(Failure::ClaimViolation);
				}
			}
			Attach::Header { name } if !header_valid(name) => {
				return Err(Failure::ClaimViolation);
			}
			Attach::Header { .. } => {}
		}
		Ok(())
	}
}

pub async fn mint_secret(
	claims: &SecretClaims,
	signer: &dyn TokenSigner,
) -> Result<SecretString, SignError> {
	jws::mint(claims, SECRET_TOKEN_TYPE, &claims.kid, signer).await
}

impl PublicKeys {
	/// A Tenant secret token, with the same structural checks as `verify`.
	/// `issuers` maps each accepted `kid` to the one issuer that key may speak
	/// for: a kid absent from the map is unknown, and a claim that names another
	/// issuer is refused. `now` is supplied by admission; expiry is never checked
	/// during a stream.
	pub fn verify_secret(
		&self,
		token: &str,
		issuers: &BTreeMap<String, String>,
		audience: &str,
		now: u64,
	) -> Result<SecretClaims, Failure> {
		let (kid, claims): (String, SecretClaims) =
			jws::verify(token, SECRET_TOKEN_TYPE, self).map_err(Failure::from)?;
		if claims.kid != kid {
			return Err(Failure::UnknownKid);
		}
		let issuer = issuers.get(&kid).ok_or(Failure::UnknownKid)?;
		if claims.iss != *issuer || claims.aud != audience {
			return Err(Failure::Audience);
		}
		if now >= claims.exp {
			return Err(Failure::Expired);
		}
		if claims.iat > now
			|| claims.exp <= claims.iat
			|| claims.exp - claims.iat > TOKEN_TTL_SECS
			|| claims.jti.is_nil()
		{
			return Err(Failure::ClaimViolation);
		}
		claims.validate()?;
		Ok(claims)
	}
}

impl Destination {
	/// Credentials go only to the host of a canonical HTTPS origin.
	fn validated_origin(&self) -> Option<url::Url> {
		let origin = &self.origin;
		let authority = origin.strip_prefix("https://")?;
		if authority.is_empty()
			|| !origin.is_ascii()
			|| origin.bytes().any(|b| b.is_ascii_uppercase())
			|| authority.contains(['/', '?', '#', '@', '\\'])
			|| authority
				.bytes()
				.any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
			|| !path_prefix_valid(&self.path_prefix)
		{
			return None;
		}
		let url = url::Url::parse(origin).ok()?;
		(url.scheme() == "https"
			&& url.host_str().is_some_and(|host| !host.is_empty())
			&& url.username().is_empty()
			&& url.password().is_none()
			&& url.query().is_none()
			&& url.fragment().is_none()
			&& url.path() == "/")
			.then_some(url)
	}
}

fn path_prefix_valid(prefix: &str) -> bool {
	prefix.len() <= 2048
		&& prefix.starts_with('/')
		&& prefix.ends_with('/')
		&& !prefix.contains(['?', '#', '\\'])
		&& !prefix.bytes().any(|b| b.is_ascii_control())
		&& !prefix
			.split('/')
			.any(|segment| matches!(segment, "." | ".."))
}

fn methods_valid(methods: &[String]) -> bool {
	if methods.is_empty() {
		return false;
	}
	let mut seen = BTreeSet::new();
	methods.iter().all(|method| {
		!method.is_empty()
			&& method != "CONNECT"
			&& method != "TRACE"
			&& method
				.bytes()
				.all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'-')
			&& seen.insert(method.as_str())
	})
}

/// The same header-name rules as `ExternalService::validate`.
/// Whether the broker may attach a value in header `name`. The domain mirrors
/// this rule in `aidash_domain::workspace_secrets::header_valid`.
pub fn header_valid(name: &str) -> bool {
	let name = name.to_ascii_lowercase();
	!name.is_empty()
		&& name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
		&& !matches!(
			name.as_str(),
			"host"
				| "connection"
				| "transfer-encoding"
				| "content-length"
				| "cookie" | "proxy-authorization"
				| "upgrade" | "te"
				| "trailer" | "expect"
		) && !name.starts_with("sec-")
		&& !name.starts_with("x-forwarded-")
		&& !name.starts_with("x-aidash-")
}

#[cfg(test)]
mod tests;
