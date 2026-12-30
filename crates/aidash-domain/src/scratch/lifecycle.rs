//! The state machines of a Task's execution storage (#1731).
//!
//! The server's database is the only source of truth for these states, and
//! [`next`] is the only function that changes them. It takes the whole
//! [`Slot`] of one Task Layer (its Pod, checkpoints and storage growth) and
//! one [`Event`], and returns the new slot plus the [`Command`]s the server
//! must carry out. The Runner reports [`Observation`]s and decides nothing.
//!
//! Four machines live in a slot. Their relations are guards in this file:
//! - every Task Layer volume is owned by its Execution Pod (ADR 0278), so a
//!   live Pod is held in `Draining` during `Saving` and `Unsaved` and is not
//!   deleted until its final checkpoint is saved in `BlobStore`, or until a
//!   person discards the Layer;
//! - an unpreventable Pod loss loses its Pod-owned volume and enters
//!   `Recovering` to verify the newest saved checkpoint;
//! - a Task that ends stops its Pod at its stop time (after the pre-stop
//!   checkpoint guard);
//! - growth is withdrawn when the Layer leaves `Active`;
//! - the reservation follows the volume and is returned when it is gone.
//!
//! A saved checkpoint also carries the materialization of its Checkpoint
//! Tree (ADR 0255). It is orthogonal to every machine above: no Pod stop,
//! Stow, Release, hand-over or newer checkpoint aborts it, and its failure
//! never makes the checkpoint unsaved. Only losing the checkpoint (Missing),
//! discarding the Layer or forgetting its rows ends it.
pub mod layer;
pub mod materialization;
pub mod observation;
pub mod pod;
pub mod resolver;

pub use layer::{
	Checkpoint, CheckpointState, Layer, LayerState, Outcome, Purpose, SAVE_ATTEMPTS, Storage,
	StorageState,
};
pub use materialization::{
	CheckpointTree, DERIVATION_FORMAT, MATERIALIZE_ATTEMPTS, Materialization, MaterializationError,
	MaterializationErrorKind, MaterializationState, materialize_backoff,
};
pub use observation::{CheckpointKey, Observation, ObservationKind, PodEndReason};
pub use pod::{Incarnation, Pod, PodState};
pub use resolver::{
	LayerWaitResolver, PodActivity, PodWaitResolver, SlotActivity, SlotWaitResolver,
};

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use std::num::NonZeroU64;
use uuid::Uuid;

/// A state that waits for an outside report this long is reported once per
/// Layer (#1731 R2-Q4).
pub const WAIT_WARNING: Duration = Duration::minutes(10);
/// How long a Pod runs no command before it stops (ADR 0181).
pub const IDLE_STOP: Duration = Duration::minutes(5);

/// One Task Layer with everything whose state depends on it.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Slot {
	pub layer: Layer,
	pub pod: Option<Pod>,
	/// In capture order; the last one for a Task generation is its newest.
	pub checkpoints: Vec<Checkpoint>,
	pub storage: Storage,
	/// The phase the slot entered last and when; warnings count from here.
	pub phase: Option<(Phase, DateTime<Utc>)>,
	pub warned: bool,
}

/// The states that decide whether a slot is waiting for an outside report.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Phase {
	pub layer: LayerState,
	pub pod: Option<PodState>,
	pub retiring: bool,
	pub storage: StorageState,
}

impl Phase {
	fn waits(self) -> bool {
		matches!(
			self.layer,
			LayerState::Saving | LayerState::Recovering | LayerState::Releasing
		) || matches!(self.pod, Some(PodState::Provisioning | PodState::Draining))
			|| self.retiring
			|| self.storage == StorageState::Growing
	}
}

/// Something the server decided or learned.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Event {
	/// The Task needs its Pod. `pod_id` names the row to create if none exists.
	Place {
		pod_id: Uuid,
	},
	/// The Task waits; Stow the Layer to free its storage.
	Wait,
	/// The Task ended. Its Pod stops at `stop_at` (ADR 0181).
	TaskEnded {
		stop_at: DateTime<Utc>,
	},
	/// A Participant replaced under the same id continues in this Layer
	/// (ADR 0194).
	HandedOver {
		task_id: Uuid,
	},
	/// A Stint ended; capture its checkpoint.
	StintEnded {
		stint_id: Uuid,
	},
	/// A copy of the Layer is needed (child placement or Stint rebase) without
	/// blocking under a Space lock (#1735). A capture already asked for answers
	/// it.
	CopyNeeded {
		id: Uuid,
	},
	/// A copy with everything written so far is needed: the Fold of a completing
	/// Task reads it by this id ([`Slot::copy_since`]). A capture already asked
	/// for may be older, so it does not answer this one (#2710).
	FreshCopyNeeded {
		id: Uuid,
	},
	/// Ask the Runner to stop an idle Pod (`quiesce_layer`) before capturing a
	/// copy for Stint rebase (#1735).
	IdleStop,
	/// A snapshot request failed. `counted` is false when the Runner was
	/// unreachable.
	SaveFailed {
		task_generation: NonZeroU64,
		checkpoint: CheckpointKey,
		counted: bool,
	},
	/// The blob store answered whether a recorded copy is there.
	CopyChecked {
		checkpoint: CheckpointKey,
		present: bool,
	},
	/// A person asks an Unsaved Layer to try again.
	SaveAgain,
	/// A person discards an Unsaved or Recovering Layer.
	Discard,
	/// The Thread was deleted.
	ThreadDeleted,
	/// The storage policy wants `target` bytes; `fits` says whether the pool
	/// and the Space have room now.
	GrowthWanted {
		target: u64,
		fits: bool,
	},
	/// The Runner definitively refused the growth.
	GrowthRefused,
	/// A storage sample: `urgent` holds writes, `recovered` may lift the hold.
	Sample {
		urgent: bool,
		recovered: bool,
	},
	/// Server clock.
	Tick,
	/// A base-image update window or immediate replacement decision (ADR 0235).
	BaseUpdate {
		stop_at: DateTime<Utc>,
	},
	Observed(Observation),
	/// A consumer needs the Checkpoint Tree of the checkpoint stored as
	/// `checkpoint`. A request for a checkpoint still being captured starts
	/// once it is saved; concurrent requests coalesce into one derivation.
	MaterializationRequested {
		checkpoint: Uuid,
	},
	/// Maintenance found a pending materialization without its command.
	MaterializationRequeued {
		checkpoint: Uuid,
	},
	/// The Materializer published the tree.
	Materialized {
		checkpoint: Uuid,
		tree: CheckpointTree,
	},
	/// The Tenant's storage cannot hold the tree now.
	MaterializationBlocked {
		checkpoint: Uuid,
		detail: String,
	},
	/// The archive could not be derived.
	MaterializationFailed {
		checkpoint: Uuid,
		kind: MaterializationErrorKind,
		detail: String,
	},
}

impl Event {
	pub fn name(&self) -> &'static str {
		match self {
			Self::Place { .. } => "place",
			Self::Wait => "wait",
			Self::TaskEnded { .. } => "task_ended",
			Self::HandedOver { .. } => "handed_over",
			Self::StintEnded { .. } => "stint_ended",
			Self::CopyNeeded { .. } => "copy_needed",
			Self::FreshCopyNeeded { .. } => "fresh_copy_needed",
			Self::IdleStop => "idle_stop",
			Self::SaveFailed { .. } => "save_failed",
			Self::CopyChecked { .. } => "copy_checked",
			Self::SaveAgain => "save_again",
			Self::Discard => "discard",
			Self::ThreadDeleted => "thread_deleted",
			Self::GrowthWanted { .. } => "growth_wanted",
			Self::GrowthRefused => "growth_refused",
			Self::Sample { .. } => "sample",
			Self::Tick => "tick",
			Self::BaseUpdate { .. } => "base_update",
			Self::Observed(_) => "observed",
			Self::MaterializationRequested { .. } => "materialization_requested",
			Self::MaterializationRequeued { .. } => "materialization_requeued",
			Self::Materialized { .. } => "materialized",
			Self::MaterializationBlocked { .. } => "materialization_blocked",
			Self::MaterializationFailed { .. } => "materialization_failed",
		}
	}
}

/// Work the server carries out after committing the new slot.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Command {
	/// Start an incarnation. `claim_uid` names the volume it must mount; the
	/// Runner refuses with `layer_gone` rather than make a blank one in its
	/// place. Without a claim it makes the volume. `restore` names the copy a
	/// Stowed Layer starts from; the placement brings its files (ADR 0255 §2c).
	EnsurePod {
		pod_generation: NonZeroU64,
		task_generation: NonZeroU64,
		claim_uid: Option<String>,
		restore: Option<String>,
		fresh: bool,
	},
	StopPod {
		pod_generation: NonZeroU64,
	},
	/// Ask the Runner to stop the Pod only if no process is live (`quiesce_layer`).
	IdleStop {
		pod_generation: NonZeroU64,
	},
	/// Delete an incarnation that ended without proof it stopped.
	DeletePod {
		pod_generation: NonZeroU64,
	},
	/// Delete a quiet Warm Pod row.
	ForgetPod,
	TakeSnapshot {
		checkpoint: CheckpointKey,
		task_generation: NonZeroU64,
	},
	VerifyCopy {
		checkpoint: CheckpointKey,
		digest: String,
	},
	DeleteVolume {
		claim_uid: Option<String>,
	},
	ExpandVolume {
		target: u64,
	},
	/// Give back the growth increment that was never confirmed.
	WithdrawGrowth,
	/// The volume is gone; its storage reservation returns to the Space.
	ReturnReservation,
	/// The next Stint starts from the Space Base because the earlier work
	/// was lost or discarded and no copy exists.
	NoticeFreshStart,
	/// The slot waited `WAIT_WARNING` in `phase`.
	Warn {
		phase: Phase,
		since: DateTime<Utc>,
	},
	/// Delete the Layer row; the Thread is gone.
	ForgetLayer,
	/// Derive the Checkpoint Tree of the stored checkpoint `checkpoint_id`.
	/// Run only by the dedicated Materializer, never by the Layer outbox.
	MaterializeCheckpoint {
		checkpoint_id: Uuid,
	},
}

impl Command {
	/// The command runs on the dedicated Materializer loop.
	pub fn materializes(&self) -> bool {
		matches!(self, Self::MaterializeCheckpoint { .. })
	}
}

/// A report the reducer dropped. Counted, not warned about.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Ignored {
	/// About an older generation or claim.
	Stale,
	/// Already applied.
	Duplicate,
	/// Not about this slot.
	Unrelated,
	/// Impossible in this state; a sign of a Runner fault.
	Unexpected,
}

/// A server event that the transition table does not allow.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{event} is not allowed while the Task Layer is {state}", state = .state.as_str())]
pub struct Refusal {
	pub event: &'static str,
	pub state: LayerState,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Step {
	pub slot: Slot,
	pub commands: Vec<Command>,
	pub ignored: Option<Ignored>,
}

impl Slot {
	pub fn new(layer: Layer) -> Self {
		Self {
			layer,
			pod: None,
			checkpoints: Vec::new(),
			storage: Storage::default(),
			phase: None,
			warned: false,
		}
	}

	pub fn current_phase(&self) -> Phase {
		Phase {
			layer: self.layer.state,
			pod: self.pod.as_ref().map(|pod| pod.state),
			retiring: self
				.pod
				.as_ref()
				.is_some_and(|pod| !pod.retiring.is_empty()),
			storage: self.storage.state,
		}
	}

	fn pod_quiet(&self) -> bool {
		self.pod.as_ref().is_none_or(Pod::quiet)
	}

	/// Whether a copy can be asked for. A Layer in any other state is already
	/// being saved, or has nothing new to save.
	fn can_copy(&self) -> bool {
		self.layer.mounted() && self.layer.state == LayerState::Active
	}

	fn pod_live(&self) -> bool {
		self.pod.as_ref().is_some_and(|pod| pod.state.live())
	}

	/// Whether the live Pod is held in `Draining` with no retiring writers,
	/// ready to stream its pre-stop final checkpoint (ADR 0278).
	pub(super) fn ready_for_final_snapshot(&self) -> bool {
		self.pod
			.as_ref()
			.is_some_and(|pod| pod.state == PodState::Draining && pod.retiring.is_empty())
	}

	fn checkpoint_mut(&mut self, key: CheckpointKey) -> Option<&mut Checkpoint> {
		self.checkpoints.iter_mut().find(|c| c.key == key)
	}

	/// The checkpoint stored as `id`.
	pub fn checkpoint_by_id(&self, id: Uuid) -> Option<&Checkpoint> {
		self.checkpoints.iter().find(|c| c.id == Some(id))
	}

	fn checkpoint_by_id_mut(&mut self, id: Uuid) -> Option<&mut Checkpoint> {
		self.checkpoints.iter_mut().find(|c| c.id == Some(id))
	}

	/// The newest copy in the blob store.
	pub fn newest_saved(&self) -> Option<&Checkpoint> {
		self.checkpoints
			.iter()
			.rev()
			.find(|c| c.state == CheckpointState::Saved)
	}

	/// The newest saved copy that holds everything written before the copy
	/// `asked` was asked for ([`Event::FreshCopyNeeded`]): that copy or a later
	/// one. `None` while it is still to come.
	///
	/// A Layer that was being saved already was asked for none, so its final
	/// copy is the one to read ([`Slot::resting_copy`]).
	pub fn copy_since(&self, asked: Uuid) -> Option<&Checkpoint> {
		if self.rests() {
			return self.resting_copy();
		}
		let since = self
			.checkpoints
			.iter()
			.position(|c| c.key == CheckpointKey::Copy(asked))?;
		self.checkpoints[since..]
			.iter()
			.rev()
			.find(|c| c.state == CheckpointState::Saved)
	}

	/// The saved copy that holds all a Layer holds while no sandbox writes to
	/// it, which is what its next volume starts from. `None` while a sandbox has
	/// the volume: whatever it wrote is saved in the final copy of its Pod
	/// before the volume goes (ADR 0278). Also `None` for a Layer that never had
	/// a copy.
	pub fn resting_copy(&self) -> Option<&Checkpoint> {
		if !self.rests() {
			return None;
		}
		let restore = self
			.layer
			.restore
			.as_ref()
			.filter(|_| !self.layer.has_volume);
		self.checkpoints.iter().rev().find(|c| {
			c.state == CheckpointState::Saved
				&& restore.is_none_or(|digest| c.digest.as_ref() == Some(digest))
		})
	}

	/// Whether nothing written to the Layer is still to be saved: no sandbox has
	/// mounted its volume, or the final copy is safe and the volume is going.
	fn rests(&self) -> bool {
		!self.layer.mounted() || self.layer.state == LayerState::Releasing
	}

	/// A delayed idle stop must never quiesce a replacement Pod.
	pub fn can_stop_idle(&self, generation: NonZeroU64) -> bool {
		self.layer.state == LayerState::Active
			&& self.layer.has_volume
			&& self.layer.claim_uid.is_some()
			&& self.pod.as_ref().is_some_and(|p| {
				p.generation == generation
					&& matches!(p.state, PodState::Provisioning | PodState::Running)
			})
	}

	/// Only the request for the current Task generation can still produce
	/// a usable answer. An outbox row may predate an idle stop.
	pub fn can_snapshot(&self, key: CheckpointKey, generation: NonZeroU64) -> bool {
		self.layer.has_volume
			&& self.layer.task_generation == generation
			&& self
				.checkpoints
				.iter()
				.any(|c| c.key == key && c.state == CheckpointState::Pending && c.requested)
	}

	fn final_key(&self) -> CheckpointKey {
		CheckpointKey::Final(self.layer.task_generation)
	}
}

/// Apply one event to a slot.
pub fn next(slot: &Slot, event: &Event, now: DateTime<Utc>) -> Result<Step, Refusal> {
	let was_quiet = slot.pod_quiet();
	let was_releasing = slot.layer.state == LayerState::Releasing;
	let mut run = Run {
		slot: slot.clone(),
		commands: Vec::new(),
		ignored: None,
		now,
	};
	run.apply(event)?;
	// A Pod stop advances both fences. Replace outstanding snapshot
	// requests only while a live Pod still owns the volume.
	if run.slot.layer.task_generation != slot.layer.task_generation
		&& run.slot.layer.state == LayerState::Active
		&& run.slot.layer.has_volume
		&& run.slot.pod_live()
	{
		for copy in &mut run.slot.checkpoints {
			if copy.requested && !matches!(copy.key, CheckpointKey::Final(_)) {
				copy.request(now, run.slot.layer.task_generation);
				run.commands.push(Command::TakeSnapshot {
					checkpoint: copy.key,
					task_generation: run.slot.layer.task_generation,
				});
			}
		}
	}
	run.settle(was_releasing, was_quiet);
	run.settle_materializations();
	run.track_phase(matches!(event, Event::Tick));
	Ok(Step {
		slot: run.slot,
		commands: run.commands,
		ignored: run.ignored,
	})
}

struct Run {
	slot: Slot,
	commands: Vec<Command>,
	ignored: Option<Ignored>,
	now: DateTime<Utc>,
}

impl Run {
	fn refuse(&self, event: &Event) -> Refusal {
		Refusal {
			event: event.name(),
			state: self.slot.layer.state,
		}
	}

	fn ignore(&mut self, why: Ignored) {
		self.ignored.get_or_insert(why);
	}

	fn apply(&mut self, event: &Event) -> Result<(), Refusal> {
		let state = self.slot.layer.state;
		match event {
			Event::Place { pod_id } => {
				if self.slot.layer.task_ended
					|| !matches!(state, LayerState::Active | LayerState::Stowed)
				{
					return Err(self.refuse(event));
				}
				self.place(*pod_id);
			}
			Event::Wait => match state {
				LayerState::Active if !self.slot.layer.task_ended => {
					self.slot.layer.state = LayerState::Saving;
					self.slot.layer.purpose = Some(Purpose::Stow);
					self.quiesce_or_drain_for_saving();
				}
				LayerState::Stowed | LayerState::Saving => self.ignore(Ignored::Duplicate),
				_ => return Err(self.refuse(event)),
			},
			Event::TaskEnded { stop_at } => self.task_ended(*stop_at),
			Event::HandedOver { task_id } => self.hand_over(*task_id),
			Event::StintEnded { stint_id } => self.request_copy(CheckpointKey::Stint(*stint_id)),
			Event::CopyNeeded { id } => {
				let coming = self.slot.can_copy()
					&& self
						.slot
						.checkpoints
						.iter()
						.any(|c| c.state == CheckpointState::Pending);
				if coming {
					self.ignore(Ignored::Duplicate);
				} else {
					self.request_copy(CheckpointKey::Copy(*id));
				}
			}
			Event::FreshCopyNeeded { id } => self.request_copy(CheckpointKey::Copy(*id)),
			Event::IdleStop => {
				if let Some(pod_generation) = self.slot.pod.as_ref().map(|p| p.generation)
					&& self.slot.can_stop_idle(pod_generation)
				{
					self.commands.push(Command::IdleStop { pod_generation });
				} else {
					self.ignore(Ignored::Unexpected);
				}
			}
			Event::SaveFailed {
				task_generation,
				checkpoint,
				counted,
			} => {
				if *task_generation != self.slot.layer.task_generation {
					self.ignore(Ignored::Stale);
				} else {
					self.save_failed(*checkpoint, *counted);
				}
			}
			Event::CopyChecked {
				checkpoint,
				present,
			} => self.copy_checked(*checkpoint, *present),
			Event::SaveAgain => {
				if state != LayerState::Unsaved {
					return Err(self.refuse(event));
				}
				self.slot.layer.state = LayerState::Saving;
				let key = self.slot.final_key();
				if let Some(checkpoint) = self.slot.checkpoint_mut(key) {
					checkpoint.state = CheckpointState::Pending;
					checkpoint.attempts = 0;
					checkpoint.end_request(None);
				}
			}
			Event::Discard => {
				// Only a person, and only after the Task ended: a running or
				// waiting Task still needs its Layer.
				if !matches!(state, LayerState::Unsaved | LayerState::Recovering)
					|| !self.slot.layer.task_ended
				{
					return Err(self.refuse(event));
				}
				self.slot.layer.discarded = true;
			}
			Event::ThreadDeleted => {
				self.slot.layer.thread_deleted = true;
				self.slot.layer.discarded = true;
				if !self.slot.layer.task_ended {
					self.task_ended(self.now);
				}
			}
			Event::GrowthWanted { target, fits } => {
				let running = self
					.slot
					.pod
					.as_ref()
					.is_some_and(|pod| pod.state == PodState::Running);
				if state != LayerState::Active || !running {
					self.ignore(Ignored::Unexpected);
				} else if self.slot.storage.state == StorageState::Growing {
					self.ignore(Ignored::Duplicate);
				} else if *fits {
					self.slot.storage.state = StorageState::Growing;
					self.slot.storage.target = Some(*target);
					self.commands
						.push(Command::ExpandVolume { target: *target });
				} else {
					self.slot.storage.state = StorageState::Short;
					self.slot.storage.target = Some(*target);
				}
			}
			Event::GrowthRefused => {
				if self.slot.storage.state == StorageState::Growing {
					self.withdraw_growth();
				} else {
					self.ignore(Ignored::Duplicate);
				}
			}
			Event::Sample { urgent, recovered } => {
				let storage = &mut self.slot.storage;
				if *urgent {
					storage.held = true;
					storage.clear_since = None;
				} else if *recovered && storage.held {
					let since = *storage.clear_since.get_or_insert(self.now);
					if self.now - since >= layer::HOLD_CLEARS_AFTER {
						storage.held = false;
						storage.clear_since = None;
					}
				} else {
					storage.clear_since = None;
				}
			}
			Event::Tick => self.tick(),
			Event::BaseUpdate { stop_at } => {
				let now = self.now;
				let mut due = false;
				self.with_pod(|pod, _| {
					due = pod.record_stop_deadline(*stop_at, now);
				});
				if due {
					self.stop_deadline_due();
				}
			}
			Event::Observed(observation) => self.observe(observation),
			Event::MaterializationRequested { checkpoint } => {
				self.request_materialization(*checkpoint);
			}
			Event::MaterializationRequeued { checkpoint } => {
				let pending = self.slot.checkpoint_by_id(*checkpoint).is_some_and(|c| {
					c.state == CheckpointState::Saved
						&& c.materialization.state == MaterializationState::Pending
				});
				if pending {
					self.commands.push(Command::MaterializeCheckpoint {
						checkpoint_id: *checkpoint,
					});
				} else {
					self.ignore(Ignored::Stale);
				}
			}
			Event::Materialized { checkpoint, tree } => {
				let now = self.now;
				match self.publishable(*checkpoint) {
					Some(entry) => {
						let m = &mut entry.materialization;
						m.state = MaterializationState::Ready;
						m.tree = Some(*tree);
						m.error = None;
						m.updated_at = Some(now);
					}
					None => self.ignore(Ignored::Stale),
				}
			}
			Event::MaterializationBlocked { checkpoint, detail } => {
				let now = self.now;
				match self.publishable(*checkpoint) {
					Some(entry) => {
						let m = &mut entry.materialization;
						m.state = MaterializationState::QuotaBlocked;
						m.error = Some(MaterializationError {
							kind: MaterializationErrorKind::Quota,
							detail: detail.clone(),
						});
						m.updated_at = Some(now);
					}
					None => self.ignore(Ignored::Stale),
				}
			}
			Event::MaterializationFailed {
				checkpoint,
				kind,
				detail,
			} => self.materialization_failed(*checkpoint, *kind, detail),
		}
		Ok(())
	}

	/// A saved checkpoint whose materialization the current worker may
	/// still settle. Anything else is a late answer.
	fn publishable(&mut self, id: Uuid) -> Option<&mut Checkpoint> {
		self.slot.checkpoint_by_id_mut(id).filter(|c| {
			c.state == CheckpointState::Saved
				&& c.digest.is_some()
				&& c.materialization.state == MaterializationState::Pending
		})
	}

	fn request_materialization(&mut self, id: Uuid) {
		let now = self.now;
		if self.slot.layer.discarded {
			self.ignore(Ignored::Unexpected);
			return;
		}
		let Some(entry) = self.slot.checkpoint_by_id_mut(id) else {
			self.ignore(Ignored::Stale);
			return;
		};
		match entry.state {
			CheckpointState::Saved => {
				if Self::start_materialization(entry, now) {
					self.commands
						.push(Command::MaterializeCheckpoint { checkpoint_id: id });
				} else {
					self.ignore(Ignored::Duplicate);
				}
			}
			// Still being captured: the request starts once it is saved.
			CheckpointState::Pending | CheckpointState::Lost => {
				let m = &mut entry.materialization;
				if m.requested_at.is_some() {
					self.ignore(Ignored::Duplicate);
				} else {
					m.requested_at = Some(now);
					m.updated_at = Some(now);
				}
			}
			CheckpointState::Missing => self.ignore(Ignored::Stale),
		}
	}

	/// Move a saved checkpoint's materialization to `Pending`. False when it
	/// is already pending (requests coalesce) or settled for good.
	fn start_materialization(entry: &mut Checkpoint, now: DateTime<Utc>) -> bool {
		let m = &mut entry.materialization;
		match m.state {
			MaterializationState::NotRequested | MaterializationState::QuotaBlocked => {
				m.state = MaterializationState::Pending;
				m.error = None;
				m.requested_at.get_or_insert(now);
				m.updated_at = Some(now);
				true
			}
			MaterializationState::Pending
			| MaterializationState::Ready
			| MaterializationState::Failed => false,
		}
	}

	fn materialization_failed(&mut self, id: Uuid, kind: MaterializationErrorKind, detail: &str) {
		let now = self.now;
		let Some(entry) = self.publishable(id) else {
			self.ignore(Ignored::Stale);
			return;
		};
		let m = &mut entry.materialization;
		m.attempts = m.attempts.saturating_add(1);
		m.error = Some(MaterializationError {
			kind,
			detail: detail.to_owned(),
		});
		m.updated_at = Some(now);
		if kind.permanent() || m.attempts >= MATERIALIZE_ATTEMPTS {
			m.state = MaterializationState::Failed;
		} else {
			// Stays pending; the seam delays the repeated command by
			// `materialize_backoff(attempts)`.
			self.commands
				.push(Command::MaterializeCheckpoint { checkpoint_id: id });
		}
	}

	fn with_pod(&mut self, change: impl FnOnce(&mut Pod, &mut pod::PodEffects)) {
		let Some(pod) = self.slot.pod.as_mut() else {
			return;
		};
		let mut effects = pod::PodEffects::default();
		change(pod, &mut effects);
		self.absorb(effects);
	}

	fn absorb(&mut self, effects: pod::PodEffects) {
		self.commands.extend(effects.commands);
		if let Some(why) = effects.ignored {
			self.ignore(why);
		}
		if effects.ended {
			// The Task fence follows the Pod's (ADR 0181).
			self.slot.layer.task_generation = self.slot.layer.task_generation.saturating_add(1);
		}
	}

	fn place(&mut self, pod_id: Uuid) {
		let task_id = self.slot.layer.task_id;
		let pod = self
			.slot
			.pod
			.get_or_insert_with(|| Pod::new(pod_id, Some(task_id)));
		if pod.place(task_id).is_err() {
			self.ignore(Ignored::Duplicate);
			return;
		}
		let pod_generation = pod.generation;
		let layer = &mut self.slot.layer;
		let (restore, fresh) = if layer.state == LayerState::Stowed {
			layer.state = LayerState::Active;
			layer.has_volume = true;
			layer.claim_uid = None;
			let restore = layer.restore.take();
			let fresh = restore.is_none();
			(restore, fresh)
		} else {
			(None, false)
		};
		self.commands.push(Command::EnsurePod {
			pod_generation,
			task_generation: layer.task_generation,
			claim_uid: layer.claim_uid.clone(),
			restore,
			fresh,
		});
	}

	/// Hold a live Pod in `Draining` while its pre-stop checkpoint is captured,
	/// or delete it directly when no sandbox ever claimed a volume or the Layer
	/// was discarded (ADR 0278).
	fn quiesce_or_drain_for_saving(&mut self) {
		if self.slot.layer.has_volume
			&& self.slot.layer.claim_uid.is_some()
			&& !self.slot.layer.discarded
		{
			self.with_pod(|pod, _| pod.quiesce());
		} else {
			self.with_pod(Pod::drain);
		}
	}

	/// Apply a Pod stop deadline that is due now. An `Active` Layer with a live
	/// Pod-owned volume stows through `Saving` so uncommitted writes are saved
	/// before the Pod is replaced (ADR 0278).
	fn stop_deadline_due(&mut self) {
		if self.slot.layer.state == LayerState::Active
			&& self.slot.layer.has_volume
			&& self.slot.layer.claim_uid.is_some()
			&& !self.slot.layer.discarded
		{
			self.slot.layer.state = LayerState::Saving;
			self.slot.layer.purpose = Some(Purpose::Stow);
		}
		if self.slot.layer.state == LayerState::Saving {
			self.quiesce_or_drain_for_saving();
		} else if self.slot.layer.state != LayerState::Unsaved {
			self.with_pod(Pod::drain);
		}
	}

	fn task_ended(&mut self, stop_at: DateTime<Utc>) {
		let layer = &mut self.slot.layer;
		if layer.task_ended {
			self.ignore(Ignored::Duplicate);
			return;
		}
		layer.task_ended = true;
		match layer.state {
			LayerState::Active => {
				layer.state = LayerState::Saving;
				layer.purpose = Some(Purpose::End);
			}
			LayerState::Stowed => {
				layer.state = LayerState::Released;
				layer.outcome = Some(Outcome::of_release(layer, layer.restore.is_some()));
			}
			LayerState::Saving
			| LayerState::Unsaved
			| LayerState::Recovering
			| LayerState::Releasing => layer.purpose = Some(Purpose::End),
			LayerState::Released => {}
		}
		let now = self.now;
		let mut due = false;
		self.with_pod(|pod, effects| {
			pod.stop_at = Some(stop_at);
			due = pod.tick_lease(now, effects);
		});
		if due {
			self.stop_deadline_due();
		}
	}

	fn hand_over(&mut self, task_id: Uuid) {
		self.with_pod(|pod, effects| {
			if pod.state.live() {
				pod.end(PodState::Stopped, false, effects);
			}
			pod.task_id = Some(task_id);
			pod.stop_at = None;
		});
		// A final copy belongs to exactly one Task generation. Preserve saved
		// history, but retire pending requests and their retry timers.
		self.slot.checkpoints.retain(|copy| {
			!matches!(copy.key, CheckpointKey::Final(_))
				|| !matches!(copy.state, CheckpointState::Pending | CheckpointState::Lost)
		});
		let newest = self.slot.newest_saved().and_then(|c| c.digest.clone());
		let layer = &mut self.slot.layer;
		layer.task_id = task_id;
		layer.task_generation = layer.task_generation.saturating_add(1);
		layer.task_ended = false;
		layer.purpose = None;
		layer.outcome = None;
		// Pod-owned ephemeral volumes never outlive their Execution Pod
		// (ADR 0278): handing over ends the predecessor Pod and its volume,
		// so the successor resumes from the newest saved Checkpoint Tree.
		if layer.state != LayerState::Stowed {
			layer.restore = newest;
		}
		if layer.has_volume {
			self.commands.push(Command::ReturnReservation);
		}
		let layer = &mut self.slot.layer;
		layer.claim_uid = None;
		layer.has_volume = false;
		layer.state = LayerState::Stowed;
		if layer.restore.is_none() && (layer.lost || layer.discarded) {
			self.commands.push(Command::NoticeFreshStart);
		}
		// Discard was the previous owner's decision. The notice above still
		// needs that fact, but it must never release the successor's Layer.
		self.slot.layer.discarded = false;
	}

	fn request_copy(&mut self, key: CheckpointKey) {
		if !self.slot.can_copy() {
			self.ignore(Ignored::Unexpected);
			return;
		}
		if self.slot.checkpoints.iter().any(|c| c.key == key) {
			self.ignore(Ignored::Duplicate);
			return;
		}
		let mut checkpoint = Checkpoint::pending(key);
		checkpoint.request(self.now, self.slot.layer.task_generation);
		self.slot.checkpoints.push(checkpoint);
		self.commands.push(Command::TakeSnapshot {
			checkpoint: key,
			task_generation: self.slot.layer.task_generation,
		});
	}

	fn save_failed(&mut self, key: CheckpointKey, counted: bool) {
		let now = self.now;
		let final_key = self.slot.final_key();
		let saving = self.slot.layer.state == LayerState::Saving;
		let Some(checkpoint) = self.slot.checkpoint_mut(key) else {
			self.ignore(Ignored::Stale);
			return;
		};
		if checkpoint.state != CheckpointState::Pending || !checkpoint.requested {
			self.ignore(Ignored::Duplicate);
			return;
		}
		if !counted {
			checkpoint.end_request(Some(now + layer::UNCOUNTED_RETRY));
			return;
		}
		checkpoint.attempts += 1;
		checkpoint.state = CheckpointState::Lost;
		checkpoint.end_request(Some(now + layer::save_backoff(checkpoint.attempts)));
		if key == final_key && saving && checkpoint.attempts >= SAVE_ATTEMPTS {
			checkpoint.retry_at = None;
			self.slot.layer.state = LayerState::Unsaved;
		}
	}

	fn copy_checked(&mut self, key: CheckpointKey, present: bool) {
		if self.slot.layer.state != LayerState::Recovering {
			self.ignore(Ignored::Duplicate);
			return;
		}
		let Some(checkpoint) = self.slot.checkpoint_mut(key) else {
			self.ignore(Ignored::Stale);
			return;
		};
		if present {
			let digest = checkpoint.digest.clone();
			self.resolve_recovery(digest);
		} else {
			checkpoint.state = CheckpointState::Missing;
			checkpoint.digest = None;
			self.verify_newest();
		}
	}

	/// Ask the blob store about the newest recorded copy, or give up.
	fn verify_newest(&mut self) {
		match self.slot.newest_saved() {
			Some(checkpoint) => {
				let command = Command::VerifyCopy {
					checkpoint: checkpoint.key,
					digest: checkpoint.digest.clone().unwrap_or_default(),
				};
				self.commands.push(command);
			}
			None => self.resolve_recovery(None),
		}
	}

	/// The lost volume's newest copy is `digest`, or nothing.
	fn resolve_recovery(&mut self, digest: Option<String>) {
		let layer = &mut self.slot.layer;
		if layer.task_ended || layer.discarded {
			layer.state = LayerState::Released;
			layer.outcome = Some(Outcome::of_release(layer, digest.is_some()));
		} else {
			layer.state = LayerState::Stowed;
			if digest.is_none() {
				self.commands.push(Command::NoticeFreshStart);
			}
			layer.restore = digest;
		}
		layer.purpose = None;
	}

	fn withdraw_growth(&mut self) {
		self.slot.storage.state = StorageState::Steady;
		self.slot.storage.target = None;
		self.commands.push(Command::WithdrawGrowth);
	}

	fn tick(&mut self) {
		let now = self.now;
		let mut due = false;
		self.with_pod(|pod, effects| {
			due = pod.tick_lease(now, effects);
		});
		if due {
			self.stop_deadline_due();
		}
		let can_copy = self.slot.layer.has_volume && self.slot.pod_live();
		let task_generation = self.slot.layer.task_generation;
		let mut requests = Vec::new();
		for checkpoint in &mut self.slot.checkpoints {
			checkpoint.expire_request(now);
			let due = !checkpoint.requested
				&& matches!(
					checkpoint.state,
					CheckpointState::Pending | CheckpointState::Lost
				) && checkpoint.retry_at.is_some_and(|at| at <= now);
			// A final copy waits for the Pod to enter `Draining`; `settle` asks.
			if !due || matches!(checkpoint.key, CheckpointKey::Final(_)) {
				continue;
			}
			if can_copy {
				checkpoint.request(now, task_generation);
				requests.push(Command::TakeSnapshot {
					checkpoint: checkpoint.key,
					task_generation,
				});
			} else {
				checkpoint.state = CheckpointState::Missing;
			}
		}
		self.commands.extend(requests);
	}

	fn observe(&mut self, observation: &Observation) {
		if observation
			.task_layer_id
			.is_some_and(|id| id != self.slot.layer.id)
		{
			self.ignore(Ignored::Unrelated);
			return;
		}
		let now = self.now;
		match &observation.kind {
			ObservationKind::PodStarted { claim_uid, .. } => {
				let before = self.slot.pod.as_ref().map(|pod| pod.generation);
				self.with_pod(|pod, effects| {
					pod.observe(observation.pod_generation, &observation.kind, now, effects);
				});
				let applied = self.ignored.is_none() && before.is_some();
				// A Task can end while its Pod still starts. That Pod runs until its
				// stop time, so its volume needs the final checkpoint too. A Pod
				// already told to stop cannot give one.
				let serves = match self.slot.layer.state {
					LayerState::Active => true,
					LayerState::Saving => self
						.slot
						.pod
						.as_ref()
						.is_some_and(|pod| pod.state == PodState::Running),
					_ => false,
				};
				if applied && self.slot.layer.has_volume && serves {
					self.slot.layer.claim_uid = Some(claim_uid.clone());
				}
				if self.slot.pod.is_none() {
					self.ignore(Ignored::Unrelated);
				}
			}
			ObservationKind::PodGone { .. }
			| ObservationKind::TerminationConfirmed { .. }
			| ObservationKind::NodeGone { .. } => {
				if self.slot.pod.is_none() {
					self.ignore(Ignored::Unrelated);
				}
				self.with_pod(|pod, effects| {
					pod.observe(observation.pod_generation, &observation.kind, now, effects);
				});
			}
			ObservationKind::VolumeGone { claim_uid } => {
				self.volume_gone(claim_uid.as_deref(), observation.task_generation);
			}
			ObservationKind::SnapshotUploaded {
				checkpoint, digest, ..
			} => {
				if observation
					.task_generation
					.is_some_and(|g| g != self.slot.layer.task_generation)
					|| matches!(checkpoint, CheckpointKey::Final(g) if *g != self.slot.layer.task_generation)
				{
					self.ignore(Ignored::Stale);
					return;
				}
				let discarded = self.slot.layer.discarded;
				let Some(entry) = self.slot.checkpoint_mut(*checkpoint) else {
					self.ignore(Ignored::Stale);
					return;
				};
				if entry.state == CheckpointState::Saved {
					self.ignore(Ignored::Duplicate);
					return;
				}
				entry.state = CheckpointState::Saved;
				entry.digest = Some(digest.clone());
				entry.end_request(None);
				// A tree asked for while the copy was being taken starts now.
				let now = self.now;
				if entry.materialization.requested_at.is_some()
					&& let Some(id) = entry.id
					&& !discarded && Self::start_materialization(entry, now)
				{
					self.commands
						.push(Command::MaterializeCheckpoint { checkpoint_id: id });
				}
			}
			ObservationKind::VolumeResized { bytes } => {
				if observation.task_generation != Some(self.slot.layer.task_generation)
					|| !self.slot.layer.has_volume
				{
					self.ignore(Ignored::Stale);
					return;
				}
				let storage = &self.slot.storage;
				if storage.state == StorageState::Growing
					&& storage.target.is_some_and(|target| *bytes >= target)
				{
					self.slot.storage.state = StorageState::Steady;
					self.slot.storage.target = None;
				} else {
					self.ignore(Ignored::Duplicate);
				}
			}
			ObservationKind::OrphanObserved { .. } => self.ignore(Ignored::Unrelated),
		}
	}

	fn emit_stop_pod(&mut self) {
		if !self
			.commands
			.iter()
			.any(|c| matches!(c, Command::StopPod { .. }))
		{
			self.with_pod(Pod::force_drain);
		}
	}

	fn volume_gone(&mut self, claim: Option<&str>, task_generation: Option<NonZeroU64>) {
		let layer = &mut self.slot.layer;
		if !layer.has_volume {
			self.ignore(Ignored::Duplicate);
			return;
		}
		// Hand-over can keep the same volume. A reply about the old
		// Task cannot release its successor's reservation even when the
		// UID matches. A claim-only inventory report still identifies
		// the volume. Without a UID the current generation is mandatory.
		let stale = match claim {
			Some(_) => {
				layer.claim_uid.as_deref() != claim
					|| task_generation.is_some_and(|generation| generation != layer.task_generation)
			}
			None => task_generation != Some(layer.task_generation),
		};
		if stale {
			self.ignore(Ignored::Stale);
			return;
		}
		layer.has_volume = false;
		layer.claim_uid = None;
		self.commands.push(Command::ReturnReservation);
		match layer.state {
			LayerState::Releasing => {
				let saved = self.slot.newest_saved().and_then(|c| c.digest.clone());
				let layer = &mut self.slot.layer;
				// A saved copy covers this volume, so one that vanished
				// before it is no longer what the Layer is missing.
				layer.lost &= saved.is_none();
				if layer.purpose == Some(Purpose::Stow) && !layer.task_ended {
					layer.state = LayerState::Stowed;
					if saved.is_none() && layer.lost {
						self.commands.push(Command::NoticeFreshStart);
					}
					layer.restore = saved;
				} else {
					layer.state = LayerState::Released;
					layer.outcome = Some(Outcome::of_release(layer, saved.is_some()));
				}
				layer.purpose = None;
			}
			LayerState::Active | LayerState::Saving | LayerState::Unsaved => {
				layer.state = LayerState::Recovering;
				layer.lost = true;
				for checkpoint in &mut self.slot.checkpoints {
					if checkpoint.state != CheckpointState::Saved {
						checkpoint.state = CheckpointState::Missing;
						checkpoint.end_request(None);
					}
				}
				self.emit_stop_pod();
				if self.slot.layer.discarded {
					self.resolve_recovery(None);
				} else {
					self.verify_newest();
				}
			}
			LayerState::Recovering => {
				if self.slot.layer.discarded {
					self.resolve_recovery(None);
				} else {
					self.verify_newest();
				}
			}
			LayerState::Stowed | LayerState::Released => {}
		}
	}

	/// Guards between the machines, applied after every event.
	fn settle(&mut self, was_releasing: bool, was_quiet: bool) {
		// A sandbox needs its volume.
		if !self.slot.layer.has_volume {
			self.with_pod(Pod::drain);
		}
		let quiet = self.slot.pod_quiet();
		let layer_state = self.slot.layer.state;
		if layer_state == LayerState::Saving && self.slot.layer.purpose == Some(Purpose::Stow) {
			self.quiesce_or_drain_for_saving();
		}
		if layer_state == LayerState::Saving && !self.slot.layer.discarded {
			if self.slot.layer.claim_uid.is_none() {
				// No sandbox ever reported this volume, so no Stint wrote to it and
				// there is nothing new to save. Stay in `Saving` while the Pod drains;
				// once quiet, release the empty reservation without a final snapshot.
				if quiet {
					self.slot.layer.state = LayerState::Releasing;
					self.commands
						.push(Command::DeleteVolume { claim_uid: None });
				}
			} else if self.slot.ready_for_final_snapshot() {
				// Pre-stop checkpoint guard (ADR 0278): capture and verify the final
				// checkpoint from the live `Draining` Pod before deleting the Pod.
				let key = self.slot.final_key();
				let task_generation = self.slot.layer.task_generation;
				let now = self.now;
				if self.slot.checkpoint_mut(key).is_none() {
					self.slot.checkpoints.push(Checkpoint::pending(key));
				}
				let checkpoint = self.slot.checkpoint_mut(key).expect("pushed above");
				let due = checkpoint.retry_at.is_none_or(|at| at <= now);
				match checkpoint.state {
					CheckpointState::Pending | CheckpointState::Lost
						if !checkpoint.requested && due =>
					{
						checkpoint.request(now, task_generation);
						self.commands.push(Command::TakeSnapshot {
							checkpoint: key,
							task_generation,
						});
					}
					CheckpointState::Saved => {
						self.slot.layer.state = LayerState::Releasing;
						self.emit_stop_pod();
					}
					_ => {}
				}
			} else if quiet && self.slot.layer.has_volume {
				// The Pod ended while `Saving`. `absorb()` already incremented
				// `task_generation` when the Pod ended (ADR 0181), so the
				// just-ended incarnation's final checkpoint is
				// `task_generation - 1`. If that checkpoint was saved, finish
				// deleting the volume; otherwise the Pod-owned volume was lost
				// with the Pod even if an earlier stow saved an older `Final`.
				let ended_final = self
					.slot
					.layer
					.task_generation
					.get()
					.checked_sub(1)
					.and_then(NonZeroU64::new)
					.map(CheckpointKey::Final);
				let final_saved = ended_final.is_some_and(|key| {
					self.slot
						.checkpoints
						.iter()
						.any(|c| c.key == key && c.state == CheckpointState::Saved)
				});
				if final_saved {
					self.slot.layer.state = LayerState::Releasing;
					self.commands.push(Command::DeleteVolume {
						claim_uid: self.slot.layer.claim_uid.clone(),
					});
				} else {
					self.begin_ephemeral_loss_recovery();
				}
			}
		} else if matches!(layer_state, LayerState::Active | LayerState::Unsaved)
			&& !self.slot.layer.discarded
			&& self.slot.layer.has_volume
			&& self.slot.layer.claim_uid.is_some()
			&& self.slot.pod.is_some()
			&& quiet
		{
			// Unpreventable Pod loss (OOM, eviction, node loss, or lapsed lease):
			// its Pod-owned ephemeral volume cannot be mounted by another Pod.
			self.begin_ephemeral_loss_recovery();
		}
		if was_releasing
			&& !was_quiet
			&& quiet && self.slot.layer.state == LayerState::Releasing
			&& self.slot.layer.has_volume
		{
			// The Pod stopped after the pre-stop checkpoint guard or discard;
			// confirm its Pod-owned volume is gone to release the reservation.
			self.commands.push(Command::DeleteVolume {
				claim_uid: self.slot.layer.claim_uid.clone(),
			});
		}
		if quiet
			&& self.slot.layer.discarded
			&& self.slot.layer.state == LayerState::Recovering
			&& !self.slot.layer.has_volume
		{
			self.resolve_recovery(None);
		}
		let layer = &self.slot.layer;
		if layer.discarded
			&& !matches!(
				layer.state,
				LayerState::Releasing | LayerState::Released | LayerState::Recovering
			) {
			if layer.has_volume {
				self.slot.layer.state = LayerState::Releasing;
				self.slot.layer.purpose = Some(Purpose::End);
				if self.slot.pod_live() {
					self.emit_stop_pod();
				} else if quiet {
					self.commands.push(Command::DeleteVolume {
						claim_uid: self.slot.layer.claim_uid.clone(),
					});
				}
			} else if quiet {
				self.slot.layer.state = LayerState::Released;
				self.slot.layer.outcome = Some(Outcome::Discarded);
			}
		}
		if self.slot.layer.state != LayerState::Active
			&& self.slot.storage.state != StorageState::Steady
		{
			self.withdraw_growth();
		}
		if self.slot.layer.state == LayerState::Released && self.slot.layer.thread_deleted {
			self.commands.push(Command::ForgetLayer);
		}
	}

	/// Record that an unpreventable Pod loss destroyed its Pod-owned ephemeral
	/// volume, return the volume reservation, and verify the newest saved
	/// checkpoint (ADR 0278).
	fn begin_ephemeral_loss_recovery(&mut self) {
		self.slot.layer.state = LayerState::Recovering;
		self.slot.layer.lost = true;
		self.slot.layer.has_volume = false;
		self.slot.layer.claim_uid = None;
		self.commands.push(Command::ReturnReservation);
		for checkpoint in &mut self.slot.checkpoints {
			if checkpoint.state != CheckpointState::Saved {
				checkpoint.state = CheckpointState::Missing;
				checkpoint.end_request(None);
			}
		}
		if self.slot.layer.discarded {
			self.resolve_recovery(None);
		} else {
			self.verify_newest();
		}
	}

	/// The materialization guard, applied after every event: a checkpoint
	/// that is not saved has no pending, paused or published tree, and a
	/// discarded Layer's in-flight requests end (ADR 0255 §3c). A command
	/// already queued for an invalidated request finds it no longer pending
	/// and is dropped; a late worker's publication is refused the same way.
	fn settle_materializations(&mut self) {
		let now = self.now;
		let discarded = self.slot.layer.discarded;
		for checkpoint in &mut self.slot.checkpoints {
			let m = &mut checkpoint.materialization;
			match checkpoint.state {
				// A published tree stays: it is immutable and its blobs are
				// owned by its versions. Only in-flight work ends.
				CheckpointState::Saved => {
					if discarded
						&& m.state != MaterializationState::Ready
						&& (m.in_flight() || m.requested_at.is_some())
					{
						m.invalidate(now);
					}
				}
				CheckpointState::Missing => m.invalidate(now),
				// Still being captured: only a deferred request may wait here.
				CheckpointState::Pending | CheckpointState::Lost => {
					if !matches!(
						m.state,
						MaterializationState::NotRequested | MaterializationState::Failed
					) || (discarded && m.requested_at.is_some())
					{
						let requested = m.requested_at;
						m.invalidate(now);
						if !discarded {
							m.requested_at = requested;
						}
					}
				}
			}
			debug_assert!(
				checkpoint.consistent(),
				"inconsistent materialization {checkpoint:?}"
			);
		}
	}

	fn track_phase(&mut self, tick: bool) {
		let phase = self.slot.current_phase();
		match self.slot.phase {
			Some((previous, since)) if previous == phase => {
				if tick && phase.waits() && !self.slot.warned && self.now - since >= WAIT_WARNING {
					self.slot.warned = true;
					self.commands.push(Command::Warn { phase, since });
				}
			}
			_ => {
				self.slot.phase = Some((phase, self.now));
				self.slot.warned = false;
			}
		}
	}
}

#[cfg(test)]
mod tests;
