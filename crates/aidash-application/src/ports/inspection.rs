//! Ports for dependency/image inspection, OCI registry import, and Tenant audit logs (ADR 0295).

use crate::{OutsideTx, Result};
use aidash_domain::{
	AuditEvent,
	custom_image::{Architecture, ImagePlatform},
	dependency_policy::{AdvisoryMatch, Component, FileScan},
	ids::{ConnectionId, TenantId},
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use uuid::Uuid;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderInfo {
	pub name: String,
	pub version: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeedInfo {
	pub version: String,
	pub built_at: DateTime<Utc>,
	pub checked_at: DateTime<Utc>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlotUsage {
	pub total: u32,
	pub busy: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InspectorStatus {
	pub protocol: String,
	pub provider: ProviderInfo,
	pub advisories: FeedInfo,
	pub rules: FeedInfo,
	pub slots: SlotUsage,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlatformTarget {
	pub os: String,
	pub arch: String,
	pub manifest_digest: String,
	pub layer_digests: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InspectImageRequest {
	pub operation: Uuid,
	pub image_digest: String,
	pub platforms: Vec<PlatformTarget>,
	pub files: bool,
	pub inventory: bool,
	pub priority: i32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlatformInspectionResult {
	pub os: String,
	pub arch: String,
	pub sbom_sha256: String,
	pub sbom_bytes: u64,
	pub sbom_json: Option<Vec<u8>>,
	pub components: Vec<Component>,
	pub matches: Vec<AdvisoryMatch>,
	pub scan: FileScan,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageInspectionResult {
	pub platforms: Vec<PlatformInspectionResult>,
	pub advisories: FeedInfo,
	pub rules: FeedInfo,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RematchResult {
	pub matches: Vec<AdvisoryMatch>,
	pub advisories: FeedInfo,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileInspectionResult {
	pub components: Vec<Component>,
	pub matches: Vec<AdvisoryMatch>,
	pub scan: FileScan,
	pub advisories: FeedInfo,
	pub rules: FeedInfo,
}

/// Supplies immutable OCI blobs (manifests, configs, layers) to the inspection client
/// from Aidash's stored Deployment registry without re-fetching from source registries.
#[async_trait]
pub trait ImageBlobs: Send + Sync {
	async fn read_blob(&self, outside: &mut OutsideTx, digest: &str) -> Result<Vec<u8>>;
}

/// Common inspection interface (`aidash-inspection/1`) used for images, SBOM rematches,
/// and Plugin/Script/runtime package file scans.
#[async_trait]
pub trait ImageInspector: Send + Sync {
	async fn status(&self, outside: &mut OutsideTx) -> Result<InspectorStatus>;

	async fn inspect_image(
		&self,
		outside: &mut OutsideTx,
		request: InspectImageRequest,
		blobs: &dyn ImageBlobs,
	) -> Result<ImageInspectionResult>;

	async fn rematch(&self, outside: &mut OutsideTx, sbom_json: Vec<u8>) -> Result<RematchResult>;

	async fn inspect_file(
		&self,
		outside: &mut OutsideTx,
		sha256: &str,
		bytes: Vec<u8>,
	) -> Result<FileInspectionResult>;
}

/// Parameters for importing an external OCI image into the Deployment-owned registry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportRequest {
	pub tenant_id: TenantId,
	pub image_id: Uuid,
	pub reference: String,
	pub connection_id: Option<ConnectionId>,
	pub username: Option<String>,
	pub max_image_bytes: u64,
	pub allowed_architectures: Vec<Architecture>,
}

/// Result of importing and validating an OCI image.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportedImage {
	/// Registered index or single-manifest digest (`sha256:<64 hex>`).
	pub digest: String,
	/// Pullable digest-pinned reference in the Deployment registry (`<pull>/<tenant>/<id>@sha256:...`).
	pub stored_reference: String,
	pub platforms: Vec<ImagePlatform>,
	pub size_bytes: u64,
	/// True only when index, manifests, and all blobs succeeded without credentials.
	pub is_public: bool,
	/// Manifest/config bytes indexed by digest for immediate inspection handoff if needed.
	pub manifests: BTreeMap<String, Vec<u8>>,
}

/// Port for OCI registry import, stored blob retrieval, and deletion of unreferenced manifests.
#[async_trait]
pub trait ImageRegistry: Send + Sync {
	async fn import(
		&self,
		outside: &mut OutsideTx,
		request: ImportRequest,
	) -> Result<ImportedImage>;

	async fn blob(
		&self,
		outside: &mut OutsideTx,
		stored_reference: &str,
		digest: &str,
	) -> Result<Vec<u8>>;

	async fn delete(&self, outside: &mut OutsideTx, stored_reference: &str) -> Result<()>;
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AuditFilter {
	pub subject_id: Option<String>,
	pub before: Option<Uuid>,
	pub limit: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditPage {
	pub events: Vec<AuditEvent>,
	pub next: Option<Uuid>,
}

/// Read-only paginated access to `tenant_audit_events`.
#[async_trait]
pub trait AuditLog: Send + Sync {
	async fn page(
		&self,
		outside: &mut OutsideTx,
		tenant: TenantId,
		filter: AuditFilter,
	) -> Result<AuditPage>;
}
