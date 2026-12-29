//! Workspace Cache Salt (ADR 0016): the keyed first line of `system` that keeps
//! provider prompt caches from being shared across Workspaces. The salt exists
//! only inside the outgoing request body; it is never logged or returned.
use crate::{Error, Result};
use aidash_domain::projection::{CacheScope, SESSION_ID_PREFIX, cache_salt_line};
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use std::{collections::BTreeMap, fmt, fmt::Write as _, sync::Arc};

/// One Cache Salt Key as configured in deployment settings. `Debug` shows only the
/// version, never the secret.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CacheSaltKey {
	pub version: u32,
	pub secret: String,
}

impl fmt::Debug for CacheSaltKey {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("CacheSaltKey")
			.field("version", &self.version)
			.finish_non_exhaustive()
	}
}

/// This deployment's validated Cache Salt Keys and the version new requests use.
/// Rotation changes only `current`; retained versions stay derivable.
#[derive(Clone)]
pub struct CacheSaltKeys {
	keys: Arc<BTreeMap<u32, Hmac<Sha256>>>,
	current: u32,
}

impl CacheSaltKeys {
	/// Rejects empty secrets, duplicate versions and a `current` version that
	/// names no configured key.
	pub fn new(keys: &[CacheSaltKey], current: u32) -> Result<Self> {
		let mut macs = BTreeMap::new();
		for key in keys {
			if key.secret.trim().is_empty() {
				return Err(Error::Invalid(format!(
					"cache_salt key v{} has an empty secret",
					key.version
				)));
			}
			let mac = Hmac::<Sha256>::new_from_slice(key.secret.as_bytes())
				.map_err(|_| Error::Invalid("invalid cache_salt key".into()))?;
			if macs.insert(key.version, mac).is_some() {
				return Err(Error::Invalid(format!(
					"cache_salt key v{} is configured more than once",
					key.version
				)));
			}
		}
		if !macs.contains_key(&current) {
			return Err(Error::Invalid(format!(
				"cache_salt.current v{current} names no configured key"
			)));
		}
		Ok(Self {
			keys: Arc::new(macs),
			current,
		})
	}

	/// The key version new Cache Scopes use.
	pub fn current(&self) -> u32 {
		self.current
	}

	/// Resolve a pinned version before reserving or recording an inference.
	/// Older Runs without a pin retain the Deployment's current key.
	pub fn scope(
		&self,
		workspace_id: aidash_domain::WorkspaceId,
		pinned: Option<u32>,
	) -> Result<CacheScope> {
		let key_version = pinned.unwrap_or(self.current);
		self.key(key_version)?;
		Ok(CacheScope {
			workspace_id,
			key_version,
		})
	}

	/// The salt line that starts `system` for `scope`: HMAC-SHA256 of the
	/// Workspace id keyed by the scope's key version, truncated to 128 bits.
	pub fn line(&self, scope: &CacheScope) -> Result<String> {
		let mut mac = self.mac(scope)?;
		mac.update(scope.workspace_id.get().as_bytes());
		Ok(cache_salt_line(scope.key_version, &hex(mac)))
	}

	/// The sticky-routing id of a Run (ADR 0115). It reaches OpenRouter and its
	/// Broadcast destinations, so it is opaque. The label keeps it from ever
	/// equalling the salt of a Workspace whose id looks like a Run.
	pub fn session_id(&self, scope: &CacheScope, run: uuid::Uuid) -> Result<String> {
		let mut mac = self.mac(scope)?;
		mac.update(b"aidash-session\0");
		mac.update(scope.workspace_id.get().as_bytes());
		mac.update(b"\0");
		mac.update(run.as_bytes());
		Ok(format!("{SESSION_ID_PREFIX}{}", hex(mac)))
	}

	/// Derive an independent versioned key. A session id, cache salt or
	/// diagnostic from another Workspace cannot act as a prefix witness.
	pub(super) fn diagnostic_key(&self, scope: &CacheScope) -> Result<Hmac<Sha256>> {
		let mut mac = self.mac(scope)?;
		mac.update(b"aidash:cache-diagnostic:v1\0");
		mac.update(&scope.key_version.to_be_bytes());
		mac.update(scope.workspace_id.get().as_bytes());
		Hmac::<Sha256>::new_from_slice(&mac.finalize().into_bytes())
			.map_err(|_| Error::Invalid("invalid diagnostic key".into()))
	}

	fn mac(&self, scope: &CacheScope) -> Result<Hmac<Sha256>> {
		self.key(scope.key_version).cloned()
	}

	fn key(&self, version: u32) -> Result<&Hmac<Sha256>> {
		self.keys.get(&version).ok_or_else(|| {
			Error::Invalid(format!(
				"Cache Salt Key v{version} is not configured on this deployment"
			))
		})
	}
}

/// The MAC truncated to 128 bits, as lowercase hex.
fn hex(mac: Hmac<Sha256>) -> String {
	let digest = mac.finalize().into_bytes();
	let mut hex = String::with_capacity(32);
	for byte in &digest[..16] {
		let _ = write!(hex, "{byte:02x}");
	}
	hex
}

impl fmt::Debug for CacheSaltKeys {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("CacheSaltKeys")
			.field("versions", &self.keys.keys().collect::<Vec<_>>())
			.field("current", &self.current)
			.finish()
	}
}
