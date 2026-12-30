//! Refresh secrets never cross IPC or fall back to an unencrypted file.
use crate::profiles::Profile;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

#[derive(Serialize, Deserialize, Zeroize, ZeroizeOnDrop)]
pub struct Credential {
	pub current: String,
	pub pending: Option<String>,
}
fn entry(profile: &Profile) -> Result<keyring::Entry, String> {
	let build = if cfg!(feature = "e2e") {
		"e2e"
	} else if cfg!(debug_assertions) {
		"development"
	} else {
		"production"
	};
	let service = format!("dev.aidash.desktop.{build}");
	let user = format!("{}:{:x}", profile.id, Sha256::digest(&profile.origin));
	keyring::Entry::new(&service, &user).map_err(store_error)
}
fn store_error(error: keyring::Error) -> String {
	match error {
		keyring::Error::NoStorageAccess(_) => {
			"Unlock your OS keychain and retry. Existing credentials were kept intact."
		}
		_ => {
			"OS keychain is unavailable. Unlock it and retry (Aidash never falls back to plaintext storage)."
		}
	}
	.into()
}
pub async fn read(profile: Profile) -> Result<Option<Credential>, String> {
	if !profile.protects_refresh_credentials() {
		// Purge credentials written by older clients without first releasing the
		// secret from the OS store. A failure is surfaced so downgrade exposure is
		// not silently retained.
		delete(profile).await?;
		return Ok(None);
	}
	tokio::task::spawn_blocking(move || match entry(&profile)?.get_password() {
		Ok(value) => {
			let value = Zeroizing::new(value);
			serde_json::from_str(&value).map(Some).map_err(|_| {
				"Couldn't decode stored credential; existing entry was preserved.".into()
			})
		}
		Err(keyring::Error::NoEntry) => Ok(None),
		Err(error) => Err(store_error(error)),
	})
	.await
	.map_err(|_| "Background credential helper encountered an error.")?
}
pub async fn write(profile: Profile, credential: Credential) -> Result<(), String> {
	if !profile.protects_refresh_credentials() {
		return Err("Saving desktop sign-in across restarts requires HTTPS.".into());
	}
	tokio::task::spawn_blocking(move || {
		let value = Zeroizing::new(
			serde_json::to_string(&credential)
				.map_err(|_| "Failed to serialize credential for storage.")?,
		);
		entry(&profile)?.set_password(&value).map_err(store_error)
	})
	.await
	.map_err(|_| "Background credential helper encountered an error.")?
}

pub async fn delete(profile: Profile) -> Result<(), String> {
	tokio::task::spawn_blocking(move || match entry(&profile)?.delete_credential() {
		Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
		Err(error) => Err(store_error(error)),
	})
	.await
	.map_err(|_| "Background credential helper encountered an error.")?
}

pub async fn purge_plaintext(profiles: &[Profile]) -> Result<(), String> {
	for profile in profiles {
		if !profile.protects_refresh_credentials() {
			delete(profile.clone()).await?;
		}
	}
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;

	#[rstest::rstest]
	#[case("http://localhost:8080")]
	#[case("http://127.0.0.1:8080")]
	#[tokio::test]
	async fn refuses_to_store_refresh_credentials_for_plaintext_profiles(#[case] origin: &str) {
		let profile = Profile {
			id: uuid::Uuid::new_v4().to_string(),
			name: "Plaintext fixture".into(),
			origin: origin.into(),
		};
		let error = write(
			profile,
			Credential {
				current: "aidash_refresh_current".into(),
				pending: Some("aidash_refresh_pending".into()),
			},
		)
		.await
		.unwrap_err();
		assert_eq!(
			error,
			"Saving desktop sign-in across restarts requires HTTPS."
		);
	}
}
