//! Domain-separated AEAD for Key Material and the persistent key check.
use crate::{Error, Result};
use aes_gcm::{
	Aes256Gcm, KeyInit, Nonce,
	aead::{Aead, AeadCore, OsRng, Payload},
};
use hkdf::Hkdf;
use secrecy::{ExposeSecret, SecretString};
use sha2::Sha256;
use zeroize::Zeroizing;

use aidash_application::{
	OutsideTx,
	provider_credentials::{
		ENCRYPTION_INFO, HKDF_SALT, KEY_CHECK, KEY_ID_INFO, KeyCheck, KeyCheckRepository,
		check_aad, register_key, version_aad,
	},
};
use aidash_domain::WorkspaceId;

pub const ALGORITHM: &str = "aes-256-gcm";

pub struct SealedVersion {
	pub nonce: [u8; 12],
	pub ciphertext: Vec<u8>,
}

pub struct CredentialKey {
	id: String,
	encryption: Zeroizing<[u8; 32]>,
}
impl CredentialKey {
	pub fn parse(value: &SecretString) -> Result<Self> {
		let value = value.expose_secret().trim();
		if value.len() != 64 || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
			return Err(Error::Invalid(
				"Secret Store Master Key must be 64 hex characters".into(),
			));
		}
		let mut master = Zeroizing::new([0u8; 32]);
		for (i, byte) in master.iter_mut().enumerate() {
			*byte = u8::from_str_radix(&value[i * 2..i * 2 + 2], 16).expect("validated hex");
		}
		Ok(Self::derive(master))
	}

	pub fn id(&self) -> &str {
		&self.id
	}

	/// A locally configured key or the 32 bytes unwrapped by the Deployment's KMS.
	pub fn derive(master: Zeroizing<[u8; 32]>) -> Self {
		let hkdf = Hkdf::<Sha256>::new(Some(HKDF_SALT), master.as_ref());
		let mut encryption = Zeroizing::new([0u8; 32]);
		hkdf.expand(ENCRYPTION_INFO, encryption.as_mut())
			.expect("fixed HKDF output");
		let mut id = [0; 16];
		hkdf.expand(KEY_ID_INFO, &mut id)
			.expect("fixed HKDF output");
		Self {
			id: format!("{:032x}", u128::from_be_bytes(id)),
			encryption,
		}
	}
	fn seal(&self, plaintext: &[u8], aad: &[u8]) -> Result<SealedVersion> {
		let cipher = Aes256Gcm::new_from_slice(self.encryption.as_ref()).expect("256-bit key");
		let nonce = Aes256Gcm::generate_nonce(&mut OsRng);
		let ciphertext = cipher
			.encrypt(
				&nonce,
				Payload {
					msg: plaintext,
					aad,
				},
			)
			.map_err(|_| Error::Invalid("Secret Store encryption failed".into()))?;
		Ok(SealedVersion {
			nonce: nonce.into(),
			ciphertext,
		})
	}
	fn open(&self, nonce: &[u8; 12], ciphertext: &[u8], aad: &[u8]) -> Result<Zeroizing<Vec<u8>>> {
		let cipher = Aes256Gcm::new_from_slice(self.encryption.as_ref()).expect("256-bit key");
		cipher
			.decrypt(
				Nonce::from_slice(nonce),
				Payload {
					msg: ciphertext,
					aad,
				},
			)
			.map(Zeroizing::new)
			.map_err(|_| Error::Invalid("AEAD authentication failed".into()))
	}
	/// Always authenticate the durable row, including when another writer won.
	pub async fn register(
		&self,
		outside: &mut OutsideTx,
		repository: &dyn KeyCheckRepository,
	) -> Result<()> {
		let check = self.seal(KEY_CHECK, &check_aad(&self.id))?;
		let candidate = KeyCheck {
			key_id: self.id.clone(),
			check_nonce: check.nonce,
			check_ciphertext: check.ciphertext,
			created_at: chrono::Utc::now(),
		};
		register_key(outside, repository, candidate, |nonce, bytes, aad| {
			self.verify_check(nonce, bytes, aad)
		})
		.await
	}

	fn verify_check(&self, nonce: &[u8; 12], bytes: &[u8], aad: &[u8]) -> Result<()> {
		if self.open(nonce, bytes, aad)?.as_slice() != KEY_CHECK {
			return Err(Error::Invalid("Secret Store key check failed".into()));
		}
		Ok(())
	}

	/// Verify retained keys during rotation before serving any credentials.
	pub fn verify(&self, row: &KeyCheck) -> Result<()> {
		if self.id != row.key_id {
			return Err(Error::Invalid("Secret Store key mismatch".into()));
		}
		self.verify_check(
			&row.check_nonce,
			&row.check_ciphertext,
			&check_aad(&self.id),
		)
	}

	pub fn seal_version(
		&self,
		workspace: WorkspaceId,
		resource: &str,
		version: i64,
		value: &SecretString,
	) -> Result<SealedVersion> {
		self.seal(
			value.expose_secret().as_bytes(),
			&aad(workspace, resource, version)?,
		)
	}

	/// Called by the repository only after checking the pinned row is enabled.
	pub fn open_version(
		&self,
		workspace: WorkspaceId,
		resource: &str,
		version: i64,
		sealed: &SealedVersion,
	) -> Result<SecretString> {
		let plaintext = self.open(
			&sealed.nonce,
			&sealed.ciphertext,
			&aad(workspace, resource, version)?,
		)?;
		let value = std::str::from_utf8(&plaintext)
			.map_err(|_| Error::Invalid("invalid credential encoding".into()))?;
		Ok(SecretString::from(value))
	}
}

fn aad(workspace: WorkspaceId, resource: &str, version: i64) -> Result<Vec<u8>> {
	if workspace.get().is_nil() || resource.is_empty() || version < 1 {
		return Err(Error::Invalid("invalid credential scope".into()));
	}
	Ok(version_aad(workspace, resource, version))
}
