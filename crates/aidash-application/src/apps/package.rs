//! Automatic validation of Tenant App packages and Marketplace listings (#1658 d35, d36).
use crate::{Error, Result};
use aidash_domain::{
	app_api::DeclaredEffects,
	apps::{AppManifest, AppSource, validate_app_manifest},
};
use async_trait::async_trait;
use sha2::{Digest, Sha256};

/// Verified app package metadata ready for registration or Marketplace approval.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedPackage {
	pub manifest: AppManifest,
	pub files: Vec<String>,
	pub cdn_allowlist: Vec<String>,
	pub effective_effects: DeclaredEffects,
	pub manifest_digest: String,
}

/// Port supplying a Deployment's CDN allowlist and unpacked package manifests.
#[async_trait]
pub trait PackageStore: Send + Sync {
	/// Deployment CDN allowlist. An empty slice forbids all external CDN loads.
	fn cdn_allowlist(&self) -> &[String];

	/// Load `app.json` and the complete relative file listing for `package_ref`.
	async fn load_manifest(&self, package_ref: &str) -> Result<(AppManifest, Vec<String>)>;
}

/// Pure validation shared by Marketplace ingestion and Publisher `app_check`.
pub fn validate_package_bundle(
	manifest: &AppManifest,
	files: &[String],
	cdn_allowlist: &[String],
	expected_source: AppSource,
) -> Result<ValidatedPackage> {
	if manifest.source != expected_source {
		return Err(Error::Invalid(format!(
			"app package source {:?} does not match expected {:?}",
			manifest.source, expected_source
		)));
	}
	validate_app_manifest(manifest, files, cdn_allowlist)?;
	let effective_effects = manifest.effective_declared_effects()?;
	let canonical = serde_json::to_vec(manifest)?;
	let manifest_digest = format!("{:x}", Sha256::digest(canonical));
	Ok(ValidatedPackage {
		manifest: manifest.clone(),
		files: files.to_vec(),
		cdn_allowlist: cdn_allowlist.to_vec(),
		effective_effects,
		manifest_digest,
	})
}

/// Load and automatically validate a Marketplace app package against the
/// Deployment's CDN allowlist and package invariants.
pub async fn validate_marketplace_package(
	store: &dyn PackageStore,
	package_ref: &str,
) -> Result<ValidatedPackage> {
	if package_ref.trim().is_empty() {
		return Err(Error::Invalid("package reference must not be empty".into()));
	}
	let (manifest, files) = store.load_manifest(package_ref).await?;
	validate_package_bundle(
		&manifest,
		&files,
		store.cdn_allowlist(),
		AppSource::Marketplace,
	)
}
