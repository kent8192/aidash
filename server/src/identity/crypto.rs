//! Domain-separated AEAD for Key Material and the persistent key check.
use super::*;
use crate::models::{CredentialStoreKeys, CredentialStoreVersions};
use aidash_integrations::provider_credentials::{CredentialKey, SealedVersion};
use app::provider_credentials::{self as keys, KeyCheck, KeyCheckRepository};
use hkdf::Hkdf;
use sha2::Sha256;
use zeroize::Zeroizing;
pub struct Key {
	credential: CredentialKey,
	signing: Zeroizing<[u8; 32]>,
	fingerprint: Zeroizing<[u8; 32]>,
}
impl Key {
	pub fn parse(value: &SecretString) -> Result<Self> {
		let credential = CredentialKey::parse(value)?;
		let canonical = Zeroizing::new(value.expose_secret().trim().to_ascii_lowercase());
		let hkdf = Hkdf::<Sha256>::new(Some(keys::HKDF_SALT), canonical.as_bytes());
		let mut signing = Zeroizing::new([0u8; 32]);
		hkdf.expand(b"workspace-run-authority/v1", signing.as_mut())
			.expect("fixed HKDF output");
		let mut fingerprint = Zeroizing::new([0u8; 32]);
		hkdf.expand(b"workspace-secret-fingerprint/v1", fingerprint.as_mut())
			.expect("fixed HKDF output");
		Ok(Self {
			credential,
			signing,
			fingerprint,
		})
	}
}
/// Managed deployments share the configured fingerprint key across roles.
/// Derive only Run signing authority, without installing a local decryption key.
pub(super) fn managed_signing_key(root: &SecretString) -> Arc<Zeroizing<[u8; 32]>> {
	let mut signing = Zeroizing::new([0u8; 32]);
	Hkdf::<Sha256>::new(Some(keys::HKDF_SALT), root.expose_secret().as_bytes())
		.expand(b"workspace-managed-run-authority/v1", signing.as_mut())
		.expect("fixed HKDF output");
	Arc::new(signing)
}

/// The key for the one secret that a managed deployment keeps in its own database: what the operator
/// pays with for the model that they lend to a Configurator (ADR 0292). It is the operator's own
/// key. The Credential Broker keeps those of a Tenant, and this one opens none of them.
pub(super) fn managed_operator_key(root: &SecretString) -> Arc<CredentialKey> {
	let mut master = Zeroizing::new([0u8; 32]);
	Hkdf::<Sha256>::new(Some(keys::HKDF_SALT), root.expose_secret().as_bytes())
		.expand(b"managed-configurator-model/v1", master.as_mut())
		.expect("fixed HKDF output");
	Arc::new(CredentialKey::derive(master))
}

/// Domain-separated AEAD key shared by `server` and standalone `egress-gateway` to seal
/// short-lived per-request OAuth subscription tokens in transit without granting `egress-gateway`
/// the PostgreSQL master key (ADR 0295 H1).
pub(super) fn gateway_transit_key(root: &SecretString) -> Arc<CredentialKey> {
	let mut master = Zeroizing::new([0u8; 32]);
	Hkdf::<Sha256>::new(Some(keys::HKDF_SALT), root.expose_secret().as_bytes())
		.expand(b"external-agent-gateway-transit/v1", master.as_mut())
		.expect("fixed HKDF output");
	Arc::new(CredentialKey::derive(master))
}

impl Config {
	/// The keys that may seal and open the secret `resource`, the current one first.
	fn sealing(&self, resource: &str) -> impl Iterator<Item = &CredentialKey> {
		let operator = self
			.managed_operator
			.as_deref()
			.filter(|_| resource == crate::store::lent_key_name());
		self.keys.iter().map(|key| &key.credential).chain(operator)
	}

	pub(crate) fn signing_key(&self) -> app::Result<&[u8; 32]> {
		if let Some(key) = &self.managed_signing {
			return Ok(key);
		}
		self.keys
			.first()
			.map(|k| &*k.signing)
			.ok_or(app::Error::ConnectionStoreUnavailable)
	}

	pub(super) fn fingerprint(&self, owner: TenantId, value: &SecretString) -> Result<String> {
		use hmac::{Hmac, Mac};
		let key = self
			.keys
			.first()
			.ok_or(app::Error::ConnectionStoreUnavailable)?;
		let root = self
			.fingerprint_key
			.as_ref()
			.map_or(key.fingerprint.as_slice(), |k| k.expose_secret().as_bytes());
		let mut tenant = Hmac::<Sha256>::new_from_slice(root).expect("HMAC key");
		tenant.update(b"aidash-workspace-secret-fingerprint-v1\0");
		tenant.update(owner.get().as_bytes());
		let mut mac =
			Hmac::<Sha256>::new_from_slice(&tenant.finalize().into_bytes()).expect("HMAC key");
		mac.update(value.expose_secret().as_bytes());
		Ok(mac.finalize().into_bytes()[..8]
			.iter()
			.map(|b| format!("{b:02x}"))
			.collect())
	}
}

fn check(row: CredentialStoreKeys) -> Result<KeyCheck> {
	Ok(KeyCheck {
		key_id: row.key_id,
		check_nonce: row
			.check_nonce
			.try_into()
			.map_err(|_| Error::Invalid("invalid key nonce".into()))?,
		check_ciphertext: row.check_ciphertext,
		created_at: row.created_at,
	})
}

#[async_trait]
impl KeyCheckRepository for Store {
	async fn register_or_load(
		&self,
		outside: &mut OutsideTx,
		candidate: KeyCheck,
	) -> app::Result<KeyCheck> {
		self.pool
			.atomic_with(outside, &Global, async |tx| {
				exchanges::serialize(
					tx,
					crate::database::lock_order::LockResource::CredentialStoreKeys,
					"aidash-provider-credential-store/key-registry/v1".into(),
				)
				.await?;
				let existing = CredentialStoreKeys::rows(tx).await?;
				let mut trusted = existing.is_empty();
				let mut found = None;
				// Prove possession inside the same lock that permits registering
				// a replacement. Never overwrite or skip a failed key check.
				for row in existing {
					if let Some(key) = self
						.identity
						.keys
						.iter()
						.find(|k| k.credential.id() == row.key_id)
					{
						let known = check(row)?;
						key.credential.verify(&known)?;
						trusted = true;
						if known.key_id == candidate.key_id {
							found = Some(known)
						}
					}
				}
				if !trusted
					|| !self
						.identity
						.keys
						.iter()
						.any(|k| k.credential.id() == candidate.key_id)
				{
					return Err(Error::Invalid(
						"Secret Store Master Key does not match a registered key".into(),
					));
				}
				if let Some(known) = found {
					return Ok(known);
				}
				CredentialStoreKeys {
					key_id: candidate.key_id.clone(),
					check_nonce: candidate.check_nonce.to_vec(),
					check_ciphertext: candidate.check_ciphertext.clone(),
					created_at: candidate.created_at,
				}
				.add(tx)
				.await?;
				Ok(candidate)
			})
			.await
			.map_err(Into::into)
	}
	async fn registered(&self, outside: &mut OutsideTx) -> app::Result<Vec<KeyCheck>> {
		self.pool
			.atomic_with(outside, &Global, async |tx| {
				CredentialStoreKeys::rows(tx)
					.await?
					.into_iter()
					.map(check)
					.collect()
			})
			.await
			.map_err(Into::into)
	}
}

pub(super) async fn register(store: &Store, outside: &mut OutsideTx) -> Result<()> {
	let Some(current) = store.identity.keys.first() else {
		return Ok(());
	};
	current.credential.register(outside, store).await?;
	Ok(())
}

pub(crate) fn seal(
	store: &Store,
	tenant: TenantId,
	resource: &str,
	version: i64,
	value: &SecretString,
) -> Result<CredentialStoreVersions> {
	let key = store
		.identity
		.sealing(resource)
		.next()
		.ok_or(app::Error::ConnectionStoreUnavailable)?;
	let SealedVersion { nonce, ciphertext } = key.seal_version(tenant, resource, version, value)?;
	Ok(CredentialStoreVersions {
		tenant_id: tenant.get(),
		resource: resource.into(),
		version,
		key_id: key.id().into(),
		nonce: nonce.to_vec(),
		ciphertext,
		created_at: Utc::now(),
	})
}

pub(crate) fn open(store: &Store, row: &CredentialStoreVersions) -> Result<SecretString> {
	let key = store
		.identity
		.sealing(&row.resource)
		.find(|key| key.id() == row.key_id)
		.ok_or(app::Error::ConnectionStoreUnavailable)?;
	let sealed = SealedVersion {
		nonce: row
			.nonce
			.as_slice()
			.try_into()
			.map_err(|_| app::Error::ConnectionStoreUnavailable)?,
		ciphertext: row.ciphertext.clone(),
	};
	Ok(key.open_version(row.tenant_id.into(), &row.resource, row.version, &sealed)?)
}

/// Verify at gateway startup that both `service_proof` signing and ephemeral gateway transit
/// decryption are configured (ADR 0295 H1).
pub(crate) fn require_gateway_transit(store: &Store) -> app::Result<()> {
	store.identity.signing_key()?;
	if store.identity.gateway_transit.is_some() || !store.identity.keys.is_empty() {
		Ok(())
	} else {
		Err(app::Error::ConnectionStoreUnavailable)
	}
}

/// Seal a per-request subscription access token in transit from `server` to `egress-gateway`.
/// Uses the domain-separated `gateway_transit` key when `fingerprint_key` is configured,
/// falling back to the primary store key in single-process / local-dev setups.
pub(crate) fn seal_gateway_transit(
	store: &Store,
	tenant: TenantId,
	operation: aidash_domain::ids::OperationId,
	value: &SecretString,
) -> Result<CredentialStoreVersions> {
	let resource = format!("external-agent-gateway/{operation}");
	if let Some(key) = &store.identity.gateway_transit {
		let SealedVersion { nonce, ciphertext } = key.seal_version(tenant, &resource, 1, value)?;
		return Ok(CredentialStoreVersions {
			tenant_id: tenant.get(),
			resource,
			version: 1,
			key_id: key.id().into(),
			nonce: nonce.to_vec(),
			ciphertext,
			created_at: Utc::now(),
		});
	}
	seal(store, tenant, &resource, 1, value)
}

/// Open a per-request subscription access token sealed by [`seal_gateway_transit`], bound to
/// `operation` and version `1`. Cannot decrypt any database credential row.
pub(crate) fn open_gateway_transit(
	store: &Store,
	operation: aidash_domain::ids::OperationId,
	row: &CredentialStoreVersions,
) -> Result<SecretString> {
	let expected = format!("external-agent-gateway/{operation}");
	if row.resource != expected || row.version != 1 {
		return Err(app::Error::ForbiddenBecause(ForbiddenReason::WrongScope).into());
	}
	if let Some(key) = store
		.identity
		.gateway_transit
		.as_deref()
		.filter(|key| key.id() == row.key_id)
	{
		let sealed = SealedVersion {
			nonce: row
				.nonce
				.as_slice()
				.try_into()
				.map_err(|_| app::Error::ConnectionStoreUnavailable)?,
			ciphertext: row.ciphertext.clone(),
		};
		return Ok(key.open_version(row.tenant_id.into(), &row.resource, row.version, &sealed)?);
	}
	open(store, row)
}
