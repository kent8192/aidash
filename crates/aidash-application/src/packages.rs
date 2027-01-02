//! Ports and wire contracts for package downloads, inspection, Tenant cache storage,
//! and per-Run package history (ADR 0295 Slice S5).
use crate::{OutsideTx, Result, ports::blob_store::BlobReader};
use aidash_domain::{
	OsPackageChange, RunId, TenantId, WorkspaceId,
	capabilities::Digest,
	dependency_policy::{Evidence, Finding},
	package_download::{Artifact, Verification},
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Gateway pre-download lookup and prescreening request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenDownload {
	pub id: Uuid,
	pub url: String,
	#[serde(default)]
	pub query_dropped: bool,
	pub artifact: Artifact,
	pub cacheable: bool,
}

/// Answer to [`PackageAuthority::open`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Opened {
	Hit {
		entry: Uuid,
		sha256: String,
		size: u64,
		hosts: Vec<String>,
		verified_by: String,
	},
	Miss,
	Refused {
		code: String,
	},
}

/// Gateway post-download settlement request (records event, inspects if required,
/// and publishes verified artifacts into the Tenant cache).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SettledDownload {
	pub id: Uuid,
	pub url: String,
	#[serde(default)]
	pub query_dropped: bool,
	pub hosts: Vec<String>,
	pub artifact: Artifact,
	pub sha256: String,
	pub size: u64,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub staged: Option<Uuid>,
	pub verification: Verification,
	pub outcome: String,
}

/// Answer to [`PackageAuthority::settle`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Verdict {
	Deliver {
		publish: bool,
	},
	Refused {
		code: String,
		#[serde(default)]
		findings: Vec<Finding>,
	},
	Pending,
}

/// One durable download, refusal, or OS package event recorded for a Run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackageEvent {
	pub id: Uuid,
	pub workspace_id: WorkspaceId,
	pub task_id: aidash_domain::TaskId,
	pub run_id: RunId,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub execution_generation: Option<i64>,
	pub kind: String,
	pub ecosystem: String,
	pub name: String,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub version: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub previous_version: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub source_url: Option<String>,
	pub query_dropped: bool,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub sha256: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub size_bytes: Option<i64>,
	pub cache_hit: bool,
	pub verified: bool,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub decision: Option<String>,
	#[serde(default)]
	pub findings: Vec<Finding>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub operation_id: Option<String>,
	pub occurred_at: DateTime<Utc>,
}

/// Asked by the Egress gateway before and after each package download.
#[async_trait]
pub trait PackageAuthority: Send + Sync {
	async fn open(&self, credential: &str, ask: OpenDownload) -> Result<Opened>;
	async fn settle(&self, credential: &str, done: SettledDownload) -> Result<Verdict>;
	async fn broken(&self, credential: &str, entry: Uuid) -> Result<()>;
}

/// Implemented by the inspection subsystem; when absent and `inspect_downloads` is enabled,
/// download settlement fails closed with `package_inspection_unavailable`.
#[async_trait]
pub trait PackageInspector: Send + Sync {
	async fn inspect(
		&self,
		tenant: TenantId,
		artifact: &Artifact,
		sha256: &Digest,
		body: BlobReader,
	) -> Result<Evidence>;
}

/// Tenant-keyed object storage for verified package cache entries and staged downloads:
/// `package-cache/{sha256(tenant)}/{id}`.
#[async_trait]
pub trait PackageObjects: Send + Sync {
	async fn put(&self, tenant: TenantId, id: Uuid, stream: BlobReader) -> Result<(Digest, u64)>;
	async fn get(&self, tenant: TenantId, id: Uuid) -> Result<Option<BlobReader>>;
	async fn delete(&self, tenant: TenantId, id: Uuid) -> Result<()>;
	async fn list_older_than(&self, tenant: TenantId, at: DateTime<Utc>) -> Result<Vec<Uuid>>;
	async fn delete_tenant(&self, tenant: TenantId) -> Result<()>;
}

/// Read port for OS package history and package downloads of a Run.
#[async_trait]
pub trait PackageHistory: Send + Sync {
	async fn os_packages(
		&self,
		outside: &mut OutsideTx,
		ws: WorkspaceId,
		run: RunId,
	) -> Result<Vec<OsPackageChange>>;

	async fn downloads(
		&self,
		outside: &mut OutsideTx,
		ws: WorkspaceId,
		run: RunId,
		after: Option<DateTime<Utc>>,
		limit: usize,
	) -> Result<Vec<PackageEvent>>;
}
