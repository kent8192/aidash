//! Tenant custom image registration, lifecycle transitions, inspection limits, and scheduling (ADR 0295).

use crate::ports::inspection::InspectorStatus;
use crate::registry::IMAGE_IMPORT;
use crate::tenants::TenantState;
use crate::{Error, Result};
use aidash_domain::TenantKind;
use aidash_domain::audit::{AuditAction, AuditActor, AuditEvent};
use aidash_domain::custom_image::{
	HoldReason, ImageDecisionSummary, ImageName, ImagePlatform, ImageSource, ImageStatus,
	TenantImage, Withdrawal, WithdrawalKind,
};
use aidash_domain::dependency_policy::{Decision, Evaluation};
use aidash_domain::ids::{ConnectionId, IdentityId, WorkspaceId};
use aidash_domain::run_environment::strip_reference_credentials;
use chrono::{DateTime, Duration, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, json};
use std::collections::BTreeSet;
use uuid::Uuid;

/// Per-Tenant monthly and concurrency inspection limits (`contracts.md`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct InspectionLimits {
	/// Maximum new image digest registrations per calendar month (default 20).
	pub registrations_per_month: u32,
	/// Maximum compressed bytes inspected per calendar month (default 200 GiB).
	pub bytes_per_month: u64,
	/// Maximum concurrent inspections per Tenant (default 2).
	pub concurrent: u32,
}

impl Default for InspectionLimits {
	fn default() -> Self {
		Self {
			registrations_per_month: 20,
			bytes_per_month: 200 * 1024 * 1024 * 1024,
			concurrent: 2,
		}
	}
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MonthlyInspectionUsage {
	pub registrations: u32,
	pub bytes: u64,
	pub concurrent: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RegistrationAdmission {
	Admitted,
	Held(HoldReason),
}

/// Evaluate whether a Tenant's new image registration or reactivation can proceed immediately
/// or must be held under monthly volume, registration count, concurrency, or storage quota limits.
/// Emergency reviews (priority 0) bypass this function completely (`IN29`).
pub fn admit_registration(
	usage: MonthlyInspectionUsage,
	limits: InspectionLimits,
	compressed_bytes: u64,
	storage_used_bytes: u64,
	storage_quota_bytes: u64,
) -> Result<RegistrationAdmission> {
	if storage_quota_bytes > 0 {
		if compressed_bytes > storage_quota_bytes {
			return Err(Error::Invalid(format!(
				"Image size ({compressed_bytes} bytes) exceeds the Tenant storage quota ({storage_quota_bytes} bytes)"
			)));
		}
		if storage_used_bytes.saturating_add(compressed_bytes) > storage_quota_bytes {
			return Ok(RegistrationAdmission::Held(HoldReason::StorageQuota));
		}
	}
	if usage.registrations >= limits.registrations_per_month {
		return Ok(RegistrationAdmission::Held(HoldReason::NewDigests));
	}
	if usage.bytes.saturating_add(compressed_bytes) > limits.bytes_per_month {
		return Ok(RegistrationAdmission::Held(HoldReason::MonthlyVolume));
	}
	if usage.concurrent >= limits.concurrent {
		return Ok(RegistrationAdmission::Held(
			HoldReason::ConcurrentInspections,
		));
	}
	Ok(RegistrationAdmission::Admitted)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InspectionNeed {
	Advisories,
	Files,
}

impl InspectionNeed {
	pub const fn as_str(self) -> &'static str {
		match self {
			Self::Advisories => "advisories",
			Self::Files => "files",
		}
	}
}

/// Stored inspection freshness fields consulted by [`next_need`].
#[derive(Clone, Copy, Debug)]
pub struct InspectionFreshness<'a> {
	pub advisories_version: Option<&'a str>,
	pub matched_at: Option<DateTime<Utc>>,
	pub rules_version: Option<&'a str>,
	pub scanned_at: Option<DateTime<Utc>>,
	pub scan_verdict: &'a str,
}

/// Pure scheduling predicate deciding whether an active inspection row needs a rematch
/// (SBOM-only, no bytes) or a file malware rescan (from stored bytes, never source registry).
pub fn next_need(
	freshness: InspectionFreshness<'_>,
	recheck_hours: i64,
	status: &InspectorStatus,
	now: DateTime<Utc>,
) -> Option<InspectionNeed> {
	// Incomplete or missing file scan always needs files immediately.
	if freshness.scan_verdict != "clean" && freshness.scan_verdict != "malware" {
		return Some(InspectionNeed::Files);
	}
	// Changed detection rules coalesce to at most once every 24h so daily ClamAV updates
	// do not thrash active images (`IN7`).
	let rules_changed = freshness.rules_version != Some(status.rules.version.as_str());
	let scan_old_enough = freshness
		.scanned_at
		.is_none_or(|at| now - at >= Duration::hours(24));
	if rules_changed && scan_old_enough {
		return Some(InspectionNeed::Files);
	}
	// Advisory DB update or approaching 24h freshness -> SBOM-only rematch (`IN2`, `IN4`, `IN5`).
	let advisories_changed =
		freshness.advisories_version != Some(status.advisories.version.as_str());
	let match_due = freshness
		.matched_at
		.is_none_or(|at| now - at >= Duration::hours(recheck_hours));
	if advisories_changed || match_due {
		return Some(InspectionNeed::Advisories);
	}
	None
}

/// Whether the inspector's feeds are too old to refresh `matched_at` (`IN.md` §8a).
pub fn feeds_are_stale(status: &InspectorStatus, now: DateTime<Utc>) -> bool {
	now - status.advisories.checked_at > Duration::hours(24)
		|| now - status.rules.checked_at > Duration::hours(24)
		|| now - status.advisories.built_at > Duration::hours(120)
}

/// Request to register a custom OCI image in the Tenant Registry.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NewImage {
	pub name: ImageName,
	pub reference: String,
	#[serde(default)]
	pub connection_id: Option<ConnectionId>,
	#[serde(default)]
	pub username: Option<String>,
	/// Personal Tenant only: automatically approve for these Workspaces once checks finish with Allow.
	#[serde(default)]
	pub approve_for: BTreeSet<WorkspaceId>,
}

/// Extract lowercase host from an OCI reference (e.g. `ghcr.io/org/app:v1` -> `ghcr.io`,
/// `library/alpine:3.20` -> `registry-1.docker.io`).
pub fn registry_host_of_reference(raw: &str) -> Result<String> {
	let clean = strip_reference_credentials(raw);
	let clean = clean
		.strip_prefix("https://")
		.or_else(|| clean.strip_prefix("http://"))
		.unwrap_or(&clean);
	if clean.is_empty()
		|| clean.chars().any(char::is_whitespace)
		|| clean.chars().any(char::is_control)
	{
		return Err(Error::Invalid("Invalid OCI image reference".into()));
	}
	let first = clean.split('/').next().unwrap_or("");
	if clean.contains('/') && (first.contains('.') || first.contains(':') || first == "localhost") {
		let host = first.split(':').next().unwrap_or("").to_ascii_lowercase();
		if host.is_empty() {
			return Err(Error::Invalid(
				"Missing registry host in OCI reference".into(),
			));
		}
		if host == "docker.io" || host == "index.docker.io" {
			return Ok("registry-1.docker.io".into());
		}
		Ok(host)
	} else {
		Ok("registry-1.docker.io".into())
	}
}

impl TenantState {
	/// Register a prebuilt OCI image in the Tenant Registry (`IM11`-`IM25`).
	pub fn register_image(
		&mut self,
		person: IdentityId,
		new: NewImage,
		actor: AuditActor,
		now: DateTime<Utc>,
	) -> Result<Uuid> {
		self.access(person)?.require_administrator(self.tenant.id)?;
		if !self.registry.dependencies.deployment.custom_images {
			return Err(Error::Invalid(
				"Custom images are disabled by the Deployment dependency policy".into(),
			));
		}
		if let Err(reason) = &self.registry.image_settings.enabled {
			return Err(Error::Unavailable(format!(
				"Custom images are disabled here: {reason}"
			)));
		}
		if !new.approve_for.is_empty() {
			if self.tenant.kind != TenantKind::Personal {
				return Err(Error::Invalid(
					"Combined register-and-approve is available only in a Personal Tenant".into(),
				));
			}
			for ws in &new.approve_for {
				self.workspace(*ws)?;
			}
		}
		let clean_ref = strip_reference_credentials(&new.reference);
		let host = registry_host_of_reference(&clean_ref)?;
		if let Some(conn_id) = new.connection_id {
			let conn = self.registry.connection(conn_id)?;
			if !conn.is_active() {
				return Err(Error::Invalid(
					"The selected registry Connection is not active".into(),
				));
			}
			if conn.scope.operations.len() != 1 || !conn.scope.operations.contains(IMAGE_IMPORT) {
				return Err(Error::Invalid(
					"Registry credentials must use a dedicated Connection with operation `image_import` only".into(),
				));
			}
			if !conn.scope.destinations.contains(&host) {
				return Err(Error::Invalid(format!(
					"Connection {} does not include registry host {host} in its destinations",
					conn.name
				)));
			}
		}
		if let Some(user) = &new.username
			&& (user.trim().is_empty() || user.contains(':') || user.chars().any(char::is_control))
		{
			return Err(Error::Invalid("Invalid registry username".into()));
		}

		let id = Uuid::now_v7();
		let image = TenantImage {
			id,
			tenant_id: self.tenant.id,
			name: new.name.clone(),
			source: ImageSource::Registry {
				reference: clean_ref.clone(),
				connection_id: new.connection_id,
				username: new.username,
			},
			digest: None,
			stored_reference: None,
			platforms: Vec::new(),
			size_bytes: 0,
			is_public: false,
			status: ImageStatus::Importing,
			decision: None,
			evaluated_at: None,
			withdrawal: None,
			approve_for: new.approve_for,
			registered_by: person,
			created_at: now,
			last_used_at: None,
			removed_at: None,
			bytes_deleted_at: None,
		};
		let event = AuditEvent::record(
			self.tenant.id,
			None,
			actor,
			AuditAction::ImageRegistered,
			json!({ "kind": "image", "id": id, "name": new.name }),
			Map::from_iter([
				("reference".into(), json!(clean_ref)),
				("registry_host".into(), json!(host)),
			]),
			now,
		)?;
		self.registry.images.insert(id, image);
		self.audit(event);
		Ok(id)
	}

	/// Hold an image registration when monthly or quota limits are reached (`IM41`).
	pub fn hold_image(&mut self, id: Uuid, reason: HoldReason) -> Result<()> {
		let img = self
			.registry
			.images
			.get_mut(&id)
			.ok_or_else(|| Error::NotFound("Image".into()))?;
		img.status = ImageStatus::Held { reason };
		Ok(())
	}

	/// Record successful OCI import into the Deployment registry; transitions to `Inspecting`.
	#[allow(clippy::too_many_arguments)]
	pub fn finish_image_import(
		&mut self,
		id: Uuid,
		digest: String,
		stored_reference: String,
		platforms: Vec<ImagePlatform>,
		size_bytes: u64,
		is_public: bool,
		now: DateTime<Utc>,
	) -> Result<()> {
		let (name, duplicate) = {
			let img = self
				.registry
				.images
				.get(&id)
				.ok_or_else(|| Error::NotFound("Image".into()))?;
			let dup = self.registry.images.values().any(|other| {
				other.id != id
					&& other.removed_at.is_none()
					&& other.name == img.name
					&& other.digest.as_deref() == Some(digest.as_str())
			});
			(img.name.clone(), dup)
		};
		if duplicate {
			return Err(Error::Conflict(format!(
				"Image {name} already has an active version for digest {digest}"
			)));
		}
		let img = self
			.registry
			.images
			.get_mut(&id)
			.ok_or_else(|| Error::NotFound("Image".into()))?;
		img.digest = Some(digest.clone());
		img.stored_reference = Some(stored_reference);
		img.platforms = platforms.clone();
		img.size_bytes = size_bytes;
		img.is_public = is_public;
		img.status = ImageStatus::Inspecting;

		let event = AuditEvent::record(
			self.tenant.id,
			None,
			AuditActor::System {
				name: Some("image-import".into()),
			},
			AuditAction::ImageImported,
			json!({ "kind": "image", "id": id, "name": name, "digest": digest }),
			Map::from_iter([
				("size_bytes".into(), json!(size_bytes)),
				("is_public".into(), json!(is_public)),
				(
					"architectures".into(),
					json!(platforms.iter().map(|p| p.architecture).collect::<Vec<_>>()),
				),
			]),
			now,
		)?;
		self.audit(event);
		Ok(())
	}

	/// Record a permanent import failure or compatibility rejection.
	pub fn fail_image_import(
		&mut self,
		id: Uuid,
		reason: String,
		rejected: bool,
		now: DateTime<Utc>,
	) -> Result<()> {
		let img = self
			.registry
			.images
			.get_mut(&id)
			.ok_or_else(|| Error::NotFound("Image".into()))?;
		let name = img.name.clone();
		img.status = if rejected {
			ImageStatus::Rejected {
				reason: reason.clone(),
			}
		} else {
			ImageStatus::Failed {
				reason: reason.clone(),
			}
		};
		let event = AuditEvent::record(
			self.tenant.id,
			None,
			AuditActor::System {
				name: Some("image-import".into()),
			},
			AuditAction::ImageRejected,
			json!({ "kind": "image", "id": id, "name": name }),
			Map::from_iter([("reason".into(), json!(reason))]),
			now,
		)?;
		self.audit(event);
		Ok(())
	}

	/// Store an inspection evaluation on a custom image.
	/// Returns `true` when malware was detected and Workspaces must immediately settle Runs (`IM26`).
	pub fn record_image_evaluation(
		&mut self,
		id: Uuid,
		evaluation: &Evaluation,
		now: DateTime<Utc>,
	) -> Result<bool> {
		let img = self
			.registry
			.images
			.get_mut(&id)
			.ok_or_else(|| Error::NotFound("Image".into()))?;
		let summary = ImageDecisionSummary::from(evaluation);
		let digest = img.digest.clone();
		let name = img.name.clone();
		let mut needs_settle = false;

		match evaluation.decision {
			Decision::RejectMalware => {
				img.status = ImageStatus::Rejected {
					reason: "Malware detected".into(),
				};
				img.withdrawal = Some(Withdrawal {
					kind: WithdrawalKind::Malware,
					reason: "Malware detected during inspection".into(),
					at: now,
					grace_until: None,
					successor_digest: None,
				});
				needs_settle = true;
			}
			Decision::Allow | Decision::ApprovalRequired | Decision::Block => {
				if matches!(img.status, ImageStatus::Inspecting | ImageStatus::Ready) {
					img.status = ImageStatus::Ready;
				}
			}
		}
		img.decision = Some(summary);
		img.evaluated_at = Some(now);

		let event = AuditEvent::record(
			self.tenant.id,
			None,
			AuditActor::System {
				name: Some("image-inspector".into()),
			},
			AuditAction::ImageInspected,
			json!({ "kind": "image", "id": id, "name": name, "digest": digest }),
			Map::from_iter([
				("decision".into(), json!(evaluation.decision.as_str())),
				("finding_count".into(), json!(evaluation.findings.len())),
				("high_ids".into(), json!(evaluation.high_ids)),
			]),
			now,
		)?;
		self.audit(event);
		Ok(needs_settle)
	}

	/// Soft-delete an image from selection; bytes remain retained until no Run/checkpoint references them (`IM36`).
	pub fn remove_image(
		&mut self,
		person: IdentityId,
		id: Uuid,
		actor: AuditActor,
		now: DateTime<Utc>,
	) -> Result<()> {
		self.access(person)?.require_administrator(self.tenant.id)?;
		let img = self
			.registry
			.images
			.get_mut(&id)
			.ok_or_else(|| Error::NotFound("Image".into()))?;
		if img.removed_at.is_some() {
			return Ok(());
		}
		img.removed_at = Some(now);
		let name = img.name.clone();
		let digest = img.digest.clone();
		let event = AuditEvent::record(
			self.tenant.id,
			None,
			actor,
			AuditAction::ImageRemoved,
			json!({ "kind": "image", "id": id, "name": name, "digest": digest }),
			Map::new(),
			now,
		)?;
		self.audit(event);
		Ok(())
	}

	/// Retry a failed or held image import (`IM14`).
	pub fn retry_image(
		&mut self,
		person: IdentityId,
		id: Uuid,
		actor: AuditActor,
		now: DateTime<Utc>,
	) -> Result<()> {
		self.access(person)?.require_administrator(self.tenant.id)?;
		let img = self
			.registry
			.images
			.get_mut(&id)
			.ok_or_else(|| Error::NotFound("Image".into()))?;
		if img.removed_at.is_some() {
			return Err(Error::Conflict("Removed image cannot be retried".into()));
		}
		if img
			.withdrawal
			.as_ref()
			.is_some_and(|w| w.kind == WithdrawalKind::Malware)
		{
			return Err(Error::Conflict(
				"An image rejected for malware cannot be retried".into(),
			));
		}
		match &img.status {
			ImageStatus::Failed { .. } | ImageStatus::Held { .. } => {
				img.status = ImageStatus::Importing;
			}
			_ => {
				return Err(Error::Conflict(
					"Only failed or held image imports can be retried".into(),
				));
			}
		}
		let name = img.name.clone();
		let event = AuditEvent::record(
			self.tenant.id,
			None,
			actor,
			AuditAction::ImageRegistered,
			json!({ "kind": "image", "id": id, "name": name }),
			Map::from_iter([("retried".into(), json!(true))]),
			now,
		)?;
		self.audit(event);
		Ok(())
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::registry::{ConnectionState, ImageSettings, TenantConnection};
	use crate::test_support::{shared_tenant, tenant};
	use aidash_domain::{ConnectionScope, ConnectionWorkspaceScope};

	#[test]
	fn register_image_enforces_enabled_connection_operation_and_personal_approve_for() {
		let now = Utc::now();
		let owner = Uuid::new_v4().into();
		let mut state = TenantState::new(shared_tenant(Uuid::new_v4().into(), owner));
		state.registry.image_settings = ImageSettings {
			enabled: Ok(()),
			..ImageSettings::default()
		};
		let actor = AuditActor::Person {
			identity_id: owner,
			name: None,
		};

		// Shared tenant refuses approve_for.
		let ws_id = Uuid::new_v4().into();
		assert!(
			state
				.register_image(
					owner,
					NewImage {
						name: ImageName::parse("py-custom").unwrap(),
						reference: "ghcr.io/org/py:1".into(),
						connection_id: None,
						username: None,
						approve_for: BTreeSet::from([ws_id]),
					},
					actor.clone(),
					now,
				)
				.is_err()
		);

		// Connection with wrong operations is refused.
		let bad_conn = ConnectionId::from(Uuid::new_v4());
		state.registry.connections.insert(
			bad_conn,
			TenantConnection {
				scope: ConnectionScope {
					connection_id: bad_conn,
					tenant_id: state.tenant.id,
					workspace_scope: ConnectionWorkspaceScope::AllWorkspaces,
					destinations: BTreeSet::from(["ghcr.io".into()]),
					operations: BTreeSet::from(["inference".into()]),
					revoked_at: None,
				},
				name: "bad".into(),
				provider: "registry".into(),
				account: None,
				state: ConnectionState::Active,
				created_by: Some(owner),
				created_at: now,
				updated_at: now,
			},
		);
		assert!(
			state
				.register_image(
					owner,
					NewImage {
						name: ImageName::parse("py-custom").unwrap(),
						reference: "ghcr.io/org/py:1".into(),
						connection_id: Some(bad_conn),
						username: None,
						approve_for: BTreeSet::new(),
					},
					actor.clone(),
					now,
				)
				.is_err()
		);

		// Connection with exact {image_import} and matching host succeeds.
		let good_conn = ConnectionId::from(Uuid::new_v4());
		state.registry.connections.insert(
			good_conn,
			TenantConnection {
				scope: ConnectionScope {
					connection_id: good_conn,
					tenant_id: state.tenant.id,
					workspace_scope: ConnectionWorkspaceScope::AllWorkspaces,
					destinations: BTreeSet::from(["ghcr.io".into()]),
					operations: BTreeSet::from([IMAGE_IMPORT.into()]),
					revoked_at: None,
				},
				name: "ghcr".into(),
				provider: "registry".into(),
				account: None,
				state: ConnectionState::Active,
				created_by: Some(owner),
				created_at: now,
				updated_at: now,
			},
		);
		let id = state
			.register_image(
				owner,
				NewImage {
					name: ImageName::parse("py-custom").unwrap(),
					reference: "https://user:pass@ghcr.io/org/py:1?token=abc".into(),
					connection_id: Some(good_conn),
					username: Some("bot".into()),
					approve_for: BTreeSet::new(),
				},
				actor,
				now,
			)
			.unwrap();
		assert_eq!(
			state.registry.images[&id].source.sanitized_reference(),
			"https://ghcr.io/org/py:1"
		);

		// Personal tenant admits combined approve_for.
		let mut personal = TenantState::new(tenant(
			Uuid::new_v4().into(),
			TenantKind::Personal,
			owner,
			now,
		));
		personal.registry.image_settings.enabled = Ok(());
		let ws = personal
			.create_workspace(
				owner,
				crate::tenants::NewWorkspace {
					label: "General".into(),
					slug: None,
					access_mode: aidash_domain::WorkspaceAccessMode::Open,
					dreaming_enabled: None,
					network: None,
					member_ids: BTreeSet::new(),
					history_disclosure_accepted: true,
				},
				now,
			)
			.unwrap();
		let pid = personal
			.register_image(
				owner,
				NewImage {
					name: ImageName::parse("my-env").unwrap(),
					reference: "ghcr.io/me/env:1".into(),
					connection_id: None,
					username: None,
					approve_for: BTreeSet::from([ws.id]),
				},
				AuditActor::Person {
					identity_id: owner,
					name: None,
				},
				now,
			)
			.unwrap();
		assert!(personal.registry.images[&pid].approve_for.contains(&ws.id));
	}

	#[test]
	fn admission_holds_on_monthly_volume_new_digests_concurrency_and_storage_quota() {
		let limits = InspectionLimits::default();
		assert_eq!(
			admit_registration(MonthlyInspectionUsage::default(), limits, 100, 0, 0).unwrap(),
			RegistrationAdmission::Admitted
		);
		assert_eq!(
			admit_registration(
				MonthlyInspectionUsage {
					registrations: limits.registrations_per_month,
					..Default::default()
				},
				limits,
				100,
				0,
				0,
			)
			.unwrap(),
			RegistrationAdmission::Held(HoldReason::NewDigests)
		);
		assert_eq!(
			admit_registration(
				MonthlyInspectionUsage {
					bytes: limits.bytes_per_month,
					..Default::default()
				},
				limits,
				1,
				0,
				0,
			)
			.unwrap(),
			RegistrationAdmission::Held(HoldReason::MonthlyVolume)
		);
		assert_eq!(
			admit_registration(
				MonthlyInspectionUsage {
					concurrent: limits.concurrent,
					..Default::default()
				},
				limits,
				100,
				0,
				0,
			)
			.unwrap(),
			RegistrationAdmission::Held(HoldReason::ConcurrentInspections)
		);
		assert_eq!(
			admit_registration(MonthlyInspectionUsage::default(), limits, 50, 60, 100).unwrap(),
			RegistrationAdmission::Held(HoldReason::StorageQuota)
		);
		// Single image larger than total quota is refused outright.
		assert!(
			admit_registration(MonthlyInspectionUsage::default(), limits, 200, 0, 100).is_err()
		);
	}
}
