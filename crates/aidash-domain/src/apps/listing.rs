//! App versions in the Marketplace (#1658 d35, d41, d42): what a Listing of an
//! app says, where a taken-in version came from, and who may own an app id.
//!
//! A Listing names the package's files by digest and never carries them, since
//! browsing the Marketplace reads whole Listings.
use super::manifest::{AppManifest, AppSource};
use crate::{
	Error, Result,
	duties::templates::secret_like,
	marketplace::Version,
	registry::{Entry, Package},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

/// An app version as a Marketplace package carries it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AppListing {
	pub manifest: AppManifest,
	/// The digest of the package's files ([`files_digest`]).
	pub files_digest: String,
	/// Whether a Tenant that takes the app in may write a version of its own
	/// from it (#1658 d41).
	#[serde(default)]
	pub customizable: bool,
}

/// The digest that ties a Listing to its package's files.
pub fn files_digest(files: &BTreeMap<String, String>) -> Result<String> {
	Ok(format!(
		"sha256:{:x}",
		Sha256::digest(serde_json::to_vec(files)?)
	))
}

/// Refuses files, UTF-8 text or `base64:` bytes, that look like they hold a
/// credential: every Tenant the Listing is shared with receives them.
pub fn refuse_secrets(files: &BTreeMap<String, String>) -> Result<()> {
	for (path, text) in files {
		let refuse = |why: &str| Err(Error::Invalid(format!("package file '{path}' {why}")));
		let found = match text.strip_prefix("base64:") {
			None => secret_like(text),
			Some(encoded) => match STANDARD.decode(encoded.trim()) {
				Ok(bytes) => secret_like(&String::from_utf8_lossy(&bytes)),
				Err(_) => return refuse("has an invalid base64 payload"),
			},
		};
		if found {
			return refuse("looks like it holds a credential; a Listing carries no secrets");
		}
	}
	Ok(())
}

/// Refuses a manifest whose text looks like it holds a credential. Each string
/// is read by itself: JSON escapes would hide where a token starts.
pub fn refuse_manifest_secrets(manifest: &AppManifest) -> Result<()> {
	fn found(value: &serde_json::Value) -> bool {
		match value {
			serde_json::Value::String(text) => secret_like(text),
			serde_json::Value::Array(items) => items.iter().any(found),
			serde_json::Value::Object(fields) => fields
				.iter()
				.any(|(name, value)| secret_like(name) || found(value)),
			_ => false,
		}
	}
	if found(&serde_json::to_value(manifest)?) {
		return Err(Error::Invalid(
			"the manifest looks like it holds a credential; a Listing carries no secrets".into(),
		));
	}
	Ok(())
}

impl AppListing {
	/// The Marketplace package of this Listing. Its package id is the app id, so
	/// every version of one app is a version of one package.
	pub fn package(&self, author: &str) -> Result<Package> {
		let manifest = &self.manifest;
		let permissions: Vec<String> = manifest
			.effective_declared_effects()?
			.iter()
			.map(ToString::to_string)
			.collect();
		crate::marketplace::publication::validate_metadata(
			&manifest.id,
			author,
			0,
			permissions.len(),
		)?;
		Ok(Package {
			entity: Entry {
				binding_normalization: None,
				installation: None,
				id: manifest.id.clone(),
				version: manifest.version.clone(),
				kind: super::REGISTRY_KIND.to_owned(),
				name: [("en".to_owned(), manifest.name.clone())].into(),
				description: [("en".to_owned(), manifest.description.clone())].into(),
				capabilities: vec![],
				tags: vec![],
				languages: vec![],
				schema: manifest.settings_schema.clone(),
				config: serde_json::to_value(self)?,
			},
			author: author.to_owned(),
			permissions,
			dependencies: vec![],
			secrets: vec![],
		})
	}

	/// The Listing a package carries, whichever Tenant published it.
	pub fn from_package(package: &Package) -> Result<Self> {
		if package.entity.kind != super::REGISTRY_KIND {
			return Err(Error::Invalid("the package is not an app".into()));
		}
		if !package.secrets.is_empty() || !package.dependencies.is_empty() {
			return Err(Error::Invalid(
				"an app package names no Tenant Secrets or dependencies".into(),
			));
		}
		let listing: Self = serde_json::from_value(package.entity.config.clone())
			.map_err(|error| Error::Invalid(format!("not a valid app package: {error}")))?;
		let manifest = &listing.manifest;
		if manifest.source != AppSource::Marketplace
			|| manifest.id != package.entity.id
			|| manifest.version != package.entity.version
			|| listing.package(&package.author)?.permissions != package.permissions
		{
			return Err(Error::Invalid(
				"the app package does not match its manifest".into(),
			));
		}
		Ok(listing)
	}
}

/// The Listing a Tenant's app version was taken from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "AppListingOrigin")]
pub struct ListingOrigin {
	/// The Marketplace version's key.
	pub key: String,
	/// The Node that published it.
	pub repository: String,
	pub owner_tenant: String,
	pub package_id: String,
	pub version: String,
	pub customizable: bool,
}

impl ListingOrigin {
	pub fn of(version: &Version, customizable: bool) -> Self {
		Self {
			key: version.key.clone(),
			repository: version.repository.clone(),
			owner_tenant: version.owner_tenant.clone(),
			package_id: version.package_id.clone(),
			version: version.version.clone(),
			customizable,
		}
	}

	/// Whether both are versions of one package of one publisher.
	fn same_package(&self, other: &Self) -> bool {
		self.repository == other.repository
			&& self.owner_tenant == other.owner_tenant
			&& self.package_id == other.package_id
	}
}

/// Whether two versions of one app id come from the same place: both written
/// here, or both of one Listing's package. An app id belongs to one place, so a
/// Listing never replaces the Tenant's own app and the other way round.
pub fn same_place(one: Option<&ListingOrigin>, other: Option<&ListingOrigin>) -> bool {
	match (one, other) {
		(None, None) => true,
		(Some(one), Some(other)) => one.same_package(other),
		_ => false,
	}
}

/// Whether `candidate` is a greater semantic version than `current`.
pub fn is_later(current: &str, candidate: &str) -> bool {
	match (
		semver::Version::parse(current),
		semver::Version::parse(candidate),
	) {
		(Ok(current), Ok(candidate)) => candidate > current,
		_ => false,
	}
}

/// `<app id>@<version>`, as a customized version names the one it came from.
pub fn parse_lineage(raw: &str) -> Result<(&str, &str)> {
	raw.split_once('@')
		.filter(|(id, version)| !id.is_empty() && semver::Version::parse(version).is_ok())
		.ok_or_else(|| {
			Error::Invalid(format!(
				"customized_from '{raw}' must be '<app id>@<version>'"
			))
		})
}
