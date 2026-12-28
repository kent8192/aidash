//! Task Layer, checkpoint and storage states (#1731).
use super::materialization::Materialization;
use super::observation::CheckpointKey;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::num::NonZeroU64;
use uuid::Uuid;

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

/// Where a Task Layer is in its life. Retry counts, block reasons and the
/// release outcome are attached data, not states.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LayerState {
	/// The Task can use it; its volume exists, with or without a running Pod.
	Active,
	/// The Task waits or will start again, and the Layer has no volume. The
	/// next placement starts from the newest saved copy, or from the Space
	/// Base when there is none. Reached by a Stow.
	Stowed,
	/// The newest copy is being saved so that the volume may go.
	Saving,
	/// Saving failed too often; a person decides. Nothing removes it on a timer.
	Unsaved,
	/// The volume disappeared; the newest recorded copy is being verified.
	Recovering,
	/// The copy is safe (or a person discarded the Layer); the volume is
	/// being deleted.
	Releasing,
	/// The Task ended and the Layer holds no volume. Its stored copy stays
	/// until a participant clears it or the Thread is deleted.
	Released,
}

text_enum!(LayerState {
	Active => "active",
	Stowed => "stowed",
	Saving => "saving",
	Unsaved => "unsaved",
	Recovering => "recovering",
	Releasing => "releasing",
	Released => "released",
});

/// Why the volume is going: a Stow keeps the Task, a Release ends the Layer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Purpose {
	Stow,
	End,
}

text_enum!(Purpose { Stow => "stow", End => "end" });

/// What a Released Layer kept.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
	/// Its newest copy.
	Saved,
	/// Nothing: a person discarded it or deleted the Thread.
	Discarded,
	/// Only what was saved before its volume vanished, if anything.
	Missing,
	/// Nothing, and nothing was lost: no sandbox ever used its volume.
	Empty,
}

text_enum!(Outcome {
	Saved => "saved",
	Discarded => "discarded",
	Missing => "missing",
	Empty => "empty",
});

impl Outcome {
	/// The outcome of a Release that keeps `saved`, if any.
	pub fn of_release(layer: &Layer, saved: bool) -> Self {
		match (layer.discarded, saved, layer.lost) {
			(true, _, _) => Self::Discarded,
			(false, true, _) => Self::Saved,
			(false, false, true) => Self::Missing,
			(false, false, false) => Self::Empty,
		}
	}
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Layer {
	pub id: Uuid,
	pub task_id: Uuid,
	/// The Task fence. It advances when a Pod incarnation ends and on a
	/// hand-over.
	pub task_generation: NonZeroU64,
	pub state: LayerState,
	pub purpose: Option<Purpose>,
	pub outcome: Option<Outcome>,
	pub task_ended: bool,
	/// A person, or the deletion of the Thread, discarded the Layer.
	pub discarded: bool,
	pub thread_deleted: bool,
	pub has_volume: bool,
	/// Known once a Pod reports the volume it mounted; a sandbox writes
	/// only after that.
	pub claim_uid: Option<String>,
	/// A volume of this Layer vanished before it was saved.
	pub lost: bool,
	/// The copy the next placement restores from, when the Layer is Stowed.
	pub restore: Option<String>,
}

impl Layer {
	pub fn new(id: Uuid, task_id: Uuid) -> Self {
		Self {
			id,
			task_id,
			task_generation: NonZeroU64::MIN,
			state: LayerState::Active,
			purpose: None,
			outcome: None,
			task_ended: false,
			discarded: false,
			thread_deleted: false,
			has_volume: true,
			claim_uid: None,
			lost: false,
			restore: None,
		}
	}

	/// Whether a sandbox is known to have mounted the volume. One that is only
	/// asked for has no claim yet, and nothing was written to it.
	pub fn mounted(&self) -> bool {
		self.has_volume && self.claim_uid.is_some()
	}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckpointState {
	/// Requested or waiting for its retry time.
	Pending,
	/// In the blob store under `digest`.
	Saved,
	/// A counted failure; retried after a backoff.
	Lost,
	/// Neither a copy nor the volume exists.
	Missing,
}

text_enum!(CheckpointState {
	Pending => "pending",
	Saved => "saved",
	Lost => "lost",
	Missing => "missing",
});

/// Counted failures before a final save gives up and waits for a person.
pub const SAVE_ATTEMPTS: u32 = 5;

/// The wait before retry `attempts`: 1, 2, 4, 8, 16 minutes.
pub fn save_backoff(attempts: u32) -> chrono::Duration {
	chrono::Duration::minutes(1 << attempts.saturating_sub(1).min(4))
}

/// The wait before an uncounted retry, such as an unreachable Runner.
pub const UNCOUNTED_RETRY: chrono::Duration = chrono::Duration::seconds(10);

/// A snapshot request with no answer this long is asked again, uncounted:
/// the answer was lost with a restarted server or Runner.
pub const ANSWER_DEADLINE: chrono::Duration = chrono::Duration::minutes(30);

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Checkpoint {
	/// The stored row. An on-demand copy is named by its key; a Stint or
	/// final copy gets its id when the seam first stores it.
	#[serde(default)]
	pub id: Option<Uuid>,
	pub key: CheckpointKey,
	pub state: CheckpointState,
	pub digest: Option<String>,
	pub attempts: u32,
	/// A snapshot request is outstanding.
	pub requested: bool,
	/// While `requested`, the answer deadline; otherwise the next attempt.
	pub retry_at: Option<DateTime<Utc>>,
	/// Its Checkpoint Tree (ADR 0255), orthogonal to `state`.
	#[serde(default)]
	pub materialization: Materialization,
	/// The Task generation the outstanding request was sent under. A reply
	/// from another generation is stale.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub request_generation: Option<NonZeroU64>,
}

impl Checkpoint {
	pub fn pending(key: CheckpointKey) -> Self {
		Self {
			id: match key {
				CheckpointKey::Copy(id) => Some(id),
				CheckpointKey::Stint(_) | CheckpointKey::Final(_) => None,
			},
			key,
			state: CheckpointState::Pending,
			digest: None,
			attempts: 0,
			requested: false,
			retry_at: None,
			materialization: Materialization::default(),
			request_generation: None,
		}
	}

	/// The invariants the database CHECKs on `execution_layer_checkpoints`
	/// (ADR 0255 §3a): only a saved checkpoint with a digest has a pending,
	/// paused or published tree, and a published tree names its outputs.
	pub fn consistent(&self) -> bool {
		use super::materialization::MaterializationState as M;
		let saved = self.state == CheckpointState::Saved && self.digest.is_some();
		let state = match self.materialization.state {
			M::Ready => saved && self.materialization.tree.is_some(),
			M::Pending | M::QuotaBlocked => saved,
			M::NotRequested | M::Failed => true,
		};
		let unsaved_free = self.state == CheckpointState::Saved
			|| matches!(self.materialization.state, M::NotRequested | M::Failed);
		state
			&& unsaved_free
			&& (self.materialization.state == M::Ready) == self.materialization.tree.is_some()
	}

	/// Mark a snapshot request as sent at `now` under `task_generation`.
	pub fn request(&mut self, now: DateTime<Utc>, task_generation: NonZeroU64) {
		self.state = CheckpointState::Pending;
		self.requested = true;
		self.retry_at = Some(now + ANSWER_DEADLINE);
		self.request_generation = Some(task_generation);
	}

	/// No request is outstanding any more, so none has a generation either:
	/// the rows give one back only while `requested`.
	pub fn end_request(&mut self, retry_at: Option<DateTime<Utc>>) {
		self.requested = false;
		self.request_generation = None;
		self.retry_at = retry_at;
	}

	/// A request whose answer never came may be sent again.
	pub fn expire_request(&mut self, now: DateTime<Utc>) {
		if self.requested && self.retry_at.is_some_and(|at| at <= now) {
			self.end_request(Some(now));
		}
	}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StorageState {
	/// Measured; no growth wanted.
	Steady,
	/// Growth wanted, but neither the pool nor the Space has room.
	Short,
	/// Growth requested; waiting for the volume and filesystem to grow.
	Growing,
}

text_enum!(StorageState {
	Steady => "steady",
	Short => "short",
	Growing => "growing",
});

/// How long a recovered sample must last before the write hold lifts.
pub const HOLD_CLEARS_AFTER: chrono::Duration = chrono::Duration::seconds(10);

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Storage {
	pub state: StorageState,
	pub target: Option<u64>,
	/// Writes are held because the volume is almost full.
	pub held: bool,
	pub clear_since: Option<DateTime<Utc>>,
}

impl Default for Storage {
	fn default() -> Self {
		Self {
			state: StorageState::Steady,
			target: None,
			held: false,
			clear_since: None,
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn every_state_round_trips_through_its_text() {
		for state in LayerState::ALL {
			assert_eq!(LayerState::parse(state.as_str()), Some(*state));
		}
		for state in CheckpointState::ALL {
			assert_eq!(CheckpointState::parse(state.as_str()), Some(*state));
		}
		for state in StorageState::ALL {
			assert_eq!(StorageState::parse(state.as_str()), Some(*state));
		}
		assert_eq!(Outcome::parse("missing"), Some(Outcome::Missing));
		assert_eq!(Purpose::parse("stow"), Some(Purpose::Stow));
		assert_eq!(LayerState::parse("lost"), None);
	}

	#[test]
	fn retakes_back_off_one_to_sixteen_minutes() {
		let waits: Vec<_> = (1..=6).map(|n| save_backoff(n).num_minutes()).collect();
		assert_eq!(waits, [1, 2, 4, 8, 16, 16]);
	}
}
