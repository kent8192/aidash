//! HTTP handlers for Tenant custom OCI images, inspections, SBOM downloads, and Workspace approvals (ADR 0295).

use super::*;
use crate::{
	database::scope::DatabaseScope,
	inspection::{
		InspectImageOptions, StoredImageEvidence, inspect_image_now, public_sbom_workspace,
	},
	models::{
		PublicImageInspections, TenantImageDecisions, TenantImageInspections,
		TenantInspectionUsage, WorkspaceImageApprovals,
	},
	store::registry::files_of,
};
use aidash_application::{
	images::{InspectionLimits, MonthlyInspectionUsage, NewImage},
	ports::{TenantRepository as _, WorkspaceRepository as _, inspection::FeedInfo},
	tenants::TenantDirectory as _,
};
use aidash_domain::{
	TenantId,
	audit::AuditActor,
	capabilities::Digest,
	custom_image::{
		ImageApproval, ImagePlatform, ImageSource, ImageStatus, TenantImage, Withdrawal,
	},
	dependency_policy::{Decision, FileScan, Finding},
	ids::ConnectionId,
	task::specialist::BaseImage,
};
use chrono::{DateTime, Utc};
use reinhardt::db::orm::Model;
use serde::{Deserialize, Serialize};
use serde_json::{Value, from_value};
use std::collections::{BTreeMap, BTreeSet};
use tokio::io::AsyncReadExt as _;
use uuid::Uuid;

#[derive(Serialize)]
struct OfficialImageView {
	variant: BaseImage,
	reference: String,
	digest: String,
}

#[derive(Serialize)]
struct MonthlyUsageView {
	registrations: u32,
	bytes: u64,
	concurrent: u32,
}

#[derive(Clone, Serialize)]
struct ImageApprovalView {
	workspace_id: WorkspaceId,
	image_id: Uuid,
	digest: String,
	approved_by: IdentityId,
	acknowledged: Vec<String>,
	approved_at: DateTime<Utc>,
}

#[derive(Serialize)]
struct TenantImageView {
	id: Uuid,
	name: String,
	reference: String,
	connection_id: Option<ConnectionId>,
	username: Option<String>,
	digest: Option<String>,
	stored_reference: Option<String>,
	platforms: Vec<ImagePlatform>,
	size_bytes: u64,
	is_public: bool,
	status: String,
	status_reason: Option<String>,
	decision: Option<Decision>,
	high_ids: Vec<String>,
	findings: Vec<Finding>,
	evaluated_at: Option<DateTime<Utc>>,
	valid_until: Option<DateTime<Utc>>,
	withdrawal: Option<Withdrawal>,
	approvals: Vec<ImageApprovalView>,
	registered_by: IdentityId,
	created_at: DateTime<Utc>,
	last_used_at: Option<DateTime<Utc>>,
	removed_at: Option<DateTime<Utc>>,
}

#[derive(Serialize)]
struct TenantImagesView {
	enabled: bool,
	disabled_reason: Option<String>,
	storage_used_bytes: u64,
	storage_quota_bytes: u64,
	limits: InspectionLimits,
	monthly_usage: MonthlyUsageView,
	official: Vec<OfficialImageView>,
	images: Vec<TenantImageView>,
}

#[derive(Serialize)]
struct PlatformInspectionView {
	os: String,
	arch: String,
	sbom_sha256: String,
	sbom_bytes: u64,
	component_count: usize,
	match_count: usize,
	scan: FileScan,
}

#[derive(Serialize)]
struct ImageInspectionView {
	image_id: Uuid,
	digest: Option<String>,
	is_public: bool,
	advisories_version: Option<String>,
	rules_version: Option<String>,
	scan_verdict: Option<String>,
	matched_at: Option<DateTime<Utc>>,
	scanned_at: Option<DateTime<Utc>>,
	advisories: Option<FeedInfo>,
	rules: Option<FeedInfo>,
	platforms: Vec<PlatformInspectionView>,
	decision: Option<Decision>,
	findings: Vec<Finding>,
	high_ids: Vec<String>,
	evaluated_at: Option<DateTime<Utc>>,
	valid_until: Option<DateTime<Utc>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ApproveImage {
	digest: String,
	#[serde(default)]
	acknowledge: BTreeSet<String>,
}

fn digest_of_reference(reference: &str) -> String {
	reference
		.split_once("@sha256:")
		.map(|(_, hex)| format!("sha256:{hex}"))
		.unwrap_or_else(|| reference.to_owned())
}

fn status_parts(status: &ImageStatus) -> (String, Option<String>) {
	match status {
		ImageStatus::Importing => ("importing".into(), None),
		ImageStatus::Held { reason } => ("held".into(), Some(reason.as_str().into())),
		ImageStatus::Inspecting => ("inspecting".into(), None),
		ImageStatus::Ready => ("ready".into(), None),
		ImageStatus::Rejected { reason } => ("rejected".into(), Some(reason.clone())),
		ImageStatus::Failed { reason } => ("failed".into(), Some(reason.clone())),
	}
}

fn build_image_view(
	image: &TenantImage,
	withdrawn_digests: &BTreeMap<String, Withdrawal>,
	findings_by_image: &BTreeMap<(Uuid, String), Vec<Finding>>,
	approvals_by_image: &BTreeMap<Uuid, Vec<ImageApprovalView>>,
) -> TenantImageView {
	let ImageSource::Registry {
		reference,
		connection_id,
		username,
	} = &image.source;
	let (status, status_reason) = status_parts(&image.status);
	let mut withdrawal = image.withdrawal.clone();
	for candidate in image.digest.iter().chain(
		image
			.stored_reference
			.as_deref()
			.map(digest_of_reference)
			.iter(),
	) {
		if let Some(dep) = withdrawn_digests.get(candidate)
			&& withdrawal.is_none()
		{
			withdrawal = Some(dep.clone());
		}
	}
	let findings = image
		.digest
		.as_ref()
		.and_then(|d| findings_by_image.get(&(image.id, d.clone())))
		.cloned()
		.unwrap_or_default();
	let (decision, high_ids, valid_until) = match &image.decision {
		Some(d) => (
			Some(d.decision),
			d.high_ids.iter().cloned().collect(),
			Some(d.valid_until),
		),
		None => (None, Vec::new(), None),
	};
	TenantImageView {
		id: image.id,
		name: image.name.as_str().to_owned(),
		reference: reference.clone(),
		connection_id: *connection_id,
		username: username.clone(),
		digest: image.digest.clone(),
		stored_reference: image.stored_reference.clone(),
		platforms: image.platforms.clone(),
		size_bytes: image.size_bytes,
		is_public: image.is_public,
		status,
		status_reason,
		decision,
		high_ids,
		findings,
		evaluated_at: image.evaluated_at,
		valid_until,
		withdrawal,
		approvals: approvals_by_image
			.get(&image.id)
			.cloned()
			.unwrap_or_default(),
		registered_by: image.registered_by,
		created_at: image.created_at,
		last_used_at: image.last_used_at,
		removed_at: image.removed_at,
	}
}

async fn load_findings_for_tenant(
	store: &Store,
	outside: &mut OutsideTx,
	tenant: TenantId,
) -> Result<BTreeMap<(Uuid, String), Vec<Finding>>> {
	let rows = store
		.look_at_tenant(outside, tenant, async |tx| {
			Ok(TenantImageDecisions::objects()
				.filter(TenantImageDecisions::field_tenant_id().eq(tenant.get()))
				.all_with_executor(tx)
				.await?)
		})
		.await?;
	let mut map = BTreeMap::new();
	for row in rows {
		let findings: Vec<Finding> = from_value(row.findings).unwrap_or_default();
		map.insert((row.image_id, row.digest), findings);
	}
	Ok(map)
}

async fn load_visible_approvals(
	store: &Store,
	outside: &mut OutsideTx,
	person: IdentityId,
	tenant: TenantId,
	filter_image: Option<Uuid>,
) -> Result<BTreeMap<Uuid, Vec<ImageApprovalView>>> {
	// Only inspect Workspaces the caller actually belongs to, preserving Restricted Workspace privacy.
	let workspaces = store.tenant_workspaces(outside, tenant, person).await?;
	let mut by_image: BTreeMap<Uuid, Vec<ImageApprovalView>> = BTreeMap::new();
	for (ws, is_member) in workspaces {
		if !is_member {
			continue;
		}
		let rows = store
			.look(outside, ws.id, async |tx, _| {
				let mut query = WorkspaceImageApprovals::objects()
					.filter(WorkspaceImageApprovals::field_workspace_id().eq(ws.id.get()));
				if let Some(image_id) = filter_image {
					query = query.filter(WorkspaceImageApprovals::field_image_id().eq(image_id));
				}
				Ok(query.all_with_executor(tx).await?)
			})
			.await?;
		for row in rows {
			if row.withdrawn_at.is_some() {
				continue;
			}
			let acknowledged: Vec<String> = from_value(row.acknowledged).unwrap_or_default();
			by_image
				.entry(row.image_id)
				.or_default()
				.push(ImageApprovalView {
					workspace_id: row.workspace_id.into(),
					image_id: row.image_id,
					digest: row.digest,
					approved_by: row.approved_by.into(),
					acknowledged,
					approved_at: row.approved_at,
				});
		}
	}
	Ok(by_image)
}

async fn load_single_view(
	store: &Store,
	outside: &mut OutsideTx,
	person: IdentityId,
	tenant: TenantId,
	image_id: Uuid,
) -> Result<TenantImageView> {
	let (image, withdrawn_digests) = store
		.read_tenant(outside, tenant, move |state, _| {
			state.access(person)?;
			let img = state
				.registry
				.images
				.get(&image_id)
				.cloned()
				.ok_or_else(|| aidash_application::Error::NotFound("Image".into()))?;
			Ok((img, state.registry.withdrawn_digests.clone()))
		})
		.await?;
	let findings = load_findings_for_tenant(store, outside, tenant).await?;
	let approvals = load_visible_approvals(store, outside, person, tenant, Some(image_id)).await?;
	Ok(build_image_view(
		&image,
		&withdrawn_digests,
		&findings,
		&approvals,
	))
}

async fn load_inspection_row(
	store: &Store,
	outside: &mut OutsideTx,
	tenant: TenantId,
	digest: &str,
	is_public: bool,
) -> Result<
	Option<(
		Option<String>,
		Option<String>,
		String,
		Value,
		Value,
		Option<DateTime<Utc>>,
		Option<DateTime<Utc>>,
	)>,
> {
	let digest_owned = digest.to_owned();
	if is_public {
		store
			.pool
			.atomic_read_only_with(outside, &DatabaseScope::Global, async |tx| {
				let row = PublicImageInspections::objects()
					.filter(PublicImageInspections::field_digest().eq(digest_owned))
					.all_with_executor(tx)
					.await?
					.pop();
				Ok(row.map(|r| {
					(
						r.advisories_version,
						r.rules_version,
						r.scan_verdict,
						r.evidence,
						r.sbom_keys,
						r.matched_at,
						r.scanned_at,
					)
				}))
			})
			.await
	} else {
		Ok(store
			.look_at_tenant(outside, tenant, async |tx| {
				let row = TenantImageInspections::objects()
					.filter(TenantImageInspections::field_tenant_id().eq(tenant.get()))
					.filter(TenantImageInspections::field_digest().eq(digest_owned))
					.all_with_executor(tx)
					.await?
					.pop();
				Ok(row.map(|r| {
					(
						r.advisories_version,
						r.rules_version,
						r.scan_verdict,
						r.evidence,
						r.sbom_keys,
						r.matched_at,
						r.scanned_at,
					)
				}))
			})
			.await?)
	}
}

pub(super) async fn handle_tenant(
	store: &Store,
	outside: &mut OutsideTx,
	person: IdentityId,
	tenant: TenantId,
	path: &[&str],
	req: &Request,
) -> Result<Reply> {
	match (req.method.as_str(), path) {
		("GET", ["images"]) => {
			let (
				enabled,
				disabled_reason,
				storage_used_bytes,
				storage_quota_bytes,
				official,
				images,
				withdrawn_digests,
				concurrent,
				now,
			) = store
				.read_tenant(outside, tenant, move |state, now| {
					state.access(person)?;
					let policy_enabled = state.registry.dependencies.deployment.custom_images;
					let (enabled, disabled_reason) = if !policy_enabled {
						(
							false,
							Some(
								"Custom images are disabled by the Deployment dependency policy"
									.into(),
							),
						)
					} else {
						match &state.registry.image_settings.enabled {
							Ok(()) => (true, None),
							Err(reason) => (false, Some(reason.clone())),
						}
					};
					let mut official = Vec::new();
					for (variant, reference) in &state.registry.image_settings.official {
						official.push(OfficialImageView {
							variant: *variant,
							reference: reference.clone(),
							digest: digest_of_reference(reference),
						});
					}
					if !state
						.registry
						.image_settings
						.official
						.contains_key(&BaseImage::Base)
						&& let Some(default_ref) = &state.registry.image_settings.default_official
					{
						official.insert(
							0,
							OfficialImageView {
								variant: BaseImage::Base,
								reference: default_ref.clone(),
								digest: digest_of_reference(default_ref),
							},
						);
					}
					let concurrent = state
						.registry
						.images
						.values()
						.filter(|img| {
							img.removed_at.is_none()
								&& matches!(
									img.status,
									ImageStatus::Importing | ImageStatus::Inspecting
								)
						})
						.count() as u32;
					let mut list: Vec<TenantImage> = state
						.registry
						.images
						.values()
						.filter(|img| img.removed_at.is_none())
						.cloned()
						.collect();
					list.sort_by_key(|b| std::cmp::Reverse(b.created_at));
					Ok((
						enabled,
						disabled_reason,
						state.storage_used_bytes,
						state.registry.image_settings.storage_quota_bytes,
						official,
						list,
						state.registry.withdrawn_digests.clone(),
						concurrent,
						now,
					))
				})
				.await?;
			let month_key = now.format("%Y-%m").to_string();
			let usage_row = store
				.look_at_tenant(outside, tenant, async |tx| {
					Ok(TenantInspectionUsage::objects()
						.filter(TenantInspectionUsage::field_tenant_id().eq(tenant.get()))
						.filter(TenantInspectionUsage::field_month().eq(month_key))
						.all_with_executor(tx)
						.await?
						.pop())
				})
				.await?;
			let monthly_usage = MonthlyInspectionUsage {
				registrations: usage_row
					.as_ref()
					.map_or(0, |r| r.registrations.max(0) as u32),
				bytes: usage_row.as_ref().map_or(0, |r| r.bytes.max(0) as u64),
				concurrent,
			};
			let limits = store
				.runner
				.as_ref()
				.map(|r| r.inspection_limits())
				.unwrap_or_default();
			let findings = load_findings_for_tenant(store, outside, tenant).await?;
			let approvals = load_visible_approvals(store, outside, person, tenant, None).await?;
			let views = images
				.iter()
				.map(|img| build_image_view(img, &withdrawn_digests, &findings, &approvals))
				.collect();
			Reply::json(TenantImagesView {
				enabled,
				disabled_reason,
				storage_used_bytes,
				storage_quota_bytes,
				limits,
				monthly_usage: MonthlyUsageView {
					registrations: monthly_usage.registrations,
					bytes: monthly_usage.bytes,
					concurrent: monthly_usage.concurrent,
				},
				official,
				images: views,
			})
		}
		("POST", ["images"]) => {
			let body: NewImage = serde_json::from_slice(&req.body)?;
			let id = store
				.transact_tenant(outside, tenant, move |state, now| {
					state.register_image(
						person,
						body,
						AuditActor::Person {
							identity_id: person,
							name: None,
						},
						now,
					)
				})
				.await?;
			Reply::json(load_single_view(store, outside, person, tenant, id).await?)
		}
		("GET", ["images", raw_id]) => {
			let id: Uuid = raw_id
				.parse()
				.map_err(|_| Error::Invalid("Invalid image ID".into()))?;
			Reply::json(load_single_view(store, outside, person, tenant, id).await?)
		}
		("DELETE", ["images", raw_id]) => {
			let id: Uuid = raw_id
				.parse()
				.map_err(|_| Error::Invalid("Invalid image ID".into()))?;
			store
				.transact_tenant(outside, tenant, move |state, now| {
					state.remove_image(
						person,
						id,
						AuditActor::Person {
							identity_id: person,
							name: None,
						},
						now,
					)
				})
				.await?;
			store.settle_tenant(outside, tenant).await?;
			Ok(Reply::empty(StatusCode::NO_CONTENT))
		}
		("POST", ["images", raw_id, "retry"]) => {
			let id: Uuid = raw_id
				.parse()
				.map_err(|_| Error::Invalid("Invalid image ID".into()))?;
			store
				.transact_tenant(outside, tenant, move |state, now| {
					state.retry_image(
						person,
						id,
						AuditActor::Person {
							identity_id: person,
							name: None,
						},
						now,
					)
				})
				.await?;
			Reply::json(load_single_view(store, outside, person, tenant, id).await?)
		}
		("GET", ["images", raw_id, "inspection"]) => {
			let id: Uuid = raw_id
				.parse()
				.map_err(|_| Error::Invalid("Invalid image ID".into()))?;
			let image = store
				.read_tenant(outside, tenant, move |state, _| {
					state.access(person)?;
					state
						.registry
						.images
						.get(&id)
						.cloned()
						.ok_or_else(|| aidash_application::Error::NotFound("Image".into()))
				})
				.await?;
			let findings_map = load_findings_for_tenant(store, outside, tenant).await?;
			let findings = image
				.digest
				.as_ref()
				.and_then(|d| findings_map.get(&(id, d.clone())))
				.cloned()
				.unwrap_or_default();
			let row = if let Some(digest) = &image.digest {
				load_inspection_row(store, outside, tenant, digest, image.is_public).await?
			} else {
				None
			};
			let (
				advisories_version,
				rules_version,
				scan_verdict,
				matched_at,
				scanned_at,
				advisories,
				rules,
				platforms,
			) = match row {
				Some((adv_v, rules_v, verdict, ev_json, _sboms, matched, scanned)) => {
					let stored: Option<StoredImageEvidence> = from_value(ev_json).ok();
					let (adv, rules, plats) = match stored {
						Some(s) => (
							s.advisories,
							s.rules,
							s.platforms
								.into_iter()
								.map(|p| PlatformInspectionView {
									os: p.os,
									arch: p.arch,
									sbom_sha256: p.sbom_sha256,
									sbom_bytes: p.sbom_bytes,
									component_count: p.components.len(),
									match_count: p.matches.len(),
									scan: p.scan,
								})
								.collect(),
						),
						None => (None, None, Vec::new()),
					};
					(
						adv_v,
						rules_v,
						Some(verdict),
						matched,
						scanned,
						adv,
						rules,
						plats,
					)
				}
				None => (None, None, None, None, None, None, None, Vec::new()),
			};
			let (decision, high_ids, valid_until) = match &image.decision {
				Some(d) => (
					Some(d.decision),
					d.high_ids.iter().cloned().collect(),
					Some(d.valid_until),
				),
				None => (None, Vec::new(), None),
			};
			Reply::json(ImageInspectionView {
				image_id: id,
				digest: image.digest,
				is_public: image.is_public,
				advisories_version,
				rules_version,
				scan_verdict,
				matched_at,
				scanned_at,
				advisories,
				rules,
				platforms,
				decision,
				findings,
				high_ids,
				evaluated_at: image.evaluated_at,
				valid_until,
			})
		}
		("GET", ["images", raw_id, "sbom"]) => {
			let id: Uuid = raw_id
				.parse()
				.map_err(|_| Error::Invalid("Invalid image ID".into()))?;
			let image = store
				.read_tenant(outside, tenant, move |state, _| {
					state.access(person)?;
					state
						.registry
						.images
						.get(&id)
						.cloned()
						.ok_or_else(|| aidash_application::Error::NotFound("Image".into()))
				})
				.await?;
			let digest = image
				.digest
				.as_deref()
				.ok_or_else(|| Error::NotFound("Image SBOM".into()))?;
			let Some((_, _, _, _, sbom_keys_val, _, _)) =
				load_inspection_row(store, outside, tenant, digest, image.is_public).await?
			else {
				return Err(Error::NotFound("Image SBOM".into()));
			};
			let sbom_keys: BTreeMap<String, String> = from_value(sbom_keys_val).unwrap_or_default();
			let key = match req.query.get("platform").filter(|s| !s.is_empty()) {
				Some(plat) => sbom_keys
					.get(plat)
					.ok_or_else(|| Error::NotFound(format!("SBOM for platform {plat}")))?,
				None => sbom_keys
					.values()
					.next()
					.ok_or_else(|| Error::NotFound("Image SBOM".into()))?,
			};
			let ws_scope = if image.is_public {
				public_sbom_workspace()
			} else {
				files_of(tenant)
			};
			let blob_digest: Digest = key
				.strip_prefix("sha256:")
				.unwrap_or(key)
				.parse()
				.map_err(|_| Error::Internal("Invalid stored SBOM digest".into()))?;
			let bytes = outside
				.exclusive(async || {
					let Some(mut reader) = store.blobs.get(ws_scope, blob_digest, None).await?
					else {
						return Err(aidash_application::Error::NotFound("Image SBOM".into()));
					};
					let mut buf = Vec::new();
					reader
						.read_to_end(&mut buf)
						.await
						.map_err(|e| aidash_application::Error::Internal(e.to_string()))?;
					Ok(buf)
				})
				.await?;
			let mut reply = Reply::empty(StatusCode::OK);
			reply.body = bytes.into();
			reply.headers.insert(
				"content-type",
				http::HeaderValue::from_static("application/json"),
			);
			Ok(reply)
		}
		("POST", ["images", raw_id, "recheck"]) => {
			let id: Uuid = raw_id
				.parse()
				.map_err(|_| Error::Invalid("Invalid image ID".into()))?;
			store
				.read_tenant(outside, tenant, move |state, _| {
					state.access(person)?.require_administrator(tenant)?;
					if !state.registry.images.contains_key(&id) {
						return Err(aidash_application::Error::NotFound("Image".into()));
					}
					Ok(())
				})
				.await?;
			let inspector = store
				.inspector
				.clone()
				.ok_or_else(|| Error::Unavailable("Image inspector is not configured".into()))?;
			let registry = store.image_registry.clone().ok_or_else(|| {
				Error::Unavailable("Custom image registry is not configured".into())
			})?;
			inspect_image_now(
				store,
				outside,
				inspector.as_ref(),
				registry,
				tenant,
				id,
				InspectImageOptions {
					priority: 1,
					force: true,
				},
			)
			.await?;
			Reply::json(load_single_view(store, outside, person, tenant, id).await?)
		}
		_ => Err(absent()),
	}
}

pub(super) async fn handle_workspace(
	store: &Store,
	outside: &mut OutsideTx,
	by: &Actor,
	ws: WorkspaceId,
	path: &[&str],
	req: &Request,
) -> Result<Reply> {
	match (req.method.as_str(), path) {
		("GET", ["images"]) => {
			let images = store
				.read_workspace(outside, ws, move |state, now| {
					state.access(by.person)?;
					Ok(state.selectable_images(now))
				})
				.await?;
			Reply::json(serde_json::json!({ "images": images }))
		}
		("PUT", ["images", raw_id, "approval"]) => {
			if by.run.is_some() || by.script.is_some() {
				return Err(denied());
			}
			let id: Uuid = raw_id
				.parse()
				.map_err(|_| Error::Invalid("Invalid image ID".into()))?;
			let body: ApproveImage = serde_json::from_slice(&req.body)?;
			let person = by.person;
			let approval: ImageApproval = store
				.transact(outside, ws, move |state, now| {
					state.approve_image(
						person,
						id,
						&body.digest,
						body.acknowledge,
						AuditActor::Person {
							identity_id: person,
							name: None,
						},
						now,
					)
				})
				.await?;
			Reply::json(ImageApprovalView {
				workspace_id: approval.workspace_id,
				image_id: approval.image_id,
				digest: approval.digest,
				approved_by: approval.approved_by,
				acknowledged: approval.acknowledged.into_iter().collect(),
				approved_at: approval.approved_at,
			})
		}
		("DELETE", ["images", raw_id, "approval"]) => {
			if by.run.is_some() || by.script.is_some() {
				return Err(denied());
			}
			let id: Uuid = raw_id
				.parse()
				.map_err(|_| Error::Invalid("Invalid image ID".into()))?;
			let person = by.person;
			store
				.transact(outside, ws, move |state, now| {
					state.withdraw_image_approval(
						person,
						id,
						AuditActor::Person {
							identity_id: person,
							name: None,
						},
						now,
					)
				})
				.await?;
			Ok(Reply::empty(StatusCode::NO_CONTENT))
		}
		_ => Err(absent()),
	}
}
