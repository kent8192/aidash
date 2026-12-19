//! Backend-agnostic App Pod lifecycle and scheduling coordinator (#1658).
//!
//! Enforces the invariants from #1658 Decisions 7, 12, 13, 17, 18, 19, 20, 21 and 31:
//! - One App Pod per `(tenant, app_id, version)`, shared across all Placements and viewers of that
//!   Tenant and version, and never shared across Tenants.
//! - gVisor isolation, read-only root filesystem and package mount, non-root `uid`/`gid` 10000, and
//!   egress restricted strictly to `api.aidash.internal` (no external service access).
//! - No idle timeout clock and no fixed pod count cap; room is reclaimed least-recently-used first,
//!   never evicting `Starting` or `Draining` pods, and evicting `always_on` pods last.
//! - Version switching starts the new pod first and transitions the old pod to `Draining` (60 s)
//!   only once the new pod is `Ready`.
//! - Withdrawing a version makes it unavailable immediately and stops its pod within 60 s with no
//!   automatic fallback.
//! - Readiness waiting shares Live preview's 120 s limit.
//! - `/_aidash/events` SSE connections do not pass through the App Pod and must not call
//!   [`AppPodManager::record_request`].

use aidash_application::{Error, Result};
use std::{
	fmt,
	future::Future,
	time::{Duration, Instant},
};

mod eviction;
mod lifecycle;
#[cfg(test)]
mod tests;

pub use eviction::{EvictionCandidate, select_evictions};
pub use lifecycle::{AppPodManager, AppPodRuntimeConfig, SwitchOutcome, TickReport};

/// Maximum time an App Pod may stay in [`AppPodState::Starting`] before failing (#1658 Decision 19).
pub const READINESS_TIMEOUT: Duration = Duration::from_secs(120);

/// Maximum time an old Serving Version drains after the new version becomes ready (#1658 Decision 12).
pub const DRAIN_TIMEOUT: Duration = Duration::from_secs(60);

/// Maximum time allowed to stop a withdrawn App Pod (#1658 Decision 13).
pub const WITHDRAW_STOP_TIMEOUT: Duration = Duration::from_secs(60);

/// Lookback window for pre-warming apps a viewer recently opened (#1658 Decision 17).
pub const PREWARM_LOOKBACK: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// Required sandbox runtime class for every App Pod (#1658 Decision 7).
pub const APP_POD_RUNTIME_CLASS: &str = "gvisor";

/// Required non-root user ID for every App Pod (#1658 Decision 7).
pub const APP_POD_UID: u32 = 10_000;

/// Required non-root group ID for every App Pod (#1658 Decision 7).
pub const APP_POD_GID: u32 = 10_000;

/// Sole egress host an App Pod may reach through the Egress gateway (#1658 Decision 7).
pub const APP_API_HOST: &str = "api.aidash.internal";

/// Default memory reservation estimate per App Pod when callers do not supply one (76 MiB).
pub const DEFAULT_APP_POD_MEMORY_BYTES: u64 = 76 * 1024 * 1024;

/// Identity of a running or pending App Pod.
///
/// Deliberately omits Placement and viewer identifiers so all Placements and viewers of the same
/// Tenant and app version share one pod, while different Tenants can never share a pod.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct AppPodKey {
	pub tenant: String,
	pub app_id: String,
	pub version: String,
}

impl AppPodKey {
	/// Build an [`AppPodKey`] for a Tenant, app, and version.
	pub fn new(
		tenant: impl Into<String>,
		app_id: impl Into<String>,
		version: impl Into<String>,
	) -> Self {
		Self {
			tenant: tenant.into(),
			app_id: app_id.into(),
			version: version.into(),
		}
	}

	/// Whether this key belongs to the given Tenant and app.
	pub fn same_app(&self, tenant: &str, app_id: &str) -> bool {
		self.tenant == tenant && self.app_id == app_id
	}
}

impl fmt::Display for AppPodKey {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(f, "{}/{}@{}", self.tenant, self.app_id, self.version)
	}
}

/// Lifecycle state tracked for each [`AppPodKey`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AppPodState {
	/// Pod start has been issued and readiness has not yet succeeded.
	Starting { started_at: Instant },
	/// Pod passed readiness probing and may serve requests.
	Ready {
		endpoint: String,
		started_at: Instant,
		last_used_at: Instant,
		always_on: bool,
	},
	/// Pod is draining in-flight requests after a newer Serving Version became ready.
	Draining {
		endpoint: String,
		drain_deadline: Instant,
	},
	/// Pod has been stopped (by withdrawal, completed drain, or room reclamation).
	Stopped,
	/// Pod failed to start or exceeded [`READINESS_TIMEOUT`].
	Failed { reason: String },
}

/// Outbound network restriction attached to an [`AppPodSpec`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EgressPolicy {
	pub allowed_hosts: Vec<String>,
	pub allow_external_services: bool,
}

/// Pure pod specification capturing the mandatory security invariants for an App Pod (#1658 Decision 7).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppPodSpec {
	pub key: AppPodKey,
	pub image: String,
	pub package_mount: String,
	pub package_read_only: bool,
	pub runtime_class: &'static str,
	pub read_only_root_filesystem: bool,
	pub uid: u32,
	pub gid: u32,
	pub allow_privilege_escalation: bool,
	pub egress: EgressPolicy,
}

/// Validate `key`, `image`, `package_mount`, and `api_host` and build a locked-down [`AppPodSpec`].
///
/// Rejects empty or path-traversal key segments, empty image/mount values, and any egress host
/// other than [`APP_API_HOST`].
pub fn app_pod_spec(
	key: AppPodKey,
	image: impl Into<String>,
	package_mount: impl Into<String>,
	api_host: impl Into<String>,
) -> Result<AppPodSpec> {
	validate_key(&key)?;
	let image = image.into();
	let package_mount = package_mount.into();
	let api_host = api_host.into();
	if image.trim().is_empty() {
		return Err(Error::Invalid("app pod image must not be empty".into()));
	}
	if package_mount.trim().is_empty() {
		return Err(Error::Invalid(
			"app pod package_mount must not be empty".into(),
		));
	}
	if api_host != APP_API_HOST {
		return Err(Error::Invalid(format!(
			"app pod egress host must be {APP_API_HOST}, got {api_host}"
		)));
	}
	Ok(AppPodSpec {
		key,
		image,
		package_mount,
		package_read_only: true,
		runtime_class: APP_POD_RUNTIME_CLASS,
		read_only_root_filesystem: true,
		uid: APP_POD_UID,
		gid: APP_POD_GID,
		allow_privilege_escalation: false,
		egress: EgressPolicy {
			allowed_hosts: vec![api_host],
			allow_external_services: false,
		},
	})
}

/// Backend adapter executed by [`AppPodManager`] to drive real or fake App Pods.
///
/// `timeout` passed to [`AppPodBackend::stop_pod`] is the remaining grace period:
/// - [`WITHDRAW_STOP_TIMEOUT`] when withdrawing a version,
/// - `Duration::ZERO` when reaping an expired `Draining` pod or timed-out `Starting` pod,
/// - the caller-supplied timeout when stopping an evicted pod.
pub trait AppPodBackend: Send + Sync {
	/// Request pod startup from a validated [`AppPodSpec`].
	fn start_pod(&self, spec: &AppPodSpec) -> impl Future<Output = Result<()>> + Send;

	/// Probe readiness and return the pod's internal endpoint when ready.
	fn probe_ready(&self, key: &AppPodKey) -> impl Future<Output = Result<Option<String>>> + Send;

	/// Stop the pod within `timeout`.
	fn stop_pod(
		&self,
		key: &AppPodKey,
		timeout: Duration,
	) -> impl Future<Output = Result<()>> + Send;
}

pub(crate) fn validate_key(key: &AppPodKey) -> Result<()> {
	validate_segment("tenant", &key.tenant)?;
	validate_segment("app_id", &key.app_id)?;
	validate_segment("version", &key.version)?;
	Ok(())
}

fn validate_segment(label: &str, value: &str) -> Result<()> {
	if value.trim().is_empty() {
		return Err(Error::Invalid(format!("app pod {label} must not be empty")));
	}
	if matches!(value, "." | "..") || value.contains(['/', '\\', '\0']) {
		return Err(Error::Invalid(format!(
			"app pod {label} must not contain path separators or traversal segments"
		)));
	}
	Ok(())
}
