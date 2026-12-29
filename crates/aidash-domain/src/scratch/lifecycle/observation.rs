//! What the Runner saw, reported to the server (#1731).
//!
//! Pod reports carry an incarnation. Run-specific reports also carry the lease that
//! requested the operation.
use crate::task::RunAuthority;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::num::NonZeroU64;
use uuid::Uuid;

/// Why a Kubernetes Pod went away, as the Runner saw it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PodEndReason {
	/// The Pod was stopped on request and exited.
	Stopped,
	/// The Pod disappeared for a reason the Runner cannot name.
	Lost,
	/// The kernel killed the Pod for memory.
	Oom,
	/// Kubernetes evicted the Pod.
	Evicted,
}

/// A Kubernetes object that carries Aidash labels but no server row.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OrphanKind {
	Pod,
	Volume,
}

/// The kinds of Runner observation. `scripts/static_checks.py` checks that
/// every kind the Runner sends is listed in [`OBSERVATION_KINDS`].
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ObservationKind {
	/// The Pod of this generation runs with the volume `claim_uid` mounted.
	/// Also renews the lease. Every Execution Pod, a Warm Pod too, has one.
	PodStarted {
		uid: String,
		node: String,
		ready: bool,
		claim_uid: String,
	},
	/// The Pod of this generation is gone.
	PodGone { uid: String, reason: PodEndReason },
	/// The node guard proved that this incarnation's sandbox stopped.
	TerminationConfirmed { uid: String },
	/// The Scratch Space's volume claim no longer exists.
	VolumeGone { claim_uid: Option<String> },
	/// A snapshot of the Scratch Space reached the blob store.
	SnapshotUploaded {
		checkpoint: Uuid,
		through_step: u64,
		digest: String,
		bytes: u64,
	},
	/// The volume and its filesystem now hold `bytes`.
	VolumeResized { bytes: u64 },
	/// A node is gone; every sandbox on it counts as stopped. The reducer
	/// matches `node` against the node a Pod recorded.
	///
	/// The Runner names the Kubernetes node and the incarnation that went away: `uid`
	/// alone when the node object was deleted or replaced, so every boot of
	/// it ended, and `boot_id` too when only that boot ended. The server
	/// resolves these to the recorded nodes they prove stopped and never to
	/// a later boot. A report without them is about a bare node name.
	NodeGone {
		node: String,
		#[serde(default)]
		uid: Option<String>,
		#[serde(default)]
		boot_id: Option<String>,
	},
	/// A labelled object without a server row.
	OrphanObserved { orphan: OrphanKind, name: String },
}

/// Every `kind` value the Runner may send.
pub const OBSERVATION_KINDS: &[&str] = &[
	"pod_started",
	"pod_gone",
	"termination_confirmed",
	"volume_gone",
	"snapshot_uploaded",
	"volume_resized",
	"node_gone",
	"orphan_observed",
];

impl ObservationKind {
	pub fn code(&self) -> &'static str {
		match self {
			Self::PodStarted { .. } => "pod_started",
			Self::PodGone { .. } => "pod_gone",
			Self::TerminationConfirmed { .. } => "termination_confirmed",
			Self::VolumeGone { .. } => "volume_gone",
			Self::SnapshotUploaded { .. } => "snapshot_uploaded",
			Self::VolumeResized { .. } => "volume_resized",
			Self::NodeGone { .. } => "node_gone",
			Self::OrphanObserved { .. } => "orphan_observed",
		}
	}
}

/// One report from the Runner about a Pod incarnation and Run lease.
/// The ids come from the object's labels; a node or orphan report has none.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Observation {
	/// The Execution Pod row.
	pub pod_id: Option<Uuid>,
	pub authority: Option<RunAuthority>,
	pub pod_generation: Option<NonZeroU64>,
	pub observed_at: DateTime<Utc>,
	#[serde(flatten)]
	pub kind: ObservationKind,
}

/// How long a volume without a server row is kept before it is deleted
/// (#1731 R2-Q5). A Pod without a row is deleted at once.
pub const ORPHAN_VOLUME_GRACE: chrono::Duration = chrono::Duration::hours(24);

/// When an orphan should be deleted, given when it was first observed.
pub fn orphan_deadline(orphan: OrphanKind, first_seen: DateTime<Utc>) -> DateTime<Utc> {
	match orphan {
		OrphanKind::Pod => first_seen,
		OrphanKind::Volume => first_seen + ORPHAN_VOLUME_GRACE,
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// The fixture the Runner's tests also read: the shared wire contract.
	#[test]
	fn the_shared_fixture_covers_every_kind() {
		let fixture = include_str!("../../../tests/fixtures/runner_observations.json");
		let observations: Vec<Observation> = serde_json::from_str(fixture).unwrap();
		let mut kinds: Vec<_> = observations.iter().map(|o| o.kind.code()).collect();
		kinds.sort_unstable();
		kinds.dedup();
		let mut listed = OBSERVATION_KINDS.to_vec();
		listed.sort_unstable();
		assert_eq!(kinds, listed);
		let raw: Vec<serde_json::Value> = serde_json::from_str(fixture).unwrap();
		for (value, observation) in raw.into_iter().zip(&observations) {
			assert_eq!(serde_json::to_value(observation).unwrap(), value);
		}
	}

	#[test]
	fn orphan_pods_go_at_once_and_volumes_after_a_day() {
		let seen = DateTime::UNIX_EPOCH;
		assert_eq!(orphan_deadline(OrphanKind::Pod, seen), seen);
		assert_eq!(
			orphan_deadline(OrphanKind::Volume, seen),
			seen + chrono::Duration::hours(24)
		);
	}
}
