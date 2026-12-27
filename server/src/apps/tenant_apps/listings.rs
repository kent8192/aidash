//! Tenant Apps and the Marketplace (#1658 d34, d35, d41, d42): publishing an app
//! version as a Listing, taking one into the Tenant's Registry, recalling one,
//! and following the app a customized app came from.
use super::{
	builtins::{self, BuiltinAppPackage},
	pod_runtime,
	repository::{self, StoredAppVersion},
	service::{
		self, MarketplacePackageBundle, TenantAppSummaryDto, TenantAppsError, TenantAppsResult,
		check_package,
	},
};
use crate::{
	Error, Result,
	apps::marketplace::{
		repositories::{
			app_packages::{self, PublishedApp},
			playbook_recalls,
		},
		services::{
			management::{with_handoff, with_handoff_meta},
			storage,
		},
	},
	authorization::{access::Access, identity::SubjectIdentity},
	bootstrap::{marketplace_distribution_scope, marketplace_publication_scope},
	federation::Federation,
};
use aidash_application::{
	OutsideTx,
	marketplace::{apps, management, playbooks::recall_reason},
	ports::marketplace::{MarketplaceRead as _, PlaybookRecall},
};
use aidash_domain::{
	apps::{
		AppListing, AppManifest, AppSource, Conflict, ListingOrigin, MANIFEST_FILE, files_digest,
		is_later, merge_upstream, parse_lineage, refuse_manifest_secrets, refuse_secrets,
		same_place,
	},
	marketplace::{Summary, Version, definitions::manifest},
	registry::EntityRef,
};
use chrono::{DateTime, Utc};
use reinhardt::{Response, Validate};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeMap;
use uuid::Uuid;

/// The most Listings one search returns.
const LISTINGS_MAX: usize = 50;

/// How a person publishes one of the Tenant's app versions.
#[derive(Debug, Clone, Deserialize, JsonSchema, Validate)]
#[serde(deny_unknown_fields)]
pub struct PublishAppRequest {
	#[validate(length(min = 1, max = 256))]
	pub author: String,
	/// Whether a Tenant that takes the app in may customize it.
	#[serde(default)]
	pub customizable: bool,
	pub idempotency_key: Uuid,
}

/// The published version and the digest others review.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct PublishedAppDto {
	pub key: String,
	pub digest: String,
}

#[derive(Debug, Clone, Deserialize, JsonSchema, Validate)]
#[serde(deny_unknown_fields)]
pub struct TakeInAppRequest {
	/// The digest of the version the person reviewed.
	#[validate(length(min = 1, max = 128))]
	pub digest: String,
}

/// A newer version of the app a customized app came from (#1658 d42).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct UpstreamUpdateDto {
	pub app_id: String,
	/// The version the customized app was made from.
	pub from: String,
	pub latest: String,
	/// The Listing that offers it, when it is not in the Registry yet.
	pub listing: Option<String>,
	/// Whether the newer version may be merged: a Listing can stop allowing
	/// customization.
	pub mergeable: bool,
}

/// The app a customized version came from.
pub(super) struct Lineage {
	/// `<app id>@<version>`.
	pub from: String,
	/// The original's files when the Registry does not keep them.
	pub base_files: BTreeMap<String, String>,
}

/// The greatest version by number.
fn greatest<'a>(
	versions: impl IntoIterator<Item = &'a StoredAppVersion>,
) -> Option<&'a StoredAppVersion> {
	versions.into_iter().reduce(|best, next| {
		if is_later(&best.manifest.version, &next.manifest.version) {
			next
		} else {
			best
		}
	})
}

/// The greatest version by number that is not withdrawn.
pub(super) fn newest<'a>(
	versions: impl IntoIterator<Item = &'a StoredAppVersion>,
) -> Option<&'a StoredAppVersion> {
	greatest(versions.into_iter().filter(|version| !version.withdrawn))
}

/// Publishes a version of the Tenant's own app, shared with the Tenant alone
/// until its owner shares it further.
pub(crate) async fn publish(
	outside: &mut OutsideTx,
	f: &Federation,
	identity: &SubjectIdentity,
	app_id: &str,
	version: &str,
	input: PublishAppRequest,
) -> Result<Response> {
	with_handoff(outside, &f.store, identity, true, async |access| {
		let tenant = access.identity.tenant.clone();
		let resource = access.resource(
			"registry",
			format!("app/{app_id}@{version}"),
			json!({ "kind": "app", "id": app_id, "version": version, "source": "marketplace" }),
		);
		access.require(&resource, "registry.export").await?;
		let stored = repository::get_app_version(access.tx.native_mut(), &tenant, app_id, version)
			.await?
			.ok_or_else(|| {
				Error::NotFound(format!("app version '{app_id}@{version}' not found"))
			})?;
		require_publishable(&stored)?;
		check_package(
			&stored.manifest,
			&stored.package_files,
			&builtins::default_cdn_allowlist(),
			AppSource::Marketplace,
		)?;
		refuse_secrets(&stored.package_files)?;
		refuse_manifest_secrets(&stored.manifest)?;
		let listing = AppListing {
			files_digest: files_digest(&stored.package_files)?,
			customizable: input.customizable,
			manifest: stored.manifest,
		};
		let published = apps::publish(
			&mut marketplace_publication_scope(&f.store, access),
			&listing,
			&input.author,
			input.idempotency_key,
			f.store.deployment.as_str(),
		)
		.await?;
		let key = published["key"]
			.as_str()
			.ok_or_else(|| Error::Internal("a published app has no key".into()))?;
		app_packages::insert(access.tx.native_mut(), key, &stored.package_files).await?;
		Ok(published)
	})
	.await
}

fn require_publishable(stored: &StoredAppVersion) -> Result<()> {
	let refuse = |why: &str| {
		Err(Error::Invalid(format!(
			"'{}@{}' cannot be published: {why}",
			stored.manifest.id, stored.manifest.version
		)))
	};
	if stored.withdrawn {
		return refuse("it is withdrawn");
	}
	if stored.listing.is_some() {
		return refuse("it came from the Marketplace");
	}
	if stored.customized_from.is_some() {
		return refuse("it is customized from another app");
	}
	if stored.package_files.is_empty() {
		return refuse("its package files were not kept");
	}
	Ok(())
}

/// A version the person may take in now, with its files.
async fn offered(
	f: &Federation,
	access: &mut Access,
	key: &str,
	digest: Option<&str>,
) -> Result<(Version, AppListing, BTreeMap<String, String>)> {
	let (version, listing) = apps::installable(
		&mut marketplace_distribution_scope(access),
		key,
		digest,
		f.store.deployment.as_str(),
	)
	.await?;
	let files = app_packages::read(access.tx.native_mut(), key).await?;
	if files_digest(&files)? != listing.files_digest {
		return Err(Error::Conflict(
			"the app's files do not match its Listing".into(),
		));
	}
	Ok((version, listing, files))
}

/// Rechecks a Listing in the transaction that stores its app version, so a
/// Recall or a closed audience since the first check still counts.
pub(super) async fn recheck(
	f: &Federation,
	access: &mut Access,
	origin: &ListingOrigin,
) -> Result<()> {
	storage::lock(access.tx.native_mut(), false).await?;
	apps::installable(
		&mut marketplace_distribution_scope(access),
		&origin.key,
		None,
		f.store.deployment.as_str(),
	)
	.await?;
	Ok(())
}

/// Takes a Listing into the Registry as an app version that still needs its
/// approval. `expected` refuses a Listing of another app or version.
pub(crate) async fn take_in(
	outside: &mut OutsideTx,
	f: &Federation,
	identity: &SubjectIdentity,
	builtins: &[BuiltinAppPackage],
	key: &str,
	digest: Option<&str>,
	expected: Option<&EntityRef>,
) -> TenantAppsResult<TenantAppSummaryDto> {
	let (_, found) = with_handoff_meta(outside, &f.store, identity, false, async |access| {
		let found = offered(f, access, key, digest).await?;
		let taken = found.1.manifest.reference();
		if expected.is_some_and(|expected| *expected != taken) {
			return Err(Error::Invalid(format!(
				"the Listing offers '{}@{}'",
				taken.id, taken.version
			)));
		}
		Ok((json!({ "key": key }), Some(found)))
	})
	.await?;
	let (version, listing, files) =
		found.ok_or_else(|| Error::Internal("a reviewed Listing was lost".into()))?;
	service::store_app_package(
		outside,
		f,
		identity,
		builtins,
		&builtins::default_cdn_allowlist(),
		MarketplacePackageBundle {
			manifest: listing.manifest,
			files,
			customized_from: None,
		},
		Some(ListingOrigin::of(&version, listing.customizable)),
	)
	.await
}

/// The Listings of apps the person may take in.
pub(super) async fn search(
	outside: &mut OutsideTx,
	f: &Federation,
	identity: &SubjectIdentity,
	query: &str,
) -> Result<Vec<Summary>> {
	let (_, found) = with_handoff_meta(outside, &f.store, identity, false, async |access| {
		let mut found = management::browse(
			&mut marketplace_distribution_scope(access),
			&management::BrowseQuery {
				q: query.to_owned(),
				kind: Some(aidash_domain::apps::REGISTRY_KIND.to_owned()),
				offset: 0,
				limit: LISTINGS_MAX,
			},
			f.store.deployment.as_str(),
		)
		.await?;
		found.retain(|listing| listing.actions.iter().any(|action| action == "install"));
		Ok((json!({ "found": found.len() }), Some(found)))
	})
	.await?;
	Ok(found.unwrap_or_default())
}

/// Refuses a version whose app id belongs to another place.
pub(super) fn require_same_place(
	versions: &[StoredAppVersion],
	app_id: &str,
	listing: Option<&ListingOrigin>,
) -> TenantAppsResult<()> {
	if versions
		.iter()
		.all(|version| same_place(version.listing.as_ref(), listing))
	{
		return Ok(());
	}
	Err(TenantAppsError::conflict(
		"APP_ID_TAKEN",
		match listing {
			Some(_) => format!("this Tenant has another app under the id '{app_id}'"),
			None => format!(
				"'{app_id}' came from the Marketplace; customize it under an app id of its own"
			),
		},
	))
}

fn not_customizable(app_id: &str, version: &str) -> TenantAppsError {
	TenantAppsError::invalid(
		"NOT_CUSTOMIZABLE",
		format!("the Listing of '{app_id}@{version}' does not allow customization"),
	)
}

/// Refuses a Listing that does not allow customization (#1658 d41).
pub(super) fn require_customizable(stored: &StoredAppVersion) -> TenantAppsResult<()> {
	match &stored.listing {
		Some(listing) if !listing.customizable => Err(not_customizable(
			&stored.manifest.id,
			&stored.manifest.version,
		)),
		_ => Ok(()),
	}
}

/// Refuses to start another app from a withdrawn version, a recalled one
/// included, or from one whose Listing does not allow it.
pub(super) fn require_original(stored: &StoredAppVersion) -> TenantAppsResult<()> {
	if stored.withdrawn {
		return Err(TenantAppsError::conflict(
			"ORIGINAL_WITHDRAWN",
			format!(
				"'{}@{}' is withdrawn; start from another version",
				stored.manifest.id, stored.manifest.version
			),
		));
	}
	require_customizable(stored)
}

/// The app a new version of `app_id` came from: the one it names, or the one
/// its earlier versions came from. `versions` are the earlier ones.
pub(super) async fn lineage(
	f: &Federation,
	access: &mut Access,
	builtins: &[BuiltinAppPackage],
	versions: &[StoredAppVersion],
	app_id: &str,
	named: Option<&str>,
) -> TenantAppsResult<Option<Lineage>> {
	// A withdrawn version still says where the app came from.
	let inherited = greatest(versions).and_then(|version| {
		version.customized_from.as_ref().map(|from| Lineage {
			from: from.clone(),
			base_files: version.base_files.clone(),
		})
	});
	let Some(named) = named.map(str::trim).filter(|named| !named.is_empty()) else {
		return Ok(inherited);
	};
	let (from_id, from_version) = parse_lineage(named).map_err(Error::from)?;
	// A new version of the same app is no derivation.
	if from_id == app_id || inherited.as_ref().is_some_and(|known| known.from == named) {
		return Ok(inherited);
	}
	if let Some(builtin) = builtins::find_builtin(builtins, from_id) {
		if builtin.manifest.version != from_version {
			return Err(TenantAppsError::conflict(
				"UPSTREAM_MOVED",
				format!(
					"'{from_id}' is at version '{}' now; start again from it",
					builtin.manifest.version
				),
			));
		}
		return Ok(Some(Lineage {
			from: named.to_owned(),
			base_files: builtin.read_all_files()?,
		}));
	}
	let tenant = access.identity.tenant.clone();
	let known = repository::list_app_versions(access.tx.native_mut(), &tenant, from_id).await?;
	if let Some(original) = known
		.iter()
		.find(|version| version.manifest.version == from_version)
	{
		require_original(original)?;
		return Ok(Some(Lineage {
			from: named.to_owned(),
			base_files: BTreeMap::new(),
		}));
	}
	// A merge can start from a version that only its Listing offers.
	let missing = || {
		Error::NotFound(format!(
			"'{named}' was not found in built-in apps, the Tenant Registry or its Listing"
		))
	};
	let origin = known
		.iter()
		.find_map(|version| version.listing.as_ref())
		.ok_or_else(missing)?;
	storage::lock(access.tx.native_mut(), false).await?;
	let listed = marketplace_distribution_scope(access)
		.package_versions(&origin.repository, &origin.owner_tenant, &origin.package_id)
		.await
		.map_err(Error::from)?
		.into_iter()
		.find(|version| version.version == from_version)
		.ok_or_else(missing)?;
	let (_, listing, base_files) = offered(f, access, &listed.key, None).await?;
	if !listing.customizable {
		return Err(not_customizable(from_id, from_version));
	}
	Ok(Some(Lineage {
		from: named.to_owned(),
		base_files,
	}))
}

/// The newer version of the app `current` came from, if there is one.
async fn upstream_of(
	f: &Federation,
	access: &mut Access,
	builtins: &[BuiltinAppPackage],
	versions: &[StoredAppVersion],
	current: &StoredAppVersion,
) -> Result<Option<UpstreamUpdateDto>> {
	let Some(from) = &current.customized_from else {
		return Ok(None);
	};
	let (app_id, from) = parse_lineage(from)?;
	let update = |latest: &str, listing: Option<String>, mergeable: bool| UpstreamUpdateDto {
		app_id: app_id.to_owned(),
		from: from.to_owned(),
		latest: latest.to_owned(),
		listing,
		mergeable,
	};
	if let Some(builtin) = builtins::find_builtin(builtins, app_id) {
		let latest = &builtin.manifest.version;
		return Ok(is_later(from, latest).then(|| update(latest, None, true)));
	}
	let known: Vec<&StoredAppVersion> = versions
		.iter()
		.filter(|version| version.manifest.id == app_id)
		.collect();
	let registered =
		newest(known.iter().copied()).filter(|version| is_later(from, &version.manifest.version));
	if let Some(origin) = known.iter().find_map(|version| version.listing.as_ref()) {
		storage::lock(access.tx.native_mut(), false).await?;
		let offered = apps::newer(
			&mut marketplace_distribution_scope(access),
			origin,
			registered.map_or(from, |version| &version.manifest.version),
			// A version withdrawn here is not offered again.
			&known
				.iter()
				.map(|version| version.manifest.version.as_str())
				.collect(),
			f.store.deployment.as_str(),
		)
		.await?;
		if let Some(offered) = offered {
			let customizable = AppListing::from_package(&manifest(&offered)?)?.customizable;
			return Ok(Some(update(
				&offered.version,
				Some(offered.key),
				customizable,
			)));
		}
	}
	Ok(registered.map(|latest| {
		let mergeable = require_customizable(latest).is_ok();
		update(&latest.manifest.version, None, mergeable)
	}))
}

/// What a Tenant Administrator is told about the apps customized here, by app
/// id. Everybody else is told nothing.
pub(super) async fn upstream_updates(
	f: &Federation,
	access: &mut Access,
	builtins: &[BuiltinAppPackage],
	versions: &[StoredAppVersion],
) -> Result<BTreeMap<String, UpstreamUpdateDto>> {
	let mut updates = BTreeMap::new();
	let mut by_app: BTreeMap<&str, Vec<&StoredAppVersion>> = BTreeMap::new();
	for version in versions.iter().filter(|v| v.customized_from.is_some()) {
		by_app
			.entry(&version.manifest.id)
			.or_default()
			.push(version);
	}
	if by_app.is_empty() || !service::administers(access).await? {
		return Ok(updates);
	}
	for (app_id, customized) in by_app {
		let Some(current) = newest(customized) else {
			continue;
		};
		if let Some(update) = upstream_of(f, access, builtins, versions, current).await? {
			updates.insert(app_id.to_owned(), update);
		}
	}
	Ok(updates)
}

/// A customized app with the newer version of its original merged in, for the
/// Configurator to finish, check and register as a new version.
#[derive(Debug, Serialize)]
pub(super) struct UpstreamMerge {
	pub customized_from: String,
	pub manifest: AppManifest,
	pub files: BTreeMap<String, String>,
	/// The files taken as the original has them now.
	pub taken: Vec<String>,
	/// The files both changed; `files` keeps the customized side.
	pub conflicts: Vec<Conflict>,
}

/// Merges the newer version of the app `app_id` came from, and stores nothing.
pub(super) async fn merge(
	outside: &mut OutsideTx,
	f: &Federation,
	identity: &SubjectIdentity,
	builtins: &[BuiltinAppPackage],
	app_id: &str,
	version: Option<&str>,
) -> TenantAppsResult<UpstreamMerge> {
	let (current, update, next, base, upstream) =
		service::scoped(outside, f, identity, async |access| {
			service::require_marketplace_install(access).await?;
			let tenant = access.identity.tenant.clone();
			let versions =
				repository::list_all_app_versions(access.tx.native_mut(), &tenant).await?;
			let own: Vec<&StoredAppVersion> = versions
				.iter()
				.filter(|version| version.manifest.id == app_id)
				.collect();
			let current = newest(own.iter().copied())
				.ok_or_else(|| Error::NotFound(format!("app '{app_id}' not found")))?;
			let update = upstream_of(f, access, builtins, &versions, current)
				.await?
				.ok_or_else(|| {
					TenantAppsError::conflict(
						"UPSTREAM_UNCHANGED",
						format!("'{app_id}' has no newer original to merge"),
					)
				})?;
			if !update.mergeable {
				return Err(not_customizable(&update.app_id, &update.latest));
			}
			let next = match version {
				Some(version) => version.to_owned(),
				None => next_patch(own.iter().map(|version| version.manifest.version.as_str()))?,
			};
			let builtin = builtins::find_builtin(builtins, &update.app_id);
			// Without the original's old files, every file it changed is a conflict.
			let base = if current.base_files.is_empty() && builtin.is_none() {
				kept_files(access, &update.app_id, &update.from).await?
			} else {
				current.base_files.clone()
			};
			let upstream = match (builtin, &update.listing) {
				(Some(builtin), _) => builtin.read_all_files()?,
				(None, None) => kept_files(access, &update.app_id, &update.latest).await?,
				(None, Some(listing)) => offered(f, access, listing, None).await?.2,
			};
			Ok((current.clone(), update, next, base, upstream))
		})
		.await?;
	let mut merged = merge_upstream(&base, &current.package_files, &upstream);
	let mut customized = current.manifest;
	customized.version = next;
	let text = serde_json::to_string_pretty(&customized).map_err(Error::from)?;
	merged
		.files
		.insert(MANIFEST_FILE.to_owned(), format!("{text}\n"));
	Ok(UpstreamMerge {
		customized_from: format!("{}@{}", update.app_id, update.latest),
		manifest: customized,
		files: merged.files,
		taken: merged.taken,
		conflicts: merged.conflicts,
	})
}

/// The files the Registry keeps of an app version, or none.
async fn kept_files(
	access: &mut Access,
	app_id: &str,
	version: &str,
) -> Result<BTreeMap<String, String>> {
	let tenant = access.identity.tenant.clone();
	let stored =
		repository::get_app_version(access.tx.native_mut(), &tenant, app_id, version).await?;
	Ok(stored
		.map(|stored| stored.package_files)
		.unwrap_or_default())
}

/// The patch version after the greatest of `versions`.
fn next_patch<'a>(versions: impl Iterator<Item = &'a str>) -> Result<String> {
	let greatest = versions
		.filter_map(|version| semver::Version::parse(version).ok())
		.max()
		.ok_or_else(|| Error::Internal("an app has no semantic version".into()))?;
	Ok(semver::Version::new(greatest.major, greatest.minor, greatest.patch + 1).to_string())
}

/// An app version a Recall withdrew, whose Pod still has to end.
pub(crate) struct RecalledApp {
	tenant: String,
	app_id: String,
	version: String,
}

/// Every Tenant's app version that came from the Listing `key`, and its
/// publisher's own.
async fn holders(
	tx: &mut crate::database::native::Transaction,
	key: &str,
	app: &PublishedApp,
) -> Result<Vec<(String, StoredAppVersion)>> {
	let mut holders = repository::list_versions_of_listing(&mut *tx, key).await?;
	if let Some(source) =
		repository::get_app_version(&mut *tx, &app.owner, &app.app_id, &app.version).await?
	{
		holders.push((app.owner.clone(), source));
	}
	Ok(holders)
}

/// Recalls a published app version: no Tenant can take it in, and every Tenant
/// that did, its publisher included, has it withdrawn. The caller holds a
/// Deployment transaction and ends the Pods with [`stop_recalled`] after it.
pub(crate) async fn recall(
	tx: &mut crate::database::native::Transaction,
	key: &str,
	app: PublishedApp,
	reason: &str,
	recalled_by: &str,
	now: DateTime<Utc>,
) -> Result<(PlaybookRecall, Vec<RecalledApp>)> {
	let reason = recall_reason(reason)?;
	// A take-in holds this lock while it rechecks the Listing.
	storage::lock(&mut *tx, true).await?;
	let (recall, _) = playbook_recalls::record(
		&mut *tx,
		&PlaybookRecall {
			package_id: key.to_owned(),
			version: app.version.clone(),
			reason: reason.to_owned(),
			recalled_at: now,
		},
		recalled_by,
	)
	.await?;
	// Every app is locked before the first one changes, and read again then.
	let apps = holders(&mut *tx, key, &app)
		.await?
		.into_iter()
		.map(|(tenant, version)| (tenant, version.manifest.id));
	repository::lock_apps(&mut *tx, apps, false).await?;
	let holders = holders(&mut *tx, key, &app).await?;
	let shown = format!("Recalled from the Marketplace: {}", recall.reason);
	let mut stopped = Vec::with_capacity(holders.len());
	for (tenant, version) in holders {
		let EntityRef {
			id,
			version: number,
		} = version.manifest.reference();
		if !version.withdrawn {
			service::withdraw_in(&mut *tx, &tenant, version, &shown, now).await?;
		}
		stopped.push(RecalledApp {
			tenant,
			app_id: id,
			version: number,
		});
	}
	Ok((recall, stopped))
}

pub(crate) async fn stop_recalled(
	outside: &mut OutsideTx,
	f: &Federation,
	recalled: &[RecalledApp],
) {
	for app in recalled {
		pod_runtime::withdraw(outside, &f.store, &app.tenant, &app.app_id, &app.version).await;
	}
}
