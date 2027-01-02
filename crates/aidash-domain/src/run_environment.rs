//! Unified per-Run environment summary and OS package change models (ADR 0295).
//!
//! One kept [`RunEnvironment`] feeds Run Monitoring, resume summaries, and the
//! `recovery_details` builtin tool, while full OS package history lives in
//! `run_package_events` and `run_activities` (`RunActivityKind::Environment`).

use crate::execution_pod::{PodReason, RunPod, RunPodState};
use crate::run_activity::{
	ActivityUsage, HarnessKind, NewActivity, RunActivityKind, redact_text, redact_value,
};
use crate::scratch::{CheckpointPurpose, CheckpointRecord, RecoveryReport, SaveFailure};
use crate::text::text_enum;
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use uuid::Uuid;

/// Maximum recent OS package changes kept inside [`RunEnvironment`] (`context_state`).
pub const MAX_RECENT_PACKAGES: usize = 20;
/// Maximum OS package changes listed inside one `EnvironmentEvent::PackagesChanged` activity.
pub const MAX_ACTIVITY_PACKAGES: usize = 200;

text_enum! {
	/// How an OS package changed inside an Execution Pod.
	pub enum PackageChangeKind {
		Installed => "installed",
		Upgraded => "upgraded",
		Removed => "removed",
	}

	/// Which OS package manager database reported a change.
	pub enum OsPackageManager {
		Dpkg => "dpkg",
		Apk => "apk",
		Rpm => "rpm",
	}

	/// Pod lifecycle state shown in [`RunEnvironment`].
	#[derive(Default)]
	pub enum EnvironmentPodState {
		#[default]
		None => "none",
		Starting => "starting",
		Running => "running",
		Idle => "idle",
		Releasing => "releasing",
		Gone => "gone",
	}

	/// Current checkpoint save status shown in [`RunEnvironment`].
	#[derive(Default)]
	pub enum SaveState {
		#[default]
		Saved => "saved",
		Failed => "failed",
		Unsaved => "unsaved",
	}

	/// Which verified checkpoint the latest recovery restored.
	#[derive(Default)]
	pub enum RecoveryStatus {
		#[default]
		None => "none",
		Latest => "latest",
		Previous => "previous",
		Lost => "lost",
	}
}

impl From<RunPodState> for EnvironmentPodState {
	fn from(state: RunPodState) -> Self {
		match state {
			RunPodState::Starting => Self::Starting,
			RunPodState::Running => Self::Running,
			RunPodState::Idle => Self::Idle,
			RunPodState::Releasing => Self::Releasing,
			RunPodState::Gone => Self::Gone,
		}
	}
}

/// One OS package installation, upgrade, or removal inside a Run's Execution Pod
/// (`contracts.md` #6).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct OsPackageChange {
	pub change: PackageChangeKind,
	pub manager: OsPackageManager,
	pub name: String,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub previous: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub version: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub source: Option<String>,
	pub at: DateTime<Utc>,
}

/// Strip credentials (`user:pass@`), query strings, and fragments from a reference or source URL.
pub fn strip_reference_credentials(raw: &str) -> String {
	let trimmed = raw.trim();
	if let Some(scheme_end) = trimmed.find("://") {
		let scheme = &trimmed[..scheme_end + 3];
		let rest = &trimmed[scheme_end + 3..];
		let without_qf = rest.split(['?', '#']).next().unwrap_or_default();
		let slash = without_qf.find('/').unwrap_or(without_qf.len());
		let host = without_qf[..slash]
			.rsplit_once('@')
			.map_or(&without_qf[..slash], |(_, h)| h);
		format!("{scheme}{host}{}", &without_qf[slash..])
	} else {
		let without_qf = trimmed.split(['?', '#']).next().unwrap_or_default();
		// Preserve OCI image `@sha256:...` digest suffixes while removing `user:pass@host/`.
		let slash = without_qf.find('/').unwrap_or(without_qf.len());
		let first = &without_qf[..slash];
		let rest = &without_qf[slash..];
		if first.contains("@sha256:") {
			without_qf.to_owned()
		} else {
			let host = first.rsplit_once('@').map_or(first, |(_, h)| h);
			format!("{host}{rest}")
		}
	}
}

/// Canonical package source origin with userinfo, query, and fragment stripped (`UI25`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[schemars(with = "String")]
pub struct PackageSource(String);

impl PackageSource {
	/// Parse and strip userinfo, query, and fragment from a package source URL.
	pub fn parse(raw: &str) -> crate::Result<Self> {
		let stripped = strip_reference_credentials(raw);
		if stripped.is_empty() {
			return Err(crate::Error::Invalid(
				"Package source must not be empty".into(),
			));
		}
		if let Ok(mut parsed) = url::Url::parse(&stripped) {
			let _ = parsed.set_username("");
			let _ = parsed.set_password(None);
			parsed.set_query(None);
			parsed.set_fragment(None);
			let host = parsed
				.host_str()
				.filter(|h| !h.is_empty())
				.ok_or_else(|| crate::Error::Invalid("Package source requires a host".into()))?
				.to_ascii_lowercase();
			let scheme = parsed.scheme().to_ascii_lowercase();
			if !matches!(scheme.as_str(), "https" | "http") {
				return Err(crate::Error::Invalid(
					"Package source must use http or https".into(),
				));
			}
			let port = match (scheme.as_str(), parsed.port()) {
				("https", Some(443)) | ("http", Some(80)) | (_, None) => String::new(),
				(_, Some(p)) => format!(":{p}"),
			};
			let path = parsed.path().trim_end_matches('/');
			return Ok(Self(format!("{scheme}://{host}{port}{path}")));
		}
		Ok(Self(stripped))
	}

	pub fn as_str(&self) -> &str {
		&self.0
	}
}

/// Pinned base image identity (`name` and resolved `sha256:<64 hex>` digest when present).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ImageIdentity {
	pub name: String,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub digest: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub standing: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub grace_until: Option<DateTime<Utc>>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub replaced_reason: Option<String>,
}

impl ImageIdentity {
	pub fn from_reference(reference: &str) -> Self {
		let clean = strip_reference_credentials(reference);
		if let Some((name, digest)) = clean.split_once("@sha256:") {
			Self {
				name: name.to_owned(),
				digest: Some(format!("sha256:{digest}")),
				standing: None,
				grace_until: None,
				replaced_reason: None,
			}
		} else {
			Self {
				name: clean,
				digest: None,
				standing: None,
				grace_until: None,
				replaced_reason: None,
			}
		}
	}
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PodEnvironmentView {
	pub state: EnvironmentPodState,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub pod_generation: Option<u64>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub node: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub since: Option<DateTime<Utc>>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub idle_until: Option<DateTime<Utc>>,
	pub replacements: u32,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub reason: Option<PodReason>,
}

impl PodEnvironmentView {
	pub fn from_run_pod(pod: &RunPod) -> Self {
		Self {
			state: pod.state.into(),
			pod_generation: Some(pod.pod_generation.get()),
			node: pod.node.clone(),
			since: Some(pod.updated_at),
			idle_until: pod.release_at.filter(|_| pod.state == RunPodState::Idle),
			replacements: pod.replacements,
			reason: Some(pod.reason),
		}
	}
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PackageSummary {
	pub installed: u32,
	pub upgraded: u32,
	pub removed: u32,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub last_changed_at: Option<DateTime<Utc>>,
	#[serde(default)]
	pub recent: Vec<OsPackageChange>,
}

impl PackageSummary {
	pub fn record(&mut self, changes: &[OsPackageChange], now: DateTime<Utc>) {
		if changes.is_empty() {
			return;
		}
		for item in changes {
			match item.change {
				PackageChangeKind::Installed => self.installed = self.installed.saturating_add(1),
				PackageChangeKind::Upgraded => self.upgraded = self.upgraded.saturating_add(1),
				PackageChangeKind::Removed => self.removed = self.removed.saturating_add(1),
			}
			self.recent.push(item.clone());
		}
		if self.recent.len() > MAX_RECENT_PACKAGES {
			let drop_count = self.recent.len() - MAX_RECENT_PACKAGES;
			self.recent.drain(..drop_count);
		}
		self.last_changed_at = Some(now);
	}

	pub const fn total_changes(&self) -> u32 {
		self.installed
			.saturating_add(self.upgraded)
			.saturating_add(self.removed)
	}
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DiskUse {
	pub used_bytes: u64,
	#[serde(default)]
	pub root_bytes: u64,
	pub limit_bytes: u64,
	pub measured_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct StorageUse {
	pub used_bytes: u64,
	pub quota_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CheckpointView {
	pub saved_at: DateTime<Utc>,
	pub bytes: u64,
	pub archive_bytes: u64,
	pub purpose: CheckpointPurpose,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SaveView {
	pub state: SaveState,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub since: Option<DateTime<Utc>>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub reason: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub unsaved_since: Option<DateTime<Utc>>,
}

impl SaveView {
	pub fn from_failure(
		failure: Option<&SaveFailure>,
		unsaved_since: Option<DateTime<Utc>>,
	) -> Self {
		match failure {
			None => Self {
				state: SaveState::Saved,
				since: None,
				reason: None,
				unsaved_since,
			},
			Some(failure) => Self {
				state: if failure.needs_attention() {
					SaveState::Unsaved
				} else {
					SaveState::Failed
				},
				since: Some(failure.first_at),
				reason: Some(failure.kind.code().to_owned()),
				unsaved_since: unsaved_since.or(Some(failure.first_at)),
			},
		}
	}
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RecoveryView {
	pub status: RecoveryStatus,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub at: Option<DateTime<Utc>>,
	pub gap: bool,
	#[serde(default)]
	pub rebuild_needed: bool,
}

impl RecoveryView {
	pub fn from_report(report: Option<&RecoveryReport>) -> Self {
		let Some(report) = report else {
			return Self::default();
		};
		let status = match (&report.checkpoint, report.fallback_used) {
			(None, _) => RecoveryStatus::Lost,
			(Some(_), true) => RecoveryStatus::Previous,
			(Some(_), false) => RecoveryStatus::Latest,
		};
		Self {
			status,
			at: Some(report.at),
			gap: report.has_gap(),
			rebuild_needed: report.rebuild_needed,
		}
	}
}

/// Unified per-Run environment summary kept in `context_state` (`contracts.md` #7).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RunEnvironment {
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub base_image: Option<ImageIdentity>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub image_replaced_at: Option<DateTime<Utc>>,
	#[serde(default)]
	pub pod: PodEnvironmentView,
	#[serde(default)]
	pub os_packages: PackageSummary,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub temporary_disk: Option<DiskUse>,
	#[serde(default)]
	pub storage: StorageUse,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub checkpoint: Option<CheckpointView>,
	#[serde(default)]
	pub save: SaveView,
	#[serde(default)]
	pub recovery: RecoveryView,
}

impl RunEnvironment {
	pub fn has_data(&self) -> bool {
		self.base_image.is_some()
			|| self.pod.state != EnvironmentPodState::None
			|| self.os_packages.total_changes() > 0
			|| self.temporary_disk.is_some()
			|| self.checkpoint.is_some()
			|| self.save.state != SaveState::Saved
			|| self.save.unsaved_since.is_some()
			|| self.recovery.status != RecoveryStatus::None
	}

	pub fn apply_checkpoint(&mut self, record: &CheckpointRecord, retained_bytes: u64, quota: u64) {
		self.checkpoint = Some(CheckpointView {
			saved_at: record.saved_at,
			bytes: record.bytes,
			archive_bytes: record.archive.size,
			purpose: record.purpose,
		});
		self.storage = StorageUse {
			used_bytes: retained_bytes,
			quota_bytes: quota,
		};
		self.save = SaveView::default();
	}
}

/// Structured Run-level environment facts recorded in `run_activities` (`kind = "environment"`).
/// Never carries raw command lines or credentials (`UI25`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum EnvironmentEvent {
	ImagePinned {
		image: ImageIdentity,
	},
	ImageReplaced {
		from: ImageIdentity,
		to: ImageIdentity,
		reason: String,
	},
	PackagesChanged {
		manager: OsPackageManager,
		changes: Vec<OsPackageChange>,
		omitted: u32,
	},
	PackageDownloaded {
		ecosystem: String,
		source: String,
		name: String,
		version: String,
		sha256: String,
		cached: bool,
	},
	PackageRefused {
		ecosystem: String,
		source: String,
		name: String,
		version: Option<String>,
		rule: String,
	},
	PodStarted {
		pod: String,
		replaces: Option<String>,
	},
	PodReused {
		pod: String,
		generation: u64,
	},
	PodDisposed {
		pod: String,
		reason: PodReason,
	},
	CheckpointSaved {
		id: Uuid,
		purpose: CheckpointPurpose,
		sha256: String,
		bytes: u64,
		archive_bytes: u64,
	},
	CheckpointFailed {
		reason: String,
		purpose: CheckpointPurpose,
		gave_up: bool,
	},
	ScratchRestored {
		status: RecoveryStatus,
		checkpoint_at: Option<DateTime<Utc>>,
		gap: bool,
		rebuild_needed: bool,
	},
}

impl EnvironmentEvent {
	pub fn status_name(&self) -> &'static str {
		match self {
			Self::ImagePinned { .. } => "image_pinned",
			Self::ImageReplaced { .. } => "image_replaced",
			Self::PackagesChanged { .. } => "packages_changed",
			Self::PackageDownloaded { .. } => "package_downloaded",
			Self::PackageRefused { .. } => "package_refused",
			Self::PodStarted { .. } => "pod_started",
			Self::PodReused { .. } => "pod_reused",
			Self::PodDisposed { .. } => "pod_disposed",
			Self::CheckpointSaved { .. } => "checkpoint_saved",
			Self::CheckpointFailed { .. } => "checkpoint_failed",
			Self::ScratchRestored { .. } => "scratch_restored",
		}
	}

	pub fn label(&self) -> String {
		match self {
			Self::ImagePinned { image } => format!("Base image pinned: {}", image.name),
			Self::ImageReplaced { to, reason, .. } => {
				format!("Base image replaced with {} ({reason})", to.name)
			}
			Self::PackagesChanged {
				manager,
				changes,
				omitted,
			} => {
				let total = changes.len() + *omitted as usize;
				format!("OS packages changed ({manager}: {total})")
			}
			Self::PackageDownloaded {
				ecosystem,
				name,
				version,
				cached,
				..
			} => {
				if *cached {
					format!("Package reused from cache ({ecosystem}: {name} {version})")
				} else {
					format!("Package downloaded ({ecosystem}: {name} {version})")
				}
			}
			Self::PackageRefused {
				ecosystem,
				name,
				rule,
				..
			} => format!("Package refused by policy ({ecosystem}: {name}, {rule})"),
			Self::PodStarted { pod, replaces } => match replaces {
				Some(old) => format!("Execution Pod started ({pod}, replaces {old})"),
				None => format!("Execution Pod started ({pod})"),
			},
			Self::PodReused { pod, generation } => {
				format!("Execution Pod reused ({pod}, generation {generation})")
			}
			Self::PodDisposed { pod, reason } => {
				format!("Execution Pod disposed ({pod}, {reason})")
			}
			Self::CheckpointSaved { purpose, bytes, .. } => {
				format!("Checkpoint saved ({purpose}, {bytes} bytes)")
			}
			Self::CheckpointFailed {
				reason, gave_up, ..
			} => {
				if *gave_up {
					format!("Checkpoint abandoned ({reason})")
				} else {
					format!("Checkpoint failed ({reason})")
				}
			}
			Self::ScratchRestored { status, gap, .. } => {
				if *gap {
					format!("Scratch Space restored ({status}, gap detected)")
				} else {
					format!("Scratch Space restored ({status})")
				}
			}
		}
	}

	pub fn to_new_activity(&self, now: DateTime<Utc>) -> NewActivity {
		let value = redact_value(json!(self), HarnessKind::InternalModel);
		let payload = match value {
			Value::Object(map) => map,
			_ => Map::new(),
		};
		NewActivity {
			kind: RunActivityKind::Environment,
			label: redact_text(&self.label(), HarnessKind::InternalModel),
			status: Some(self.status_name().to_owned()),
			started_at: now,
			finished_at: Some(now),
			usage: ActivityUsage::default(),
			payload,
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn image_identity_strips_userinfo_and_preserves_digest() {
		let id = ImageIdentity::from_reference(
			"https://user:pass@ghcr.io/aidash/base@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef?token=1",
		);
		assert_eq!(id.name, "https://ghcr.io/aidash/base");
		assert_eq!(
			id.digest.as_deref(),
			Some("sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef")
		);

		let oci = ImageIdentity::from_reference(
			"ghcr.io/aidash/base@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
		);
		assert_eq!(oci.name, "ghcr.io/aidash/base");
		assert_eq!(
			oci.digest.as_deref(),
			Some("sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
		);
	}

	#[test]
	fn package_summary_caps_recent_at_twenty_while_keeping_totals() {
		let now = DateTime::UNIX_EPOCH;
		let mut summary = PackageSummary::default();
		let batch: Vec<_> = (0..25)
			.map(|i| OsPackageChange {
				change: PackageChangeKind::Installed,
				manager: OsPackageManager::Dpkg,
				name: format!("pkg-{i}"),
				previous: None,
				version: Some("1.0".into()),
				source: None,
				at: now,
			})
			.collect();
		summary.record(&batch, now);
		assert_eq!(summary.installed, 25);
		assert_eq!(summary.recent.len(), MAX_RECENT_PACKAGES);
		assert_eq!(summary.recent[0].name, "pkg-5");
		assert_eq!(summary.recent[19].name, "pkg-24");
	}
}
