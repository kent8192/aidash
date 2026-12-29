//! Provider Credential lifecycle; all Key Material stays in write-only ports.
use crate::{Error, OutsideTx, Result, provider_authorization::Target};
use aidash_domain::provider_credentials::{
	Binding, KeyOrigin, Provider, ProviderCredential, State,
};
use aidash_domain::{WorkspaceId, workspace::Access};
use async_trait::async_trait;
use chrono::{Duration, Utc};
use hmac::{Hmac, Mac};
use secrecy::{ExposeSecret, SecretString};
use sha2::Sha256;
use std::sync::Arc;
use uuid::Uuid;

#[derive(Debug, Clone, serde::Serialize)]
pub struct Validation {
	pub warnings: Vec<String>,
}
#[async_trait]
pub trait KeyValidator: Send + Sync {
	async fn validate(&self, provider: Provider, key: &SecretString) -> Result<Validation>;
}
/// Public metadata sealed alongside a stored OAuth Client secret on Cloud.
#[derive(Clone, Debug)]
pub struct ClientBinding {
	/// Protected resource for an explicitly configured provider.
	pub configured_resource: Option<String>,
	pub issuer: String,
	pub client_id: String,
	pub redirect_uri: Option<String>,
}
/// Secret values, MCP OAuth tokens and registered client secrets. Deliberately
/// no access/read-payload operation, even for the fake adapter.
#[async_trait]
pub trait Store: Send + Sync {
	fn resource(&self, id: Uuid) -> String;
	async fn create(
		&self,
		outside: &mut crate::OutsideTx,
		workspace_id: WorkspaceId,
		id: Uuid,
	) -> Result<()>;
	async fn add_version(
		&self,
		outside: &mut crate::OutsideTx,
		workspace_id: WorkspaceId,
		resource: &str,
		key: &SecretString,
	) -> Result<String>;
	/// Every operation names the Workspace whose Key Material it touches, so a
	/// store inside the database works in that Workspace's scope.
	async fn versions(
		&self,
		outside: &mut crate::OutsideTx,
		workspace_id: WorkspaceId,
		resource: &str,
	) -> Result<Vec<String>>;
	async fn disable(
		&self,
		outside: &mut crate::OutsideTx,
		workspace_id: WorkspaceId,
		version: &str,
	) -> Result<()>;
	async fn destroy(
		&self,
		outside: &mut crate::OutsideTx,
		workspace_id: WorkspaceId,
		version: &str,
	) -> Result<()>;
	/// Ends a resource for good, with every version it still holds. A resource
	/// lives once: a later create or write of the same name is refused, so a
	/// writer that lost its claim on the owning record cannot bring the secret
	/// back. A record that starts a new life takes a new name. An adapter of a
	/// remote Store only deletes; the server wraps it to keep the names.
	async fn delete(
		&self,
		outside: &mut crate::OutsideTx,
		workspace_id: WorkspaceId,
		resource: &str,
	) -> Result<()>;
	/// Deletes again what reached a deleted name after its deletion, because it
	/// was sent before. Returns how many names could not be cleaned. A Store that
	/// refuses such a write itself has nothing to do.
	async fn sweep_retired(
		&self,
		_outside: &mut OutsideTx,
		_workspace_id: WorkspaceId,
	) -> Result<usize> {
		Ok(0)
	}
	/// Ends a resource whose versions the caller has destroyed one by one. It
	/// is refused with a conflict while the resource holds a version: a newer
	/// owner of the same record wrote it, so the caller's claim has expired. A
	/// Store inside the database decides this and deletes atomically. The
	/// default checks first and suits a Store whose callers hold a lock over
	/// the whole cleanup.
	async fn delete_emptied(
		&self,
		outside: &mut crate::OutsideTx,
		workspace_id: WorkspaceId,
		resource: &str,
	) -> Result<()> {
		if !self
			.versions(outside, workspace_id, resource)
			.await?
			.is_empty()
		{
			return Err(not_empty());
		}
		self.delete(outside, workspace_id, resource).await
	}
	/// Whether this Store implements OAuth Client secret storage.
	fn supports_oauth_client_secrets(&self) -> bool {
		false
	}
	/// The resource holding one registered OAuth Client secret.
	fn oauth_client_resource(&self, id: Uuid) -> String {
		format!("aidash-store/oauth-clients/{id}")
	}
	/// Self-hosted OAuth Client versions contain plain client_secret bytes.
	/// Cloud writes use add_client_version to seal the issuer/client binding.
	/// Stores that have not implemented this namespace refuse it.
	/// Implementations must preserve an existing resource and version counter
	/// when a replacement or interrupted write retries this operation.
	async fn create_oauth_client(
		&self,
		_outside: &mut crate::OutsideTx,
		_workspace_id: WorkspaceId,
		_id: Uuid,
	) -> Result<()> {
		Err(Error::OAuthClientSecretsUnavailable)
	}
	/// A Workspace's MCP OAuth token journal, in its own Store namespace.
	fn connection_resource(&self, id: Uuid) -> String {
		format!("aidash-store/oauth-connections/{id}")
	}
	async fn create_connection(
		&self,
		_outside: &mut crate::OutsideTx,
		_workspace_id: WorkspaceId,
		_id: Uuid,
	) -> Result<()> {
		Err(Error::ConnectionStoreUnavailable)
	}
	/// Self-hosted stores preserve their existing bytes; Cloud seals the binding.
	async fn add_client_version(
		&self,
		outside: &mut crate::OutsideTx,
		workspace_id: WorkspaceId,
		resource: &str,
		_binding: ClientBinding,
		secret: &SecretString,
	) -> Result<String> {
		self.add_version(outside, workspace_id, resource, secret)
			.await
	}

	/// Plan Tokens share the Store under their own namespace (ADR 0008).
	fn plan_resource(&self, id: Uuid) -> String {
		format!("aidash-store/plan-connections/{id}")
	}
	/// Creates one Plan Connection's resource. A Store that cannot hold Plan
	/// Tokens, such as Cloud's Secret Manager until #248, refuses.
	async fn create_plan(
		&self,
		_outside: &mut crate::OutsideTx,
		_workspace_id: WorkspaceId,
		_id: Uuid,
	) -> Result<()> {
		Err(Error::Invalid(
			"this Secret Store does not hold Plan Tokens".into(),
		))
	}
	/// The resource holding one Workspace Secret's values, under its own
	/// namespace (ADR 0051).
	fn secret_resource(&self, id: Uuid) -> String {
		format!("aidash-store/workspace-secrets/{id}")
	}
	/// Whether one Workspace Secret version seals the value together with the
	/// hosts it may be sent to (ADR 0096). A Store that does needs the value
	/// again to change them; a Store that does not keeps hosts in PostgreSQL.
	fn seals_secret_hosts(&self) -> bool {
		false
	}
	/// Creates one Workspace Secret's resource. A Store that cannot hold Workspace
	/// Secrets refuses.
	async fn create_secret(
		&self,
		_outside: &mut crate::OutsideTx,
		_workspace_id: WorkspaceId,
		_id: Uuid,
	) -> Result<()> {
		Err(Error::Invalid(
			"this Secret Store does not hold Workspace Secrets".into(),
		))
	}
	/// Writes one Workspace Secret version. A Store that seals hosts with the
	/// value uses them; a Store that does not ignores them and calls
	/// [`Store::add_version`].
	async fn add_secret_version(
		&self,
		outside: &mut crate::OutsideTx,
		workspace_id: WorkspaceId,
		resource: &str,
		_hosts: &[String],
		value: &SecretString,
	) -> Result<String> {
		self.add_version(outside, workspace_id, resource, value)
			.await
	}
}
/// PostgreSQL credential store wire contract shared with encryption adapters.
/// The adapter uses HKDF-SHA256 with this salt and seals with AES-256-GCM.
pub const HKDF_SALT: &[u8] = b"aidash-provider-credential-store/v1";
pub const KEY_CHECK: &[u8] = b"aidash-provider-credential-store/key-check/v1";
pub const ENCRYPTION_INFO: &[u8] = b"encryption/aes-256-gcm";
pub const KEY_ID_INFO: &[u8] = b"key-identifier";

fn encode(label: &[u8], fields: &[&[u8]]) -> Vec<u8> {
	let mut aad = label.to_vec();
	for field in fields {
		aad.extend_from_slice(&(field.len() as u64).to_be_bytes());
		aad.extend_from_slice(field);
	}
	aad
}
pub fn version_aad(workspace_id: WorkspaceId, resource: &str, version: i64) -> Vec<u8> {
	encode(
		HKDF_SALT,
		&[
			workspace_id.to_string().as_bytes(),
			resource.as_bytes(),
			&version.to_be_bytes(),
		],
	)
}
pub fn check_aad(id: &str) -> Vec<u8> {
	encode(KEY_CHECK, &[id.as_bytes()])
}
/// Global credential_store_keys metadata. Neither the master key nor a
/// decrypted credential crosses this port.
#[derive(Clone)]
pub struct KeyCheck {
	pub key_id: String,
	pub check_nonce: [u8; 12],
	pub check_ciphertext: Vec<u8>,
	pub created_at: chrono::DateTime<Utc>,
}

#[async_trait]
pub trait KeyCheckRepository: Send + Sync {
	/// Insert only if absent. Return the durable row, including when a
	/// concurrent registration won. Never replace a failed check.
	async fn register_or_load(
		&self,
		outside: &mut OutsideTx,
		candidate: KeyCheck,
	) -> Result<KeyCheck>;
	/// Inspect every registered key at startup or during key rotation.
	async fn registered(&self, outside: &mut OutsideTx) -> Result<Vec<KeyCheck>>;
}

/// The encryption adapter authenticates the stored ciphertext with the
/// configured key and verifies its plaintext equals KEY_CHECK.
pub async fn register_key(
	outside: &mut OutsideTx,
	repository: &dyn KeyCheckRepository,
	candidate: KeyCheck,
	verify: impl FnOnce(&[u8; 12], &[u8], &[u8]) -> Result<()>,
) -> Result<()> {
	let key_id = candidate.key_id.clone();
	if key_id.is_empty() || candidate.check_ciphertext.is_empty() {
		return Err(Error::Invalid("invalid credential store key check".into()));
	}
	let stored = repository.register_or_load(outside, candidate).await?;
	if stored.key_id != key_id || stored.check_ciphertext.is_empty() {
		return Err(Error::Invalid("credential store key check mismatch".into()));
	}
	verify(
		&stored.check_nonce,
		&stored.check_ciphertext,
		&check_aad(&key_id),
	)
}

/// A write named a resource that was deleted. The writer decided on it before
/// the deletion; the record that owned the resource has ended or moved on.
pub fn retired() -> Error {
	Error::Conflict("the stored secret was deleted".into())
}
/// A cleanup found a version it did not destroy, which a newer owner wrote.
pub fn not_empty() -> Error {
	Error::Conflict("the stored secret was replaced while it was being deleted".into())
}
/// Settles every listed version beside `pinned`, the one its record names. The
/// caller listed the Store first and then confirmed the pin under the record's
/// claim: only an earlier holder or the caller wrote a listed version, and
/// neither can pin it any more, so this stays right when the claim expires and
/// a newer owner commits meanwhile. A version numbered after the pin was written for a change that
/// never committed: its value was refused and is destroyed. An earlier one was
/// replaced and is disabled. `refused` names the version of a write that has
/// just failed; it goes first and is destroyed whatever is pinned by now.
pub(crate) async fn settle_versions(
	outside: &mut crate::OutsideTx,
	store: &dyn Store,
	workspace_id: WorkspaceId,
	mut versions: Vec<String>,
	pinned: &str,
	refused: Option<&str>,
) -> Result<()> {
	let number = |version: &str| {
		version
			.rsplit_once("/versions/")
			.and_then(|(_, number)| number.parse::<u64>().ok())
	};
	versions.sort_by_key(|version| refused != Some(version.as_str()));
	for version in versions {
		if version == pinned {
			continue;
		}
		if refused == Some(version.as_str())
			|| number(&version)
				.zip(number(pinned))
				.is_some_and(|(version, pinned)| version > pinned)
		{
			store.destroy(outside, workspace_id, &version).await?;
		} else {
			store.disable(outside, workspace_id, &version).await?;
		}
	}
	Ok(())
}
/// Durable per-Workspace fencing token for Provider Credential mutations and
/// reconciliation so no DB transaction or advisory lock ever spans validator
/// or Secret Store I/O (ADR 0234).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Claim {
	pub owner_token: Uuid,
	pub generation: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaimOutcome {
	Acquired(Claim),
	Busy,
}

#[async_trait]
pub trait Repository: Send + Sync {
	/// Require a current execution generation and current Workspace access
	/// before redeeming any admitted pin, including on a retry.
	async fn check_run(&self, authority: aidash_domain::RunAuthority) -> Result<()>;

	async fn get(&self, workspace_id: WorkspaceId, id: Uuid) -> Result<ProviderCredential>;
	async fn list(
		&self,
		workspace_id: WorkspaceId,
		offset: usize,
		limit: usize,
	) -> Result<Vec<ProviderCredential>>;
	async fn count(&self, workspace_id: WorkspaceId) -> Result<usize>;
	async fn bindings(&self, workspace_id: WorkspaceId) -> Result<Vec<Binding>>;
	async fn acquire_claim(
		&self,
		workspace_id: WorkspaceId,
		lease_seconds: i64,
	) -> Result<ClaimOutcome>;
	async fn release_claim(&self, workspace_id: WorkspaceId, claim: Claim) -> Result<()>;
	async fn get_fenced(
		&self,
		workspace_id: WorkspaceId,
		claim: Claim,
		id: Uuid,
	) -> Result<ProviderCredential>;
	async fn bindings_fenced(
		&self,
		workspace_id: WorkspaceId,
		claim: Claim,
	) -> Result<Vec<Binding>>;
	async fn insert_fenced(
		&self,
		workspace_id: WorkspaceId,
		claim: Claim,
		max_per_workspace: usize,
		value: &ProviderCredential,
	) -> Result<()>;
	async fn save_fenced(
		&self,
		workspace_id: WorkspaceId,
		claim: Claim,
		expected_revision: i64,
		value: &ProviderCredential,
		event: &str,
		actor: &str,
	) -> Result<()>;
	async fn bind_fenced(
		&self,
		workspace_id: WorkspaceId,
		claim: Claim,
		expected_revision: i64,
		value: &Binding,
		actor: &str,
	) -> Result<()>;
	/// A bounded UUID keyset page of live metadata and deleted tombstones whose
	/// private version pin still marks unfinished cleanup. PostgreSQL is the
	/// cleanup inventory; Secret Manager secrets are never listed.
	async fn reconciliation_candidates(
		&self,
		workspace_id: WorkspaceId,
		after: Option<Uuid>,
		limit: usize,
	) -> Result<Vec<ProviderCredential>>;
}

const CLAIM_LEASE_SECONDS: i64 = 60;
const CLAIM_WAIT_ATTEMPTS: usize = 200;
const CLAIM_WAIT_MS: u64 = 25;
/// Provider Credentials purged per repository transaction.
const PURGE_PAGE_SIZE: usize = 50;
pub struct Service {
	pub repository: Arc<dyn Repository>,
	pub store: Arc<dyn Store>,
	pub validator: Arc<dyn KeyValidator>,
	/// Provider Authorization code exchange; the only production source of Key Material.
	pub exchange: Arc<dyn crate::provider_authorization::Exchange>,
	pub fingerprint_key: SecretString,
	pub max_per_workspace: usize,
	/// Whether Key Material may also come from a person or Host Access rather
	/// than Provider Authorization. Only a Self-hosted Deployment, whose host
	/// already reads the Secret Store, sets it (ADR 0006, amended by #877).
	pub supplied_keys: bool,
}
#[derive(Debug, serde::Serialize, schemars::JsonSchema)]
#[schemars(rename = "ProviderCredentialMetadata")]
pub struct Metadata {
	pub id: Uuid,
	pub workspace_id: WorkspaceId,
	pub provider: Provider,
	pub base_url: String,
	pub fingerprint: String,
	pub last4: String,
	pub key_origin: KeyOrigin,
	/// The provider's owner-only settings page for the issued key. Revocation
	/// destroys only Aidash's copy, so users delete the key there.
	pub key_settings_url: Option<String>,
	pub state: State,
	pub created_at: chrono::DateTime<Utc>,
	pub rotated_at: Option<chrono::DateTime<Utc>>,
	pub revoked_at: Option<chrono::DateTime<Utc>>,
	pub revision: i64,
}
impl From<ProviderCredential> for Metadata {
	fn from(v: ProviderCredential) -> Self {
		Self {
			id: v.id,
			workspace_id: v.workspace_id,
			provider: v.provider,
			base_url: v.base_url,
			fingerprint: v.fingerprint,
			last4: v.last4,
			key_origin: v.key_origin,
			key_settings_url: v
				.key_digest
				.as_deref()
				.and_then(|digest| v.provider.key_settings_url(digest)),
			state: v.state,
			created_at: v.created_at,
			rotated_at: v.rotated_at,
			revoked_at: v.revoked_at,
			revision: v.revision,
		}
	}
}
#[derive(Debug, serde::Serialize, schemars::JsonSchema)]
#[schemars(rename = "ValidatedProviderCredential")]
pub struct Validated {
	pub provider_credential: Metadata,
	pub warnings: Vec<String>,
	/// After a rotation, the owner-only settings page of the key it replaced.
	/// Rotation disables only Aidash's copy; a provider-issued key stays live
	/// until the user deletes it there, and this is the last place its link
	/// appears once the new digest is recorded.
	pub previous_key_settings_url: Option<String>,
}
/// The rotation warning about Aidash's own Store cleanup; the reconciler
/// retries it, and it says nothing about the provider's key.
const ROTATION_CLEANUP_PENDING: &str =
	"Provider Credential rotation committed; previous version cleanup is pending";
impl Validated {
	/// Warnings the provider's validation reported about the key itself, such
	/// as a missing spending limit.
	pub fn key_warnings(&self) -> impl Iterator<Item = &str> {
		self.warnings
			.iter()
			.map(String::as_str)
			.filter(|warning| *warning != ROTATION_CLEANUP_PENDING)
	}
}
/// A Provider Authorization that ended without storing a key. Once the
/// exchange succeeds the provider has already issued a live key, so a later
/// failure carries that key's owner-only settings page: the user's only way to
/// delete it.
#[derive(Debug)]
pub struct AuthorizationFailure<E = Error> {
	pub error: E,
	pub key_settings_url: Option<String>,
}
impl<E> From<E> for AuthorizationFailure<E> {
	fn from(error: E) -> Self {
		Self {
			error,
			key_settings_url: None,
		}
	}
}
/// Each supervised pass advances even when one candidate's external cleanup fails.
#[derive(Debug)]
pub struct Reconciliation {
	pub cleaned: usize,
	pub failed: usize,
	pub next: Option<Uuid>,
}
pub const RECONCILIATION_BATCH_SIZE: usize = 25;

impl Service {
	async fn credential(
		&self,
		workspace_id: WorkspaceId,
		id: Uuid,
		claim: Option<Claim>,
	) -> Result<ProviderCredential> {
		let row = match claim {
			Some(claim) => self.repository.get_fenced(workspace_id, claim, id).await?,
			None => self.repository.get(workspace_id, id).await?,
		};
		if row.workspace_id != workspace_id || row.id != id {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
		Ok(row)
	}
	async fn with_claim<T>(
		&self,
		workspace_id: WorkspaceId,
		work: impl AsyncFnOnce(Claim) -> Result<T>,
	) -> Result<T> {
		let mut acquired = None;
		for _ in 0..CLAIM_WAIT_ATTEMPTS {
			match self
				.repository
				.acquire_claim(workspace_id, CLAIM_LEASE_SECONDS)
				.await?
			{
				ClaimOutcome::Acquired(claim) => {
					acquired = Some(claim);
					break;
				}
				ClaimOutcome::Busy => {
					tokio::time::sleep(std::time::Duration::from_millis(CLAIM_WAIT_MS)).await;
				}
			}
		}
		let claim = acquired.ok_or_else(|| {
			Error::Conflict("Provider Credential update is already in progress".into())
		})?;
		let result = work(claim).await;
		if let Err(error) = self.repository.release_claim(workspace_id, claim).await {
			tracing::warn!(%error, "Provider Credential claim could not be released");
		}
		result
	}
	fn validate_key(key: &SecretString) -> Result<()> {
		if !(8..=4096).contains(&key.expose_secret().len())
			|| !key.expose_secret().bytes().all(|b| b.is_ascii_graphic())
		{
			return Err(Error::Invalid(
				"invalid Provider Credential Key Material".into(),
			));
		}
		Ok(())
	}
	fn fingerprint(&self, workspace_id: WorkspaceId, key: &SecretString) -> (String, String) {
		// Derive independent Workspace keys; identical Key Material has different fingerprints.
		let mut workspace_key =
			Hmac::<Sha256>::new_from_slice(self.fingerprint_key.expose_secret().as_bytes())
				.expect("HMAC accepts arbitrary keys");
		workspace_key.update(b"aidash-provider-credential-fingerprint-v1\0");
		workspace_key.update(workspace_id.get().as_bytes());
		let workspace_key = workspace_key.finalize().into_bytes();
		let mut digest =
			Hmac::<Sha256>::new_from_slice(&workspace_key).expect("HMAC accepts derived key");
		digest.update(key.expose_secret().as_bytes());
		let bytes = digest.finalize().into_bytes();
		let fingerprint = bytes[..8].iter().map(|b| format!("{b:02x}")).collect();
		let last4 = key
			.expose_secret()
			.chars()
			.rev()
			.take(4)
			.collect::<Vec<_>>()
			.into_iter()
			.rev()
			.collect();
		(fingerprint, last4)
	}
	/// Completes one Provider Authorization: exchanges the code for Key Material
	/// and writes it as a new Provider Credential or, on reconnect, as a new
	/// version. A rejected code or verifier stores nothing; a failure after the
	/// exchange reports the issued key's settings page, and a reconnect reports
	/// the settings page of the key it replaced.
	#[allow(clippy::too_many_arguments)] // The outside-transaction capability joins the exchange inputs.
	pub async fn authorize(
		&self,
		outside: &mut crate::OutsideTx,
		workspace_id: WorkspaceId,
		provider: Provider,
		target: Target,
		code: &str,
		verifier: &SecretString,
		by: Access,
	) -> std::result::Result<Validated, AuthorizationFailure> {
		by.require_owner(workspace_id).map_err(Error::from)?;
		let actor = &by.identity_id().to_string();
		Provider::credential(provider.id()).map_err(Error::from)?;
		self.check_authorization(workspace_id, provider, target)
			.await?;
		let key = self.exchange.exchange(provider, code, verifier).await?;
		let digest = crate::provider_authorization::key_digest(&key);
		let key_settings_url = provider.key_settings_url(&digest);
		let written = match target {
			Target::Connect { id } => {
				self.write_new(
					outside,
					workspace_id,
					id,
					provider,
					key,
					Some(digest),
					KeyOrigin::Authorization,
					actor,
				)
				.await
			}
			Target::Reconnect {
				id,
				expected_revision,
			} => {
				self.write_rotation(
					outside,
					workspace_id,
					id,
					expected_revision,
					key,
					Some(digest),
					KeyOrigin::Authorization,
					actor,
				)
				.await
			}
		};
		written.map_err(|error| AuthorizationFailure {
			error,
			key_settings_url,
		})
	}
	/// Checks what the write will check before the provider issues a key, so a
	/// predictable refusal does not leave an unused key behind.
	async fn check_authorization(
		&self,
		workspace_id: WorkspaceId,
		provider: Provider,
		target: Target,
	) -> Result<()> {
		match target {
			Target::Connect { .. } => {
				if self.repository.count(workspace_id).await? >= self.max_per_workspace {
					return Err(Error::Conflict("Provider Credential quota reached".into()));
				}
			}
			Target::Reconnect {
				id,
				expected_revision,
			} => {
				let row = self.credential(workspace_id, id, None).await?;
				row.check_revision(expected_revision)?;
				row.require_active()?;
				if row.provider != provider {
					return Err(Error::Invalid(
						"Provider Authorization does not match the Provider Credential".into(),
					));
				}
			}
		}
		Ok(())
	}
	#[allow(clippy::too_many_arguments)]
	async fn write_new(
		&self,
		outside: &mut crate::OutsideTx,
		workspace_id: WorkspaceId,
		id: Uuid,
		provider: Provider,
		key: SecretString,
		key_digest: Option<String>,
		key_origin: KeyOrigin,
		actor: &str,
	) -> Result<Validated> {
		Self::validate_key(&key)?;
		if id.get_version_num() != 7 {
			return Err(Error::Invalid(
				"Provider Credential ID must be UUIDv7".into(),
			));
		}
		let (fingerprint, last4) = self.fingerprint(workspace_id, &key);
		let mut row = ProviderCredential {
			id,
			workspace_id,
			provider,
			base_url: provider.base_url().into(),
			secret_resource: self.store.resource(id),
			pinned_version: None,
			fingerprint,
			last4,
			key_digest,
			key_origin,
			state: State::Pending,
			created_at: Utc::now(),
			rotated_at: None,
			revoked_at: None,
			revision: 1,
		};
		self.with_claim(workspace_id, async |claim| {
			self.repository
				.insert_fenced(workspace_id, claim, self.max_per_workspace, &row)
				.await?;
			let validation = match self.validator.validate(provider, &key).await {
				Ok(v) => v,
				Err(e) => {
					row.state = State::Deleted;
					row.revision += 1;
					self.repository
						.save_fenced(
							workspace_id,
							claim,
							1,
							&row,
							"provider_credential.deleted",
							actor,
						)
						.await?;
					return Err(e);
				}
			};
			self.store.create(outside, workspace_id, id).await?;
			let version = self
				.store
				.add_version(outside, workspace_id, &row.secret_resource, &key)
				.await?;
			let pending = self.credential(workspace_id, id, Some(claim)).await?;
			if pending.state != State::Pending {
				// Reconciliation may win while an external create is in flight.
				self.store
					.delete(outside, row.workspace_id, &row.secret_resource)
					.await?;
				return Err(Error::Conflict(
					"Provider Credential creation expired".into(),
				));
			}
			row.pinned_version = Some(version);
			row.state = State::Active;
			row.revision += 1;
			if let Err(error) = self
				.repository
				.save_fenced(
					workspace_id,
					claim,
					1,
					&row,
					"provider_credential.created",
					actor,
				)
				.await
			{
				self.settle_failed_write(outside, claim, &row).await;
				return Err(error);
			}
			Ok(Validated {
				provider_credential: row.into(),
				warnings: validation.warnings,
				previous_key_settings_url: None,
			})
		})
		.await
	}
	#[allow(clippy::too_many_arguments)]
	async fn write_rotation(
		&self,
		outside: &mut crate::OutsideTx,
		workspace_id: WorkspaceId,
		id: Uuid,
		expected: i64,
		key: SecretString,
		key_digest: Option<String>,
		key_origin: KeyOrigin,
		actor: &str,
	) -> Result<Validated> {
		Self::validate_key(&key)?;
		self.with_claim(workspace_id, async |claim| {
			let mut row = self.credential(workspace_id, id, Some(claim)).await?;
			row.check_revision(expected)?;
			let old = row.require_active()?.to_owned();
			let validation = self.validator.validate(row.provider, &key).await?;
			let version = self
				.store
				.add_version(outside, workspace_id, &row.secret_resource, &key)
				.await?;
			let (fingerprint, last4) = self.fingerprint(workspace_id, &key);
			let previous_key_settings_url = row
				.key_digest
				.as_deref()
				.filter(|previous| key_digest.as_deref() != Some(*previous))
				.and_then(|previous| row.provider.key_settings_url(previous));
			row.pinned_version = Some(version);
			row.fingerprint = fingerprint;
			row.last4 = last4;
			row.key_digest = key_digest;
			row.key_origin = key_origin;
			row.rotated_at = Some(Utc::now());
			row.revision += 1;
			if let Err(error) = self
				.repository
				.save_fenced(
					workspace_id,
					claim,
					expected,
					&row,
					"provider_credential.rotated",
					actor,
				)
				.await
			{
				self.settle_failed_write(outside, claim, &row).await;
				return Err(error);
			}
			// The pin and revision are already committed. PostgreSQL's active row
			// remains the durable inventory for retrying every unpinned version, so
			// report cleanup separately instead of turning a successful rotation into
			// an error that the caller cannot safely retry at its original revision.
			let mut warnings = validation.warnings;
			if self
				.store
				.disable(outside, row.workspace_id, &old)
				.await
				.is_err()
			{
				warnings.push(ROTATION_CLEANUP_PENDING.into());
			}
			Ok(Validated {
				provider_credential: row.into(),
				warnings,
				previous_key_settings_url,
			})
		})
		.await
	}
	/// Destroys what a write stored whose record did not commit. The record,
	/// read again under the same claim, decides: a commit that only lost its
	/// answer pinned the version, which then stays. If the claim was lost,
	/// nothing is destroyed here and reconciliation settles from the record.
	async fn settle_failed_write(
		&self,
		outside: &mut crate::OutsideTx,
		claim: Claim,
		row: &ProviderCredential,
	) {
		if self
			.settle_candidate_fenced(outside, claim, row, true)
			.await
			.is_err()
		{
			tracing::warn!("a refused Provider Credential value is not destroyed yet");
		}
	}
	/// Stores Key Material that a person pasted or Host Access supplied, as a
	/// new Provider Credential or, on `Reconnect`, as its new version (#892).
	/// Only a Deployment with [`Self::supplied_keys`] accepts it; everywhere
	/// else Provider Authorization stays the only source (ADR 0006). No key
	/// digest is kept: the same pasted key may be stored in several Workspaces,
	/// so it must not correlate them the way a freshly issued key cannot.
	#[allow(clippy::too_many_arguments)] // The outside-transaction capability joins the supplied key and its target.
	pub async fn supply(
		&self,
		outside: &mut crate::OutsideTx,
		workspace_id: WorkspaceId,
		provider: Provider,
		target: Target,
		key: SecretString,
		key_origin: KeyOrigin,
		by: Access,
	) -> Result<Validated> {
		by.require_owner(workspace_id).map_err(Error::from)?;
		let actor = &by.identity_id().to_string();
		if !self.supplied_keys {
			return Err(Error::Conflict("SUPPLIED_KEYS_UNAVAILABLE".into()));
		}
		if key_origin == KeyOrigin::Authorization {
			return Err(Error::Invalid(
				"Provider Authorization supplies its own Key Material".into(),
			));
		}
		provider.require_credential()?;
		match target {
			Target::Connect { id } => {
				self.write_new(
					outside,
					workspace_id,
					id,
					provider,
					key,
					None,
					key_origin,
					actor,
				)
				.await
			}
			Target::Reconnect {
				id,
				expected_revision,
			} => {
				let row = self.credential(workspace_id, id, None).await?;
				if row.provider != provider {
					return Err(Error::Invalid(
						"the key's provider does not match the Provider Credential".into(),
					));
				}
				self.write_rotation(
					outside,
					workspace_id,
					id,
					expected_revision,
					key,
					None,
					key_origin,
					actor,
				)
				.await
			}
		}
	}
	pub async fn revoke(
		&self,
		outside: &mut crate::OutsideTx,
		workspace_id: WorkspaceId,
		id: Uuid,
		expected: i64,
		by: Access,
	) -> Result<Metadata> {
		by.require_owner(workspace_id).map_err(Error::from)?;
		let actor = &by.identity_id().to_string();
		let row = self
			.with_claim(workspace_id, async |claim| {
				let mut row = self.credential(workspace_id, id, Some(claim)).await?;
				row.check_revision(expected)?;
				row.require_active()?;
				// Close effective access durably before external effects. A failed commit
				// leaves both the active pin and its versions usable; a crash afterwards
				// leaves revoked metadata as the inventory for retrying every disable.
				row.state = State::Revoked;
				row.revoked_at = Some(Utc::now());
				row.revision += 1;
				self.repository
					.save_fenced(
						workspace_id,
						claim,
						expected,
						&row,
						"provider_credential.revoked",
						actor,
					)
					.await?;
				Ok(row)
			})
			.await?;
		if self
			.reconcile_candidate(outside, row.clone())
			.await
			.is_err()
		{
			tracing::warn!("Provider Credential revocation committed; version cleanup is pending");
		}
		Ok(row.into())
	}
	pub async fn delete(
		&self,
		outside: &mut crate::OutsideTx,
		workspace_id: WorkspaceId,
		id: Uuid,
		expected: i64,
		by: Access,
	) -> Result<Metadata> {
		by.require_owner(workspace_id).map_err(Error::from)?;
		let actor = &by.identity_id().to_string();
		let row = self
			.with_claim(workspace_id, async |claim| {
				let mut row = self.credential(workspace_id, id, Some(claim)).await?;
				row.check_revision(expected)?;
				if row.state == State::Deleted || row.state == State::Pending {
					return Err(Error::Conflict(
						"Provider Credential cannot be deleted in its current state".into(),
					));
				}
				if self
					.repository
					.bindings_fenced(workspace_id, claim)
					.await?
					.iter()
					.any(|b| b.provider_credential_id == Some(id))
				{
					return Err(Error::Conflict("Provider Credential is bound".into()));
				}
				// Deleted is the durable, irreversible intent. Retain the private pin as
				// a cleanup marker until every external effect has succeeded, so a crash
				// or partial destruction never leaves apparently usable metadata behind.
				row.state = State::Deleted;
				row.revision += 1;
				self.repository
					.save_fenced(
						workspace_id,
						claim,
						expected,
						&row,
						"provider_credential.deleted",
						actor,
					)
					.await?;
				Ok(row)
			})
			.await?;
		if self
			.reconcile_candidate(outside, row.clone())
			.await
			.is_err()
		{
			tracing::warn!("Provider Credential deletion committed; secret cleanup is pending");
		}
		Ok(row.into())
	}
	/// Ends every Provider Credential of a Workspace being purged, and with it
	/// the Key Material stored outside the database (ADR 0061). Unlike
	/// [`Self::delete`] it ignores Bindings, which are purged with the Workspace,
	/// and it also ends Pending and Revoked credentials. It fails when any
	/// external secret could not be destroyed, so the caller retries; each
	/// credential's durable `Deleted` mark and version pin let the retry resume.
	pub async fn purge_workspace(
		&self,
		outside: &mut crate::OutsideTx,
		workspace_id: WorkspaceId,
		by: Access,
	) -> Result<()> {
		by.require_owner(workspace_id).map_err(Error::from)?;
		let actor = &by.identity_id().to_string();
		let mut offset = 0;
		loop {
			let page = self
				.repository
				.list(workspace_id, offset, PURGE_PAGE_SIZE)
				.await?;
			let exhausted = page.len() < PURGE_PAGE_SIZE;
			offset += page.len();
			for row in page {
				if row.workspace_id != workspace_id {
					return Err(Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::WrongScope,
					));
				}
				self.purge_credential(outside, row, actor).await?;
			}
			if exhausted {
				return Ok(());
			}
		}
	}
	async fn purge_credential(
		&self,
		outside: &mut crate::OutsideTx,
		mut row: ProviderCredential,
		actor: &str,
	) -> Result<()> {
		if row.state == State::Pending {
			// No version is pinned yet; deleting the resource is idempotent
			// across a crash before or after the secret exists.
			self.store
				.delete(outside, row.workspace_id, &row.secret_resource)
				.await?;
		}
		if row.state != State::Deleted {
			// Deleted is the durable intent; the pin stays as the cleanup marker.
			let workspace_id = row.workspace_id;
			let id = row.id;
			row = self
				.with_claim(workspace_id, async |claim| {
					let mut current = self.credential(workspace_id, id, Some(claim)).await?;
					let expected = current.revision;
					current.state = State::Deleted;
					current.revision += 1;
					self.repository
						.save_fenced(
							workspace_id,
							claim,
							expected,
							&current,
							"provider_credential.deleted",
							actor,
						)
						.await?;
					Ok(current)
				})
				.await?;
		}
		if row.pinned_version.is_some() {
			// Wait for the claim: a purge that skipped a busy one would report
			// success with the Key Material still stored.
			let workspace_id = row.workspace_id;
			self.with_claim(workspace_id, async |claim| {
				self.settle_candidate_fenced(outside, claim, &row, false)
					.await
			})
			.await?;
		}
		Ok(())
	}
	pub async fn bind(
		&self,
		workspace_id: WorkspaceId,
		provider: Provider,
		id: impl Into<Option<Uuid>>,
		expected: i64,
		by: Access,
	) -> Result<Binding> {
		by.require_owner(workspace_id).map_err(Error::from)?;
		let actor = &by.identity_id().to_string();
		provider.require_credential()?;
		let id = id.into();
		self.with_claim(workspace_id, async |claim| {
			if let Some(id) = id {
				let row = self.credential(workspace_id, id, Some(claim)).await?;
				row.require_active()?;
				if row.provider != provider {
					return Err(Error::Invalid(
						"Provider Credential binding target does not match Workspace and provider"
							.into(),
					));
				}
			}
			let binding = Binding {
				workspace_id,
				provider,
				provider_credential_id: id,
				revision: expected + 1,
			};
			self.repository
				.bind_fenced(workspace_id, claim, expected, &binding, actor)
				.await?;
			Ok(binding)
		})
		.await
	}
	pub async fn reconcile(
		&self,
		outside: &mut crate::OutsideTx,
		workspace_id: WorkspaceId,
	) -> Result<usize> {
		let result = self.reconcile_page(outside, workspace_id, None).await?;
		if result.failed != 0 {
			return Err(Error::upstream(
				crate::upstream::Service::SecretStore,
				"clean up Provider Credentials",
				"Provider Credential cleanup is pending",
			));
		}
		Ok(result.cleaned)
	}
	/// Run one bounded page. Callers retain `next` and delay before the next
	/// pass, including failures, so one outage cannot starve later credentials.
	pub async fn reconcile_page(
		&self,
		outside: &mut crate::OutsideTx,
		workspace_id: WorkspaceId,
		after: Option<Uuid>,
	) -> Result<Reconciliation> {
		let candidates = self
			.repository
			.reconciliation_candidates(workspace_id, after, RECONCILIATION_BATCH_SIZE)
			.await?;
		let next = if candidates.len() == RECONCILIATION_BATCH_SIZE {
			candidates.last().map(|row| row.id)
		} else {
			None
		};
		let mut result = Reconciliation {
			cleaned: 0,
			failed: 0,
			next,
		};
		for candidate in candidates {
			if candidate.workspace_id != workspace_id {
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::WrongScope,
				));
			}
			match self.reconcile_candidate(outside, candidate).await {
				Ok(true) => result.cleaned += 1,
				Ok(false) => {}
				Err(_) => result.failed += 1,
			}
		}
		Ok(result)
	}
	async fn reconcile_candidate(
		&self,
		outside: &mut crate::OutsideTx,
		candidate: ProviderCredential,
	) -> Result<bool> {
		let ClaimOutcome::Acquired(claim) = self
			.repository
			.acquire_claim(candidate.workspace_id, CLAIM_LEASE_SECONDS)
			.await?
		else {
			return Ok(false);
		};
		let result = self
			.settle_candidate_fenced(outside, claim, &candidate, false)
			.await;
		let _ = self
			.repository
			.release_claim(candidate.workspace_id, claim)
			.await;
		result
	}
	/// Reads `row` again under `claim`, after the Store was listed for it.
	async fn confirm_unchanged(&self, claim: Claim, row: &ProviderCredential) -> Result<()> {
		let current = self
			.credential(row.workspace_id, row.id, Some(claim))
			.await?;
		current.check_revision(row.revision)?;
		Ok(())
	}
	/// `abandoned` says that the write behind `candidate` has failed. The
	/// version it pins there is then the one the write stored.
	async fn settle_candidate_fenced(
		&self,
		outside: &mut crate::OutsideTx,
		claim: Claim,
		candidate: &ProviderCredential,
		abandoned: bool,
	) -> Result<bool> {
		let mut row = self
			.credential(candidate.workspace_id, candidate.id, Some(claim))
			.await?;
		let expected = row.revision;
		let refused = candidate
			.pinned_version
			.as_deref()
			.filter(|written| abandoned && row.pinned_version.as_deref() != Some(*written));
		let mut cleaned = false;
		match row.state {
			State::Pending if abandoned || row.created_at <= Utc::now() - Duration::minutes(5) => {
				// Delete is idempotent across crashes before/after Secret creation.
				self.store
					.delete(outside, row.workspace_id, &row.secret_resource)
					.await?;
				row.state = State::Deleted;
				row.revision += 1;
				self.repository
					.save_fenced(
						candidate.workspace_id,
						claim,
						expected,
						&row,
						"provider_credential.deleted",
						"provider-credential-reconciler",
					)
					.await?;
				cleaned = true;
			}
			State::Active => {
				let versions = self
					.store
					.versions(outside, row.workspace_id, &row.secret_resource)
					.await?;
				self.confirm_unchanged(claim, &row).await?;
				settle_versions(
					outside,
					self.store.as_ref(),
					row.workspace_id,
					versions,
					row.require_active()?,
					refused,
				)
				.await?;
			}
			State::Revoked => {
				for version in self
					.store
					.versions(outside, row.workspace_id, &row.secret_resource)
					.await?
				{
					if refused == Some(version.as_str()) {
						self.store
							.destroy(outside, row.workspace_id, &version)
							.await?;
					} else {
						self.store
							.disable(outside, row.workspace_id, &version)
							.await?;
					}
				}
			}
			State::Deleted if row.pinned_version.is_some() => {
				for version in self
					.store
					.versions(outside, row.workspace_id, &row.secret_resource)
					.await?
				{
					self.store
						.destroy(outside, row.workspace_id, &version)
						.await?;
				}
				self.store
					.delete(outside, row.workspace_id, &row.secret_resource)
					.await?;
				row.pinned_version = None;
				self.repository
					.save_fenced(
						candidate.workspace_id,
						claim,
						expected,
						&row,
						"provider_credential.cleanup_completed",
						"provider-credential-reconciler",
					)
					.await?;
				cleaned = true;
			}
			State::Pending | State::Deleted => {}
		}
		Ok(cleaned)
	}
}
/// Test-only write port (ADR 0006). Tests and CI register Provider Credentials
/// with fixture Key Material through it. It is compiled only into this crate's
/// tests or with the `test-support` feature, which no production dependency
/// enables.
#[cfg(any(test, feature = "test-support"))]
pub mod testing {
	use super::*;
	#[async_trait]
	pub trait KeyMaterialWritePort {
		async fn create(
			&self,
			workspace_id: WorkspaceId,
			id: Uuid,
			provider: Provider,
			key: SecretString,
			actor: &str,
		) -> Result<Validated>;
		async fn rotate(
			&self,
			workspace_id: WorkspaceId,
			id: Uuid,
			expected: i64,
			key: SecretString,
			actor: &str,
		) -> Result<Validated>;
	}
	#[async_trait]
	impl KeyMaterialWritePort for Service {
		async fn create(
			&self,
			workspace_id: WorkspaceId,
			id: Uuid,
			provider: Provider,
			key: SecretString,
			actor: &str,
		) -> Result<Validated> {
			crate::OutsideTx::test_root(async |outside| {
				self.write_new(
					outside,
					workspace_id,
					id,
					provider,
					key,
					None,
					KeyOrigin::Authorization,
					actor,
				)
				.await
			})
			.await
		}
		async fn rotate(
			&self,
			workspace_id: WorkspaceId,
			id: Uuid,
			expected: i64,
			key: SecretString,
			actor: &str,
		) -> Result<Validated> {
			crate::OutsideTx::test_root(async |outside| {
				self.write_rotation(
					outside,
					workspace_id,
					id,
					expected,
					key,
					None,
					KeyOrigin::Authorization,
					actor,
				)
				.await
			})
			.await
		}
	}
	/// Fails every exchange; for tests that never run Provider Authorization.
	pub struct NoExchange;
	#[async_trait]
	impl crate::provider_authorization::Exchange for NoExchange {
		async fn exchange(&self, _: Provider, _: &str, _: &SecretString) -> Result<SecretString> {
			Err(Error::Invalid(
				"Provider Authorization is not available in this test".into(),
			))
		}
	}
}
#[cfg(test)]
mod tests;
