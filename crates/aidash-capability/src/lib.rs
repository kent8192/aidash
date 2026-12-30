//! Portable Capability Token contracts. Private production keys stay in KMS.
//!
//! A Tenant owns every credential, and its Workspaces share them (ADR 0289). A token therefore
//! names the Tenant whose credential it spends beside the Workspace that spends it.
use aidash_domain::ids::TenantId;
use ed25519_dalek::VerifyingKey;
use secrecy::SecretString;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use uuid::Uuid;

pub mod acp;
pub mod connection;
mod jws;
pub mod webhook;
pub mod workspace_secret;

pub const TOKEN_TTL_SECS: u64 = 60;
pub const TOKEN_TYPE: &str = "aidash-capability+jwt";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Operation {
	Chat,
	Discovery,
	Embeddings,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Maintenance {
	ReferenceIndexing,
	MemoryIndexing,
	MemoryRetrieval,
	/// One bounded question from a standalone Script tool.
	ScriptTool,
}

/// The execution that may issue one call. The broker must check this against
/// the active lease at dispatch. A takeover revokes the previous generation
/// even when a token has time left (ADR 0286).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunSubject {
	pub tenant_id: TenantId,
	pub workspace_id: Uuid,
	pub task_id: Uuid,
	pub run_id: Uuid,
	pub execution_generation: i64,
	pub call: Uuid,
}

impl RunSubject {
	/// Whether the claims around it name the same Tenant and Workspace.
	fn validate(&self, tenant_id: TenantId, workspace_id: Option<Uuid>) -> Result<(), Failure> {
		if self.tenant_id != tenant_id {
			return Err(Failure::Tenant);
		}
		if Some(self.workspace_id) != workspace_id {
			return Err(Failure::Workspace);
		}
		if self.task_id.is_nil()
			|| self.run_id.is_nil()
			|| self.execution_generation <= 0
			|| self.call.is_nil()
		{
			return Err(Failure::ClaimViolation);
		}
		Ok(())
	}
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum TokenSubject {
	Run(RunSubject),
	Maintenance {
		maintenance: Maintenance,
		workspace_id: Uuid,
	},
}

/// The signed data protection requirement, mirroring
/// `aidash_domain::data_protection::Requirement` on the wire.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DataProtectionRequirement {
	/// Strict zero data retention: Safety Retention endpoints never qualify.
	#[default]
	Zdr,
	/// Zero data retention or Safety Retention endpoints.
	SafetyRetention,
	NoTraining,
	None,
}
impl DataProtectionRequirement {
	pub fn is_default(&self) -> bool {
		*self == Self::Zdr
	}
}

/// Only the explicit string "model_default" authorizes a missing wire cap.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputLimit {
	Capped(u64),
	ModelDefault,
}

impl<'de> Deserialize<'de> for OutputLimit {
	fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
		// Derived enum decoding would also accept {"model_default":null}.
		#[derive(Deserialize)]
		#[serde(untagged, deny_unknown_fields)]
		enum Wire {
			Name(String),
			Bound { capped: u64 },
		}
		match Wire::deserialize(d)? {
			Wire::Name(name) if name == "model_default" => Ok(Self::ModelDefault),
			Wire::Bound { capped } => Ok(Self::Capped(capped)),
			_ => Err(serde::de::Error::custom("unknown output limit")),
		}
	}
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Claims {
	/// Exact provider-owned tools admitted for this inference; absent denies all.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub provider_tools: Vec<ProviderTool>,
	/// An omitted claim requires ZDR.
	#[serde(default, skip_serializing_if = "DataProtectionRequirement::is_default")]
	pub data_protection: DataProtectionRequirement,
	pub iss: String,
	pub aud: String,
	pub iat: u64,
	pub exp: u64,
	pub jti: Uuid,
	pub kid: String,
	pub tenant_id: TenantId,
	pub workspace_id: Uuid,
	pub provider: String,
	pub credential: Uuid,
	pub version: String,
	pub sub: TokenSubject,
	pub ops: Vec<Operation>,
	pub model: String,
	/// New generative scopes must explicitly sign either mode.
	#[serde(
		default,
		skip_serializing_if = "Option::is_none",
		deserialize_with = "present"
	)]
	pub output_limit: Option<OutputLimit>,
	/// Legacy finite Chat authority, or the operation-specific numeric claim
	/// for non-generative scopes. A discovery marker is never a body limit.
	#[serde(
		default,
		skip_serializing_if = "Option::is_none",
		deserialize_with = "present"
	)]
	pub max_output_tokens: Option<u64>,
	/// Authorizes `{"type":"ephemeral"}` prompt-cache breakpoints on message text
	/// parts (ADR 0019).
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub cache_breakpoints: bool,
	/// Authorizes `"ttl":"1h"` on explicit prompt-cache breakpoints (ADR 0267).
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub extended_cache_ttl: bool,
}

// Absence and explicit JSON null are different on a signed boundary.
fn present<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
	d: D,
) -> Result<Option<T>, D::Error> {
	T::deserialize(d).map(Some)
}

impl Claims {
	/// Resolve old finite grants without giving a legacy token any new authority.
	pub fn generative_limit(&self) -> Option<OutputLimit> {
		if !self.ops.contains(&Operation::Chat) {
			return None;
		}
		match (self.output_limit, self.max_output_tokens) {
			(Some(OutputLimit::ModelDefault), None) => Some(OutputLimit::ModelDefault),
			(Some(OutputLimit::Capped(n)), None) | (None, Some(n)) if n > 0 => {
				Some(OutputLimit::Capped(n))
			}
			_ => None,
		}
	}

	fn valid_output_authority(&self) -> bool {
		if self.ops.contains(&Operation::Chat) {
			return self.generative_limit().is_some();
		}
		self.output_limit.is_none() && self.max_output_tokens.is_some_and(|n| n > 0)
	}
}

/// Safe, stable broker-owned failure codes. No rejected input is retained.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Failure {
	#[error("invalid_signature")]
	InvalidSignature,
	#[error("unknown_kid")]
	UnknownKid,
	#[error("expired")]
	Expired,
	#[error("audience")]
	Audience,
	#[error("tenant")]
	Tenant,
	#[error("workspace")]
	Workspace,
	#[error("credential")]
	Credential,
	#[error("operation")]
	Operation,
	#[error("model")]
	Model,
	#[error("destination")]
	Destination,
	#[error("method")]
	Method,
	#[error("claim_violation")]
	ClaimViolation,
}

impl From<jws::Rejection> for Failure {
	fn from(rejection: jws::Rejection) -> Self {
		match rejection {
			jws::Rejection::UnknownKid => Self::UnknownKid,
			jws::Rejection::Malformed | jws::Rejection::InvalidSignature => Self::InvalidSignature,
		}
	}
}

/// Signing is an external port; it takes the exact JWS input, never a digest.
#[async_trait::async_trait]
pub trait TokenSigner: Send + Sync {
	fn kid(&self) -> &str;
	async fn sign(&self, input: &[u8]) -> Result<[u8; 64], SignError>;
}
#[derive(Debug, thiserror::Error)]
#[error("Capability Token signing unavailable")]
pub struct SignError;

pub async fn mint(claims: &Claims, signer: &dyn TokenSigner) -> Result<SecretString, SignError> {
	jws::mint(claims, TOKEN_TYPE, &claims.kid, signer).await
}

/// The 32 raw bytes of an Ed25519 public key in SubjectPublicKeyInfo PEM.
pub fn public_key_bytes(pem: &str) -> Result<[u8; 32], SignError> {
	use ed25519_dalek::pkcs8::DecodePublicKey;
	Ok(VerifyingKey::from_public_key_pem(pem)
		.map_err(|_| SignError)?
		.to_bytes())
}

/// SubjectPublicKeyInfo PEM for a receiver's persisted Ed25519 public key.
pub fn public_key_pem(bytes: &[u8; 32]) -> Result<String, SignError> {
	use ed25519_dalek::pkcs8::{EncodePublicKey, spki::der::pem::LineEnding};
	VerifyingKey::from_bytes(bytes)
		.map_err(|_| SignError)?
		.to_public_key_pem(LineEnding::LF)
		.map_err(|_| SignError)
}

/// The broker uses only injected public keys. Verification makes no network call.
#[derive(Clone, Default)]
pub struct PublicKeys(BTreeMap<String, VerifyingKey>);
impl PublicKeys {
	pub fn insert(&mut self, kid: String, key: VerifyingKey) {
		self.0.insert(kid, key);
	}
	pub fn from_pems(keys: BTreeMap<String, String>) -> Result<Self, SignError> {
		use ed25519_dalek::pkcs8::DecodePublicKey;
		let mut result = Self::default();
		for (kid, pem) in keys {
			result.insert(
				kid,
				VerifyingKey::from_public_key_pem(&pem).map_err(|_| SignError)?,
			);
		}
		if result.0.is_empty() {
			return Err(SignError);
		}
		Ok(result)
	}
	/// `now` is supplied by admission; expiry is never checked during a stream.
	pub fn verify(
		&self,
		token: &str,
		issuer: &str,
		audience: &str,
		now: u64,
	) -> Result<Claims, Failure> {
		let (kid, claims): (String, Claims) =
			jws::verify(token, TOKEN_TYPE, self).map_err(Failure::from)?;
		if claims.kid != kid {
			return Err(Failure::UnknownKid);
		}
		if claims.iss != issuer || claims.aud != audience {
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
		if claims.tenant_id.get().is_nil() {
			return Err(Failure::Tenant);
		}
		if claims.workspace_id.is_nil() {
			return Err(Failure::Workspace);
		}
		match &claims.sub {
			TokenSubject::Run(subject) => {
				subject.validate(claims.tenant_id, Some(claims.workspace_id))?;
			}
			TokenSubject::Maintenance { workspace_id, .. }
				if *workspace_id != claims.workspace_id =>
			{
				return Err(Failure::Workspace);
			}
			TokenSubject::Maintenance { .. } => {}
		}
		if claims.credential.is_nil() || !connection::version_valid(&claims.version) {
			return Err(Failure::Credential);
		}
		if claims.ops.is_empty()
			|| claims.ops.len() > 3
			|| claims
				.ops
				.iter()
				.enumerate()
				.any(|(i, op)| claims.ops[..i].contains(op))
		{
			return Err(Failure::Operation);
		}
		if matches!(
			claims.sub,
			TokenSubject::Maintenance {
				maintenance: Maintenance::ReferenceIndexing
					| Maintenance::MemoryIndexing
					| Maintenance::MemoryRetrieval,
				..
			}
		) && claims.ops.as_slice() != [Operation::Embeddings]
		{
			return Err(Failure::Operation);
		}
		if matches!(
			claims.sub,
			TokenSubject::Maintenance {
				maintenance: Maintenance::ScriptTool,
				..
			}
		) {
			// The Script SDK asks a bounded question. Its model lookups are
			// separate Discovery tokens, never extra operations on a Chat token.
			if !matches!(
				claims.ops.as_slice(),
				[Operation::Chat] | [Operation::Discovery]
			) {
				return Err(Failure::Operation);
			}
			let valid_scope = match claims.ops.as_slice() {
				[Operation::Chat] => {
					matches!(claims.generative_limit(), Some(OutputLimit::Capped(_)))
				}
				[Operation::Discovery] => claims.max_output_tokens == Some(1),
				_ => false,
			};
			if !valid_scope || claims.cache_breakpoints {
				return Err(Failure::ClaimViolation);
			}
		}
		if claims.model.split('/').any(|s| {
			s.is_empty()
				|| s == "." || s == ".."
				|| !s
					.bytes()
					.all(|c| c.is_ascii_alphanumeric() || b"-_.:".contains(&c))
		}) || claims.model.len() > 256
		{
			return Err(Failure::Model);
		}
		if !claims.provider_tools.is_empty() {
			let mut kinds = std::collections::BTreeSet::new();
			if claims.ops != [Operation::Chat]
				|| !matches!(claims.sub, TokenSubject::Run(_))
				|| claims.provider_tools.len() > 32
				|| claims.provider_tools.iter().any(|tool| {
					!kinds.insert(&tool.tool_type)
						|| tool.max_tool_calls == 0
						|| !tool.tool_type.starts_with("openrouter:")
						|| tool
							.parameters_digest
							.strip_prefix("sha256:")
							.is_none_or(|hash| {
								hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit())
							})
				}) {
				return Err(Failure::ClaimViolation);
			}
		}
		if !claims.valid_output_authority() {
			return Err(Failure::ClaimViolation);
		}
		if claims.extended_cache_ttl && !claims.cache_breakpoints {
			return Err(Failure::ClaimViolation);
		}
		Ok(claims)
	}
}

/// In-memory Ed25519 adapter for deterministic tests; never used by Cloud composition.
pub struct InMemorySigner {
	kid: String,
	key: ed25519_dalek::SigningKey,
}
impl InMemorySigner {
	pub fn new(kid: String, bytes: [u8; 32]) -> Self {
		Self {
			kid,
			key: ed25519_dalek::SigningKey::from_bytes(&bytes),
		}
	}
	pub fn public_key(&self) -> VerifyingKey {
		self.key.verifying_key()
	}
	/// The public key as a Deployment publishes it: SubjectPublicKeyInfo PEM.
	pub fn public_key_pem(&self) -> String {
		use ed25519_dalek::pkcs8::{EncodePublicKey, spki::der::pem::LineEnding};
		self.key
			.verifying_key()
			.to_public_key_pem(LineEnding::LF)
			.expect("an Ed25519 public key always encodes")
	}
}
#[async_trait::async_trait]
impl TokenSigner for InMemorySigner {
	fn kid(&self) -> &str {
		&self.kid
	}
	async fn sign(&self, input: &[u8]) -> Result<[u8; 64], SignError> {
		use ed25519_dalek::Signer;
		Ok(self.key.sign(input).to_bytes())
	}
}

#[cfg(test)]
mod tests;

/// The broker alone may read pinned Key Material. Errors never retain provider input.
#[async_trait::async_trait]
pub trait KeyMaterialSource: Send + Sync {
	async fn access(
		&self,
		tenant_id: TenantId,
		secret: &str,
		version: &str,
	) -> Result<SecretString, KeyMaterialError>;
}
#[derive(Clone, Copy, Debug, thiserror::Error)]
pub enum KeyMaterialError {
	#[error("Provider Credential unavailable")]
	Unavailable,
	#[error("Secret Store unavailable")]
	StoreUnavailable,
}

/// A redacting in-memory source for broker tests, never selected by the binary.
#[derive(Default)]
pub struct InMemoryKeyMaterialSource {
	values: std::sync::Mutex<BTreeMap<(TenantId, String, String), SecretString>>,
}
impl InMemoryKeyMaterialSource {
	pub fn insert(
		&self,
		tenant_id: TenantId,
		secret: String,
		version: String,
		value: SecretString,
	) {
		self.values
			.lock()
			.expect("Key Material lock")
			.insert((tenant_id, secret, version), value);
	}
}
#[async_trait::async_trait]
impl KeyMaterialSource for InMemoryKeyMaterialSource {
	async fn access(
		&self,
		tenant_id: TenantId,
		secret: &str,
		version: &str,
	) -> Result<SecretString, KeyMaterialError> {
		self.values
			.lock()
			.map_err(|_| KeyMaterialError::StoreUnavailable)?
			.get(&(tenant_id, secret.to_owned(), version.to_owned()))
			.cloned()
			.ok_or(KeyMaterialError::Unavailable)
	}
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderTool {
	pub tool_type: String,
	pub parameters_digest: String,
	pub max_tool_calls: u32,
}
