//! Tenant Apps in the Marketplace (#1658 d35, d41). An app version is a package
//! of its own kind, published, shared, browsed, read and recalled like every
//! other package under the same `marketplace.*` actions. Taking one in stores an
//! app version for approval rather than a Marketplace installation, so the
//! caller does that; the package's files are the caller's to store too.
use super::{
	distribution::{distributed, load, readable},
	publication::record,
};
use crate::{
	Error, Result,
	ports::marketplace::{DistributionScope, MarketplaceRead, PublicationScope},
};
use aidash_domain::{
	apps::{AppListing, ListingOrigin, REGISTRY_KIND, is_later},
	marketplace::{
		Version,
		definitions::{key, manifest},
	},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use uuid::Uuid;

/// The largest Listing, as for every other kind. The files are not in it.
const PACKAGE_MAX_BYTES: usize = 1_048_576;

/// Publishes `listing` as a package of the scope's Tenant, shared with that
/// Tenant alone until its owner shares it further. The caller has checked the
/// package's files.
pub async fn publish(
	scope: &mut dyn PublicationScope,
	listing: &AppListing,
	author: &str,
	idempotency_key: Uuid,
	node: &str,
) -> Result<Value> {
	scope.operation(
		"marketplace.publish",
		json!({"kind": REGISTRY_KIND, "package_id": listing.manifest.id}),
		Some(idempotency_key),
	);
	let version = prepare(scope, listing, author, node)?;
	scope
		.require(&scope.package_resource(&version), "marketplace.publish")
		.await?;
	scope.audit_resource(json!({"key":version.key,"repository":version.repository,"owner_tenant":version.owner_tenant,"package_id":version.package_id,"version":version.version,"digest":version.digest,"kind":REGISTRY_KIND}));
	record(
		scope,
		&version,
		key(&(REGISTRY_KIND, listing, author)),
		idempotency_key,
		node,
	)
	.await
}

fn prepare(
	scope: &mut dyn PublicationScope,
	listing: &AppListing,
	author: &str,
	node: &str,
) -> Result<Version> {
	let package = listing.package(author)?;
	let manifest_source = serde_json::to_string(&package)?;
	if manifest_source.len() > PACKAGE_MAX_BYTES {
		return Err(Error::Invalid("the app's manifest exceeds one MiB".into()));
	}
	let source = listing.manifest.reference();
	let tenant = scope.tenant().to_owned();
	Ok(Version {
		key: key(&(node, &tenant, &source.id, &source.version)),
		repository: node.to_owned(),
		owner_tenant: tenant,
		package_id: source.id.clone(),
		version: source.version.clone(),
		kind: REGISTRY_KIND.to_owned(),
		publisher: scope.actor().to_owned(),
		source,
		digest: format!("sha256:{:x}", Sha256::digest(manifest_source.as_bytes())),
		manifest_source,
		dependencies: vec![],
		lineage: BTreeSet::new(),
	})
}

/// The app version `package` for the scope's person to take into their Tenant:
/// they may read and install it, it is not recalled, and its digest is the one
/// they reviewed, when they name one.
pub async fn installable(
	scope: &mut dyn DistributionScope,
	package: &str,
	digest: Option<&str>,
	node: &str,
) -> Result<(Version, AppListing)> {
	scope.operation(
		"marketplace.install",
		json!({"package": package, "digest": digest, "kind": REGISTRY_KIND}),
		None,
	);
	let version = load(scope, package, "marketplace.read").await?;
	readable(scope, &version, node).await?;
	scope
		.require(&scope.package_resource(&version), "marketplace.install")
		.await?;
	if version.kind != REGISTRY_KIND {
		return Err(Error::Invalid(
			"only an app can be taken in as a Tenant App".into(),
		));
	}
	if digest.is_some_and(|digest| digest != version.digest) {
		return Err(Error::Conflict(
			"revision or immutable content changed".into(),
		));
	}
	if let Some(recall) = scope
		.playbook_recall(&version.key, &version.version)
		.await?
	{
		return Err(Error::Invalid(format!(
			"APP_RECALLED: {}@{}: {}",
			version.package_id, version.version, recall.reason
		)));
	}
	let listing = AppListing::from_package(&manifest(&version)?)?;
	Ok((version, listing))
}

/// The latest version of the app behind `origin` that is later than `current`
/// and that the scope's person may take in, apart from the versions `known`
/// already where it is asked.
pub async fn newer(
	scope: &mut dyn MarketplaceRead,
	origin: &ListingOrigin,
	current: &str,
	known: &BTreeSet<&str>,
	node: &str,
) -> Result<Option<Version>> {
	let candidates = scope
		.package_versions(&origin.repository, &origin.owner_tenant, &origin.package_id)
		.await?;
	let mut latest: Option<Version> = None;
	for candidate in candidates {
		if candidate.kind != REGISTRY_KIND
			|| known.contains(candidate.version.as_str())
			|| !is_later(
				latest
					.as_ref()
					.map_or(current, |best| best.version.as_str()),
				&candidate.version,
			) {
			continue;
		}
		let usable = async {
			let resource = scope.package_resource(&candidate);
			scope.require(&resource, "marketplace.read").await?;
			scope.require(&resource, "marketplace.install").await?;
			let tenant = scope.tenant().to_owned();
			distributed(scope, &candidate, &tenant).await?;
			readable(scope, &candidate, node).await?;
			scope
				.playbook_recall(&candidate.key, &candidate.version)
				.await
		}
		.await;
		match usable {
			Ok(None) => latest = Some(candidate),
			Ok(Some(_)) | Err(Error::Forbidden | Error::ForbiddenBecause(_)) => {}
			Err(error) => return Err(error),
		}
	}
	Ok(latest)
}

// Tests: `publication/tests.rs`, which holds the publication fixture.
