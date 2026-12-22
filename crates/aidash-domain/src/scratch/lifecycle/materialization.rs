//! Checkpoint Tree materialization (ADR 0255 §2, §3a).
//!
//! A saved checkpoint's archive is derived once into an immutable Checkpoint
//! Tree: the Upper manifest, the effective work version, the inherited
//! layout version and the verified restore footprint. Materialization is a
//! machine of its own, orthogonal to the checkpoint's [`CheckpointState`] and
//! to the Layer's state: a materialization that fails or waits for storage
//! never makes a saved checkpoint unsaved. Its transitions are still decided
//! only by `lifecycle::next`.
//!
//! [`CheckpointState`]: super::CheckpointState
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Counted archive failures before a materialization stops retrying. A
/// permanent failure stops at once.
pub const MATERIALIZE_ATTEMPTS: u32 = 3;

/// The derivation format the Materializer writes. A checkpoint captured for
/// another format cannot be derived by this one.
pub const DERIVATION_FORMAT: u32 = 1;

/// The wait before retry `attempts` of a counted transient failure: 1, 4 and
/// 16 minutes.
pub fn materialize_backoff(attempts: u32) -> Duration {
	Duration::minutes(1 << (2 * attempts.saturating_sub(1).min(2)))
}

/// Where a checkpoint's Checkpoint Tree is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MaterializationState {
	/// Nobody asked for the tree, or the request was invalidated.
	#[default]
	NotRequested,
	/// A `MaterializeCheckpoint` command derives the tree.
	Pending,
	/// The tree is published.
	Ready,
	/// The Tenant's storage cannot hold the tree now. A new request resumes
	/// it once storage is freed or the limit is raised; it never burns the
	/// failure budget.
	QuotaBlocked,
	/// The archive cannot be derived, permanently or after
	/// [`MATERIALIZE_ATTEMPTS`] counted failures. The checkpoint stays saved.
	Failed,
}

/// Why a materialization paused or failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MaterializationErrorKind {
	/// The archive is missing, corrupt or cannot be parsed.
	Archive,
	/// The archive holds a member a Checkpoint Tree cannot represent.
	Unrepresentable,
	/// A capture input version no longer exists.
	Input,
	/// The checkpoint predates fixed capture provenance; its inputs cannot be
	/// reconstructed without guessing from the live Layer (ADR 0255 §2b).
	LegacyUnreconstructable,
	/// The checkpoint was captured for a derivation format this server does
	/// not write.
	Format,
	/// Storage or the blob store failed; counted and retried with backoff.
	Transient,
	/// The Tenant's storage is full (only with `QuotaBlocked`).
	Quota,
}

macro_rules! text_enum {
	($name:ident { $($variant:ident => $text:literal),+ $(,)? }) => {
		impl $name {
			pub const ALL: &[Self] = &[$(Self::$variant),+];

			pub fn as_str(self) -> &'static str {
				match self {
					$(Self::$variant => $text),+
				}
			}

			pub fn parse(value: &str) -> Option<Self> {
				Self::ALL.iter().copied().find(|state| state.as_str() == value)
			}
		}
	};
}

text_enum!(MaterializationState {
	NotRequested => "not_requested",
	Pending => "pending",
	Ready => "ready",
	QuotaBlocked => "quota_blocked",
	Failed => "failed",
});

text_enum!(MaterializationErrorKind {
	Archive => "archive",
	Unrepresentable => "unrepresentable",
	Input => "input",
	LegacyUnreconstructable => "legacy_unreconstructable",
	Format => "format",
	Transient => "transient",
	Quota => "quota",
});

impl MaterializationErrorKind {
	/// Retrying cannot change the outcome.
	pub fn permanent(self) -> bool {
		!matches!(self, Self::Transient | Self::Quota)
	}
}

/// The reason recorded with a pause or failure.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct MaterializationError {
	pub kind: MaterializationErrorKind,
	pub detail: String,
}

/// The published Checkpoint Tree: three immutable Space Base versions and
/// the verified restore footprint. The archive size is capture provenance.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct CheckpointTree {
	/// Every entry physically present in the archive.
	pub upper_manifest: Uuid,
	/// The merged work tree a child inherits.
	pub effective_work: Uuid,
	/// The complete filesystem layout a Runner restores.
	pub inherited_layout: Uuid,
	/// Bytes of the distinct file blobs the archive contributed.
	pub retained_bytes: u64,
	/// Uncompressed bytes a restore writes, each hardlinked range once.
	pub restore_bytes: u64,
}

/// A checkpoint's materialization.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Materialization {
	pub state: MaterializationState,
	/// Counted archive failures. Claim contention and storage pauses never
	/// count.
	pub attempts: u32,
	pub error: Option<MaterializationError>,
	/// When the tree was first asked for. Set while `NotRequested` on a
	/// checkpoint still being captured: the request starts once it is saved.
	pub requested_at: Option<DateTime<Utc>>,
	pub updated_at: Option<DateTime<Utc>>,
	/// Present exactly when `Ready`.
	pub tree: Option<CheckpointTree>,
}

impl Materialization {
	/// A request or a running derivation that a late worker could still
	/// publish.
	pub fn in_flight(&self) -> bool {
		matches!(
			self.state,
			MaterializationState::Pending | MaterializationState::QuotaBlocked
		)
	}

	/// Nobody may publish into this materialization any more.
	pub(super) fn invalidate(&mut self, now: DateTime<Utc>) {
		let changed = self.state != MaterializationState::Failed
			&& (self.state != MaterializationState::NotRequested || self.requested_at.is_some());
		if self.state != MaterializationState::Failed {
			self.state = MaterializationState::NotRequested;
			self.error = None;
		}
		self.tree = None;
		self.requested_at = None;
		if changed {
			self.updated_at = Some(now);
		}
	}
}
