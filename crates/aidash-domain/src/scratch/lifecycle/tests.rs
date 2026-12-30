use super::*;
use chrono::Duration;

mod materialization;

const POD: Uuid = Uuid::from_u128(1);
const TASK: Uuid = Uuid::from_u128(2);
const LAYER: Uuid = Uuid::from_u128(3);

fn at(seconds: i64) -> DateTime<Utc> {
	DateTime::UNIX_EPOCH + Duration::seconds(seconds)
}

fn observed(slot: &Slot, kind: ObservationKind) -> Event {
	observed_about(
		slot.pod.as_ref().map(|pod| pod.generation),
		slot.layer.task_generation,
		kind,
	)
}

fn observed_about(
	pod_generation: Option<NonZeroU64>,
	task_generation: NonZeroU64,
	kind: ObservationKind,
) -> Event {
	Event::Observed(Observation {
		pod_id: Some(POD),
		task_layer_id: Some(LAYER),
		pod_generation,
		task_generation: Some(task_generation),
		observed_at: at(0),
		kind,
	})
}

struct Script {
	slot: Slot,
	commands: Vec<Command>,
}

impl Script {
	fn new() -> Self {
		Self {
			slot: Slot::new(Layer::new(LAYER, TASK)),
			commands: Vec::new(),
		}
	}

	fn run(&mut self, event: Event, now: i64) -> Option<Ignored> {
		let step = next(&self.slot, &event, at(now)).expect("allowed");
		self.slot = step.slot;
		self.commands = step.commands;
		// The seam names a new Stint or final copy with its row id.
		for (index, checkpoint) in self.slot.checkpoints.iter_mut().enumerate() {
			if checkpoint.id.is_none() {
				checkpoint.id = Some(Uuid::from_u128(
					0xc0de_0000 + now as u128 * 64 + index as u128,
				));
			}
		}
		// The database CHECKs on `execution_layer_checkpoints` hold after
		// every step the seam would store.
		for checkpoint in &self.slot.checkpoints {
			assert!(checkpoint.consistent(), "{checkpoint:?} after {event:?}");
			// The rows give a request's generation back only while it is outstanding.
			assert_eq!(
				checkpoint.requested,
				checkpoint.request_generation.is_some(),
				"{checkpoint:?} after {event:?}"
			);
		}
		step.ignored
	}

	fn see(&mut self, kind: ObservationKind, now: i64) -> Option<Ignored> {
		let event = observed(&self.slot, kind);
		self.run(event, now)
	}

	fn running() -> Self {
		let mut script = Self::new();
		script.run(Event::Place { pod_id: POD }, 0);
		script.see(
			ObservationKind::PodStarted {
				uid: "u1".into(),
				node: "n1".into(),
				ready: true,
				claim_uid: "c1".into(),
			},
			1,
		);
		assert_eq!(script.slot.pod.as_ref().unwrap().state, PodState::Running);
		script
	}

	fn renew(&mut self, now: i64) {
		self.see(
			ObservationKind::PodStarted {
				uid: "u1".into(),
				node: "n1".into(),
				ready: true,
				claim_uid: "c1".into(),
			},
			now,
		);
	}

	fn stopped(&mut self, now: i64) {
		self.see(
			ObservationKind::TerminationConfirmed { uid: "u1".into() },
			now,
		);
	}

	fn final_key(&self) -> CheckpointKey {
		CheckpointKey::Final(self.slot.layer.task_generation)
	}

	fn saved(&mut self, checkpoint: CheckpointKey, digest: &str, now: i64) {
		self.see(
			ObservationKind::SnapshotUploaded {
				checkpoint,
				digest: digest.into(),
				bytes: 10,
			},
			now,
		);
	}

	/// The copy that is read for the copy `asked`.
	fn since(&self, asked: Uuid) -> Option<&str> {
		self.slot
			.copy_since(asked)
			.and_then(|copy| copy.digest.as_deref())
	}

	/// The copy that holds all the Layer holds.
	fn resting(&self) -> Option<&str> {
		self.slot
			.resting_copy()
			.and_then(|copy| copy.digest.as_deref())
	}

	/// Resume the stowed Layer in a second Pod, up to its first report.
	fn resume(&mut self, now: i64) {
		self.run(Event::Place { pod_id: POD }, now);
		self.see(
			ObservationKind::PodStarted {
				uid: "u2".into(),
				node: "n1".into(),
				ready: true,
				claim_uid: "c2".into(),
			},
			now + 1,
		);
		assert_eq!(self.slot.pod.as_ref().unwrap().state, PodState::Running);
	}
}

#[test]
fn an_ended_task_saves_before_its_pod_stops_then_returns_its_reservation() {
	let mut script = Script::running();
	script.run(Event::TaskEnded { stop_at: at(5) }, 2);
	assert_eq!(script.slot.layer.state, LayerState::Saving);
	assert!(script.commands.is_empty(), "the Pod keeps running until 5");

	// Pre-stop checkpoint guard (ADR 0278): at stop_at, the Pod enters Draining
	// and captures Final while still alive; StopPod is NOT sent yet.
	script.run(Event::Tick, 5);
	assert_eq!(script.slot.pod.as_ref().unwrap().state, PodState::Draining);
	let key = script.final_key();
	assert_eq!(
		script.commands,
		[Command::TakeSnapshot {
			checkpoint: key,
			task_generation: script.slot.layer.task_generation,
		}]
	);

	// Only after Final is Saved does Releasing emit StopPod.
	script.see(
		ObservationKind::SnapshotUploaded {
			checkpoint: key,
			digest: "d1".into(),
			bytes: 10,
		},
		6,
	);
	assert_eq!(script.slot.layer.state, LayerState::Releasing);
	assert!(matches!(script.commands[..], [Command::StopPod { .. }]));

	script.stopped(7);
	assert_eq!(script.slot.layer.state, LayerState::Releasing);
	assert_eq!(
		script.commands,
		[Command::DeleteVolume {
			claim_uid: Some("c1".into())
		}]
	);

	script.see(
		ObservationKind::VolumeGone {
			claim_uid: Some("c1".into()),
		},
		8,
	);
	assert_eq!(script.slot.layer.state, LayerState::Released);
	assert_eq!(script.slot.layer.outcome, Some(Outcome::Saved));
	assert_eq!(script.commands, [Command::ReturnReservation]);
}

#[test]
fn a_waiting_task_stows_and_restores_from_its_copy() {
	let mut script = Script::running();
	script.run(Event::Wait, 2);
	let key = script.final_key();
	assert_eq!(script.slot.pod.as_ref().unwrap().state, PodState::Draining);
	assert_eq!(
		script.commands,
		[Command::TakeSnapshot {
			checkpoint: key,
			task_generation: script.slot.layer.task_generation,
		}]
	);
	script.see(
		ObservationKind::SnapshotUploaded {
			checkpoint: key,
			digest: "d1".into(),
			bytes: 10,
		},
		3,
	);
	assert!(matches!(script.commands[..], [Command::StopPod { .. }]));
	script.stopped(4);
	assert_eq!(
		script.commands,
		[Command::DeleteVolume {
			claim_uid: Some("c1".into())
		}]
	);
	script.see(ObservationKind::VolumeGone { claim_uid: None }, 5);
	assert_eq!(script.slot.layer.state, LayerState::Stowed);

	script.run(Event::Place { pod_id: POD }, 6);
	assert_eq!(script.slot.layer.state, LayerState::Active);
	assert!(matches!(
		&script.commands[..],
		[Command::EnsurePod { restore: Some(digest), fresh: false, .. }] if digest == "d1"
	));
}

#[test]
fn five_counted_failures_keep_pod_alive_in_unsaved_until_discard() {
	let mut script = Script::running();
	script.run(Event::TaskEnded { stop_at: at(2) }, 2);
	let mut now = 2;
	for attempt in 1..=SAVE_ATTEMPTS {
		let key = script.final_key();
		script.run(
			Event::SaveFailed {
				task_generation: script.slot.layer.task_generation,
				checkpoint: key,
				counted: true,
			},
			now,
		);
		if attempt < SAVE_ATTEMPTS {
			let wait = layer::save_backoff(attempt).num_seconds();
			let target = now + wait;
			while now + 20 < target {
				now += 20;
				script.renew(now);
			}
			now = target;
			script.run(Event::Tick, now);
			assert!(
				matches!(script.commands.first(), Some(Command::TakeSnapshot { .. })),
				"retry {attempt}: {:?}",
				script.commands
			);
			script.renew(now);
		}
	}
	assert_eq!(script.slot.layer.state, LayerState::Unsaved);
	assert_eq!(
		script.slot.pod.as_ref().unwrap().state,
		PodState::Draining,
		"the Pod stays alive in Unsaved so a person can SaveAgain"
	);
	script.renew(now + 20);
	script.run(Event::Tick, now + 25);
	assert_eq!(script.slot.layer.state, LayerState::Unsaved, "no timer");

	script.run(Event::Discard, now + 26);
	assert_eq!(script.slot.layer.state, LayerState::Releasing);
	assert!(matches!(script.commands[..], [Command::StopPod { .. }]));
	script.stopped(now + 27);
	assert_eq!(
		script.commands,
		[Command::DeleteVolume {
			claim_uid: Some("c1".into())
		}]
	);
	script.see(ObservationKind::VolumeGone { claim_uid: None }, now + 28);
	assert_eq!(script.slot.layer.outcome, Some(Outcome::Discarded));
	script.run(
		Event::HandedOver {
			task_id: Uuid::from_u128(12),
		},
		now + 29,
	);
	assert!(!script.slot.layer.discarded);
	assert_eq!(script.slot.layer.state, LayerState::Stowed);
	assert!(script.commands.contains(&Command::NoticeFreshStart));
	script.run(Event::Place { pod_id: POD }, now + 30);
	assert_eq!(script.slot.layer.state, LayerState::Active);
}

#[test]
fn an_uncounted_failure_retries_soon_without_giving_up() {
	let mut script = Script::running();
	script.run(Event::TaskEnded { stop_at: at(2) }, 2);
	for round in 0..20 {
		let key = script.final_key();
		let now = 4 + round * 10;
		script.renew(now);
		script.run(
			Event::SaveFailed {
				task_generation: script.slot.layer.task_generation,
				checkpoint: key,
				counted: false,
			},
			now,
		);
		script.run(Event::Tick, now + 10);
		assert!(matches!(
			script.commands[..],
			[Command::TakeSnapshot { .. }]
		));
		script.renew(now + 10);
	}
	assert_eq!(script.slot.layer.state, LayerState::Saving);
}

#[test]
fn a_vanished_volume_recovers_from_its_newest_verified_copy() {
	let mut script = Script::running();
	script.run(
		Event::StintEnded {
			stint_id: Uuid::from_u128(9),
		},
		2,
	);
	let stint = CheckpointKey::Stint(Uuid::from_u128(9));
	script.see(
		ObservationKind::SnapshotUploaded {
			checkpoint: stint,
			digest: "s9".into(),
			bytes: 1,
		},
		3,
	);
	script.run(Event::TaskEnded { stop_at: at(4) }, 4);
	// Unpreventable Pod loss destroys the Pod-owned ephemeral volume and
	// immediately returns the reservation and verifies the newest saved copy.
	script.see(
		ObservationKind::PodGone {
			uid: "u1".into(),
			reason: PodEndReason::Oom,
		},
		5,
	);
	assert_eq!(script.slot.layer.state, LayerState::Recovering);
	assert!(!script.slot.layer.has_volume);
	assert!(script.commands.contains(&Command::ReturnReservation));
	assert!(script.commands.contains(&Command::VerifyCopy {
		checkpoint: stint,
		digest: "s9".into()
	}));
	for event in [Event::Discard, Event::ThreadDeleted] {
		let discarded = next(&script.slot, &event, at(7)).unwrap();
		assert_eq!(discarded.slot.layer.state, LayerState::Released);
		assert_eq!(discarded.slot.layer.outcome, Some(Outcome::Discarded));
		assert_eq!(
			discarded.commands.contains(&Command::ForgetLayer),
			matches!(event, Event::ThreadDeleted)
		);
	}
	script.run(
		Event::CopyChecked {
			checkpoint: stint,
			present: true,
		},
		7,
	);
	assert_eq!(script.slot.layer.state, LayerState::Released);
	assert_eq!(script.slot.layer.outcome, Some(Outcome::Saved));
}

#[test]
fn a_vanished_volume_without_a_copy_is_released_as_missing() {
	let mut script = Script::running();
	script.run(Event::TaskEnded { stop_at: at(2) }, 2);
	script.see(
		ObservationKind::VolumeGone {
			claim_uid: Some("c1".into()),
		},
		3,
	);
	assert_eq!(script.slot.layer.state, LayerState::Released);
	assert_eq!(script.slot.layer.outcome, Some(Outcome::Missing));
	assert!(script.commands.contains(&Command::ReturnReservation));
}

#[test]
fn a_copy_of_a_new_volume_ends_the_report_of_the_vanished_one() {
	let gone = |script: &mut Script, claim: &str, now| {
		script.see(
			ObservationKind::VolumeGone {
				claim_uid: Some(claim.into()),
			},
			now,
		)
	};
	let mut script = Script::running();
	gone(&mut script, "c1", 2);
	assert!(script.slot.layer.lost);
	assert_eq!(script.slot.layer.state, LayerState::Stowed);
	assert!(script.commands.contains(&Command::NoticeFreshStart));

	// The next volume starts afresh. While nothing saved it, what the first
	// one held is still gone for good.
	script.stopped(3);
	script.run(Event::Place { pod_id: POD }, 40);
	script.see(
		ObservationKind::PodStarted {
			uid: "u2".into(),
			node: "n1".into(),
			ready: true,
			claim_uid: "c2".into(),
		},
		41,
	);
	assert!(script.slot.layer.has_volume && script.slot.layer.lost);

	script.run(Event::TaskEnded { stop_at: at(42) }, 42);
	script.see(
		ObservationKind::SnapshotUploaded {
			checkpoint: script.final_key(),
			digest: "d2".into(),
			bytes: 10,
		},
		43,
	);
	script.see(
		ObservationKind::TerminationConfirmed { uid: "u2".into() },
		44,
	);
	gone(&mut script, "c2", 45);
	assert_eq!(script.slot.layer.outcome, Some(Outcome::Saved));
	assert!(!script.slot.layer.lost);
}

#[test]
fn a_report_about_another_claim_is_stale() {
	let mut script = Script::running();
	let ignored = script.see(
		ObservationKind::VolumeGone {
			claim_uid: Some("other".into()),
		},
		2,
	);
	assert_eq!(ignored, Some(Ignored::Stale));
	assert_eq!(script.slot.layer.state, LayerState::Active);

	// Before the Pod reports its claim, a named claim may be an earlier
	// volume: dropping it keeps the new one from leaking.
	let mut script = Script::new();
	script.run(Event::Place { pod_id: POD }, 0);
	let ignored = script.see(
		ObservationKind::VolumeGone {
			claim_uid: Some("c0".into()),
		},
		1,
	);
	assert_eq!(ignored, Some(Ignored::Stale));
	assert!(script.slot.layer.has_volume);
}

#[test]
fn a_hand_over_stows_for_checkpoint_restore_and_fences_the_old_pod() {
	let mut script = Script::running();
	let stint = Uuid::from_u128(9);
	script.run(Event::StintEnded { stint_id: stint }, 2);
	script.see(
		ObservationKind::SnapshotUploaded {
			checkpoint: CheckpointKey::Stint(stint),
			digest: "s9".into(),
			bytes: 1,
		},
		2,
	);
	script.run(Event::TaskEnded { stop_at: at(100) }, 2);
	let before = script.slot.layer.task_generation;
	let new_task = Uuid::from_u128(7);
	script.run(Event::HandedOver { task_id: new_task }, 3);
	assert_eq!(script.slot.layer.state, LayerState::Stowed);
	assert_eq!(script.slot.layer.restore.as_deref(), Some("s9"));
	assert!(!script.slot.layer.has_volume);
	assert_eq!(script.slot.layer.task_id, new_task);
	assert!(script.slot.layer.task_generation > before);
	assert!(!script.slot.layer.task_ended);
	let pod = script.slot.pod.as_ref().unwrap();
	assert_eq!(pod.retiring.len(), 1);
	assert_eq!(pod.stop_at, None);
	assert!(
		script
			.commands
			.iter()
			.any(|c| matches!(c, Command::DeletePod { .. }))
	);
	assert!(script.commands.contains(&Command::ReturnReservation));

	// A final copy asked for before the hand-over belongs to the old Task.
	let mut script = Script::running();
	script.run(Event::TaskEnded { stop_at: at(2) }, 2);
	let old_key = script.final_key();
	script.run(Event::HandedOver { task_id: new_task }, 4);
	let ignored = script.see(
		ObservationKind::SnapshotUploaded {
			checkpoint: old_key,
			digest: "f0".into(),
			bytes: 1,
		},
		5,
	);
	assert_eq!(ignored, Some(Ignored::Stale));
}

#[test]
fn a_hand_over_while_releasing_starts_from_the_copy_or_says_it_starts_fresh() {
	let mut script = Script::running();
	script.run(Event::TaskEnded { stop_at: at(2) }, 2);
	let key = script.final_key();
	script.see(
		ObservationKind::SnapshotUploaded {
			checkpoint: key,
			digest: "f1".into(),
			bytes: 1,
		},
		3,
	);
	script.stopped(4);
	assert_eq!(script.slot.layer.state, LayerState::Releasing);
	script.run(
		Event::HandedOver {
			task_id: Uuid::from_u128(7),
		},
		5,
	);
	assert_eq!(script.slot.layer.state, LayerState::Stowed);
	assert_eq!(script.slot.layer.restore.as_deref(), Some("f1"));
	// The volume still being deleted no longer counts against the Space.
	assert!(script.commands.contains(&Command::ReturnReservation));
	assert!(!script.commands.contains(&Command::NoticeFreshStart));
	let ignored = script.see(
		ObservationKind::VolumeGone {
			claim_uid: Some("c1".into()),
		},
		6,
	);
	assert_eq!(ignored, Some(Ignored::Duplicate));

	let mut fresh = Script::running();
	fresh.run(Event::TaskEnded { stop_at: at(2) }, 2);
	fresh.see(ObservationKind::VolumeGone { claim_uid: None }, 3);
	fresh.run(
		Event::HandedOver {
			task_id: Uuid::from_u128(7),
		},
		4,
	);
	assert_eq!(fresh.slot.layer.state, LayerState::Stowed);
	assert!(fresh.commands.contains(&Command::NoticeFreshStart));
}

#[test]
fn growth_is_withdrawn_when_the_task_ends() {
	let mut script = Script::running();
	script.run(
		Event::GrowthWanted {
			target: 4 << 30,
			fits: true,
		},
		2,
	);
	assert_eq!(script.slot.storage.state, StorageState::Growing);
	script.run(Event::TaskEnded { stop_at: at(9) }, 3);
	assert_eq!(script.slot.storage.state, StorageState::Steady);
	assert!(script.commands.contains(&Command::WithdrawGrowth));
}

#[test]
fn growth_settles_when_the_volume_reaches_the_target() {
	let mut script = Script::running();
	script.run(
		Event::GrowthWanted {
			target: 100,
			fits: false,
		},
		2,
	);
	assert_eq!(script.slot.storage.state, StorageState::Short);
	script.run(
		Event::GrowthWanted {
			target: 100,
			fits: true,
		},
		3,
	);
	assert_eq!(script.commands, [Command::ExpandVolume { target: 100 }]);
	script.see(ObservationKind::VolumeResized { bytes: 99 }, 4);
	assert_eq!(script.slot.storage.state, StorageState::Growing);
	script.see(ObservationKind::VolumeResized { bytes: 100 }, 5);
	assert_eq!(script.slot.storage.state, StorageState::Steady);
}

#[test]
fn the_write_hold_lifts_after_ten_recovered_seconds() {
	let mut script = Script::running();
	let sample = |urgent, recovered| Event::Sample { urgent, recovered };
	script.run(sample(true, false), 2);
	assert!(script.slot.storage.held);
	script.run(sample(false, true), 3);
	script.run(sample(false, true), 12);
	assert!(script.slot.storage.held);
	script.run(sample(false, true), 13);
	assert!(!script.slot.storage.held);
}

#[test]
fn a_long_wait_warns_once() {
	let mut script = Script::running();
	script.run(Event::TaskEnded { stop_at: at(2) }, 2);
	// The draining Pod's lease lapses at 31, so from 40 the slot waits for
	// proof that the old Pod is gone.
	script.run(Event::Tick, 40);
	assert!(matches!(script.commands[..], [Command::DeletePod { .. }]));
	script.run(Event::Tick, 40 + 599);
	assert!(script.commands.is_empty());
	script.run(Event::Tick, 40 + 600);
	assert!(matches!(script.commands[..], [Command::Warn { .. }]));
	script.run(Event::Tick, 40 + 1200);
	assert!(script.commands.is_empty());
}

#[test]
fn a_lapsed_lease_recovers_after_node_loss_proof() {
	let mut script = Script::running();
	script.run(Event::TaskEnded { stop_at: at(100) }, 2);
	script.run(Event::Tick, 40);
	let pod = script.slot.pod.as_ref().unwrap();
	assert_eq!(pod.state, PodState::Lost);
	assert!(
		!script
			.commands
			.iter()
			.any(|c| matches!(c, Command::TakeSnapshot { .. }))
	);
	// Once NodeGone proves the Pod stopped, its Pod-owned volume is gone with it
	// and the Layer resolves immediately without any saved copy as Missing.
	script.see(
		ObservationKind::NodeGone {
			node: "n1".into(),
			uid: None,
			boot_id: None,
		},
		41,
	);
	assert_eq!(script.slot.layer.state, LayerState::Released);
	assert_eq!(script.slot.layer.outcome, Some(Outcome::Missing));
	assert!(script.slot.layer.lost);
	assert!(!script.slot.layer.has_volume);
	assert!(script.commands.contains(&Command::ReturnReservation));
}

#[test]
fn server_events_outside_the_table_are_refused() {
	let mut script = Script::running();
	script.run(Event::TaskEnded { stop_at: at(2) }, 2);
	let refusal = next(&script.slot, &Event::Place { pod_id: POD }, at(3)).unwrap_err();
	assert_eq!(refusal.event, "place");
	assert!(next(&script.slot, &Event::Discard, at(3)).is_err());
	assert!(next(&script.slot, &Event::SaveAgain, at(3)).is_err());
}

#[test]
fn a_deleted_thread_discards_and_forgets_the_layer() {
	let mut script = Script::running();
	script.run(Event::ThreadDeleted, 2);
	assert!(matches!(script.commands[..], [Command::StopPod { .. }]));
	script.stopped(3);
	assert_eq!(script.slot.layer.state, LayerState::Releasing);
	script.see(ObservationKind::VolumeGone { claim_uid: None }, 4);
	assert_eq!(script.slot.layer.outcome, Some(Outcome::Discarded));
	assert!(script.commands.contains(&Command::ForgetLayer));
}

// Defects the model test found, pinned so that CI's random cases need not
// find them again.

#[test]
fn an_unanswered_snapshot_is_asked_again_after_its_deadline() {
	let mut script = Script::running();
	script.run(Event::TaskEnded { stop_at: at(2) }, 2);
	assert!(matches!(
		script.commands[..],
		[Command::TakeSnapshot { .. }]
	));
	let deadline = 2 + layer::ANSWER_DEADLINE.num_seconds();
	let mut now = 2;
	while now + 20 < deadline - 1 {
		now += 20;
		script.renew(now);
	}
	script.renew(deadline - 1);
	script.run(Event::Tick, deadline - 1);
	assert!(
		!script
			.commands
			.iter()
			.any(|c| matches!(c, Command::TakeSnapshot { .. }))
	);
	script.renew(deadline);
	script.run(Event::Tick, deadline);
	assert!(
		script
			.commands
			.iter()
			.any(|c| matches!(c, Command::TakeSnapshot { .. }))
	);
	assert_eq!(script.slot.checkpoints[0].attempts, 0, "not counted");
}

#[test]
fn an_unnamed_report_from_an_earlier_task_generation_is_stale() {
	let mut script = Script::running();
	let old = script.slot.layer.task_generation;
	script.run(
		Event::HandedOver {
			task_id: Uuid::from_u128(7),
		},
		2,
	);
	assert!(!script.slot.layer.has_volume);
	let event = observed_about(None, old, ObservationKind::VolumeGone { claim_uid: None });
	assert_eq!(script.run(event, 3), Some(Ignored::Duplicate));
	assert_eq!(script.slot.layer.state, LayerState::Stowed);
}

#[test]
fn a_delayed_volume_refusal_cannot_release_a_successors_new_volume() {
	let mut script = Script::running();
	let old = script.slot.layer.task_generation;
	script.run(
		Event::HandedOver {
			task_id: Uuid::from_u128(7),
		},
		2,
	);
	script.run(Event::Place { pod_id: POD }, 2);
	script.see(
		ObservationKind::PodStarted {
			uid: "u2".into(),
			node: "n1".into(),
			ready: true,
			claim_uid: "c2".into(),
		},
		2,
	);
	let missing = ObservationKind::VolumeGone {
		claim_uid: Some("c1".into()),
	};
	let after_start = script.slot.clone();
	assert_eq!(
		script.run(observed_about(None, old, missing), 3),
		Some(Ignored::Stale)
	);
	assert_eq!(script.slot, after_start);
	assert!(script.commands.is_empty());

	// A fresh inventory can still establish absence of the new claim UID.
	assert_eq!(
		script.see(
			ObservationKind::VolumeGone {
				claim_uid: Some("c2".into()),
			},
			4
		),
		None
	);
	assert!(script.commands.contains(&Command::ReturnReservation));
	assert!(!script.slot.layer.has_volume);
}

#[test]
fn a_second_retiring_incarnation_keeps_the_first() {
	let mut script = Script::running();
	let first = script.slot.pod.as_ref().unwrap().generation;
	script.run(
		Event::HandedOver {
			task_id: Uuid::from_u128(7),
		},
		2,
	);
	script.run(Event::Place { pod_id: POD }, 3);
	script.see(
		ObservationKind::PodStarted {
			uid: "u2".into(),
			node: "n1".into(),
			ready: true,
			claim_uid: "c1".into(),
		},
		4,
	);
	let second = script.slot.pod.as_ref().unwrap().generation;
	// The second incarnation's lease lapses before the first is deleted.
	script.run(Event::Tick, 40);
	let pod = script.slot.pod.as_ref().unwrap();
	assert_eq!(pod.retiring.len(), 2);
	let task_generation = script.slot.layer.task_generation;
	let gone = ObservationKind::PodGone {
		uid: "u2".into(),
		reason: PodEndReason::Lost,
	};
	script.run(observed_about(Some(second), task_generation, gone), 41);
	let pod = script.slot.pod.as_ref().unwrap();
	assert!(!pod.quiet(), "the first incarnation may still write");
	assert_eq!(pod.retiring[0].generation, first);
}

#[test]
fn a_layer_no_sandbox_used_is_released_empty_without_a_copy() {
	let mut script = Script::new();
	script.run(Event::Place { pod_id: POD }, 0);
	script.run(Event::TaskEnded { stop_at: at(1) }, 1);
	// The Pod never reported; its incarnation retires unproved.
	script.see(
		ObservationKind::PodGone {
			uid: String::new(),
			reason: PodEndReason::Stopped,
		},
		2,
	);
	assert_eq!(script.slot.layer.state, LayerState::Releasing);
	assert_eq!(script.commands, [Command::DeleteVolume { claim_uid: None }]);
	script.see(ObservationKind::VolumeGone { claim_uid: None }, 3);
	assert_eq!(script.slot.layer.outcome, Some(Outcome::Empty));
	assert!(script.slot.checkpoints.is_empty());
}

#[test]
fn a_person_cannot_discard_the_layer_of_a_task_that_has_not_ended() {
	let mut script = Script::running();
	let stint = Uuid::from_u128(9);
	script.run(Event::StintEnded { stint_id: stint }, 2);
	script.see(
		ObservationKind::SnapshotUploaded {
			checkpoint: CheckpointKey::Stint(stint),
			digest: "s1".into(),
			bytes: 1,
		},
		3,
	);
	script.see(
		ObservationKind::VolumeGone {
			claim_uid: Some("c1".into()),
		},
		4,
	);
	assert_eq!(script.slot.layer.state, LayerState::Recovering);
	let refused = next(&script.slot, &Event::Discard, at(5)).unwrap_err();
	assert_eq!(refused.state, LayerState::Recovering);
}

#[test]
fn copy_needed_requests_and_saves_a_copy_checkpoint() {
	let mut script = Script::running();
	let id = Uuid::from_u128(11);
	let key = CheckpointKey::Copy(id);
	script.run(Event::CopyNeeded { id }, 2);
	assert_eq!(
		script.commands,
		[Command::TakeSnapshot {
			checkpoint: key,
			task_generation: NonZeroU64::MIN,
		}]
	);
	assert_eq!(script.slot.checkpoints.len(), 1);
	assert_eq!(script.slot.checkpoints[0].key, key);
	assert_eq!(script.slot.checkpoints[0].state, CheckpointState::Pending);

	assert_eq!(
		script.run(
			Event::CopyNeeded {
				id: Uuid::from_u128(12)
			},
			2
		),
		Some(Ignored::Duplicate)
	);
	assert!(script.commands.is_empty());
	let stale = NonZeroU64::new(2).unwrap();
	for event in [
		Event::SaveFailed {
			task_generation: stale,
			checkpoint: key,
			counted: true,
		},
		observed_about(
			None,
			stale,
			ObservationKind::SnapshotUploaded {
				checkpoint: key,
				digest: "stale".into(),
				bytes: 10,
			},
		),
	] {
		assert_eq!(script.run(event, 2), Some(Ignored::Stale));
		assert!(script.slot.checkpoints[0].requested);
		assert_eq!(script.slot.checkpoints[0].digest, None);
	}
	script.see(
		ObservationKind::SnapshotUploaded {
			checkpoint: key,
			digest: "copy-1".into(),
			bytes: 42,
		},
		3,
	);
	assert_eq!(script.slot.checkpoints[0].state, CheckpointState::Saved);
	assert_eq!(script.slot.checkpoints[0].digest.as_deref(), Some("copy-1"));
}

#[test]
fn a_fresh_copy_is_taken_beside_a_capture_already_asked_for() {
	let mut script = Script::running();
	let (child, completion) = (Uuid::from_u128(11), Uuid::from_u128(12));
	script.run(Event::CopyNeeded { id: child }, 2);
	script.run(Event::FreshCopyNeeded { id: completion }, 3);
	assert_eq!(
		script.commands,
		[Command::TakeSnapshot {
			checkpoint: CheckpointKey::Copy(completion),
			task_generation: NonZeroU64::MIN,
		}]
	);
	assert_eq!(
		script.run(Event::FreshCopyNeeded { id: completion }, 3),
		Some(Ignored::Duplicate)
	);
	assert!(script.commands.is_empty());

	script.saved(CheckpointKey::Copy(child), "before", 4);
	assert_eq!(script.since(completion), None);
	script.saved(CheckpointKey::Copy(completion), "completed", 5);
	assert_eq!(script.since(completion), Some("completed"));
}

/// #2710: the copy of an earlier Stint does not hold what the last one wrote.
#[test]
fn an_earlier_copy_is_never_read_for_a_fresh_one() {
	let mut script = Script::running();
	let stint = |n| CheckpointKey::Stint(Uuid::from_u128(n));
	let completion = Uuid::from_u128(12);
	script.run(
		Event::StintEnded {
			stint_id: Uuid::from_u128(1),
		},
		2,
	);
	script.saved(stint(1), "first Stint", 3);
	script.run(Event::FreshCopyNeeded { id: completion }, 4);
	assert_eq!(script.since(completion), None);

	// The end of the last Stint is delivered after the completion.
	script.run(
		Event::StintEnded {
			stint_id: Uuid::from_u128(2),
		},
		5,
	);
	script.saved(stint(2), "last Stint", 6);
	assert_eq!(script.since(completion), Some("last Stint"));
}

#[test]
fn the_final_copy_is_read_for_a_layer_that_was_being_saved_already() {
	let mut script = Script::running();
	let completion = Uuid::from_u128(12);
	script.run(
		Event::StintEnded {
			stint_id: Uuid::from_u128(1),
		},
		2,
	);
	script.saved(CheckpointKey::Stint(Uuid::from_u128(1)), "first Stint", 3);
	script.run(Event::Wait, 4);
	assert_eq!(
		script.run(Event::FreshCopyNeeded { id: completion }, 5),
		Some(Ignored::Unexpected)
	);
	assert_eq!(script.since(completion), None, "the final copy is to come");
	script.saved(script.final_key(), "final", 6);
	assert_eq!(script.slot.layer.state, LayerState::Releasing);
	assert_eq!(script.since(completion), Some("final"));
	script.stopped(7);
	assert_eq!(script.since(completion), Some("final"));

	script.see(ObservationKind::VolumeGone { claim_uid: None }, 8);
	assert_eq!(script.slot.layer.state, LayerState::Stowed);
	assert_eq!(script.since(completion), Some("final"));

	// Once a sandbox mounted the next volume, the final copy of the last one is
	// no longer the newest state.
	script.resume(9);
	assert_eq!(script.since(completion), None);
}

/// A look at a Layer that others still write to asks what it holds now. A named
/// copy answers what it held when the name was first asked for, so after a
/// resume the same name gives the copy from before it.
#[test]
fn a_resumed_layer_rests_only_on_the_final_copy_of_its_last_pod() {
	let mut script = Script::running();
	let look = Uuid::from_u128(12);
	script.run(Event::FreshCopyNeeded { id: look }, 2);
	script.saved(CheckpointKey::Copy(look), "running", 3);
	assert_eq!(script.resting(), None, "a sandbox may still write");

	script.run(Event::Wait, 4);
	assert_eq!(script.resting(), None, "the final copy is to come");
	script.saved(script.final_key(), "first", 5);
	assert_eq!(script.slot.layer.state, LayerState::Releasing);
	assert_eq!(script.resting(), Some("first"));
	script.stopped(6);
	assert_eq!(script.resting(), Some("first"));
	script.see(ObservationKind::VolumeGone { claim_uid: None }, 7);
	assert_eq!(script.slot.layer.state, LayerState::Stowed);
	assert_eq!(script.resting(), Some("first"));

	script.resume(8);
	assert_eq!(
		script.run(Event::FreshCopyNeeded { id: look }, 10),
		Some(Ignored::Duplicate)
	);
	assert_eq!(script.since(look), Some("first"), "the name is spent");
	assert_eq!(script.resting(), None, "a sandbox writes again");

	script.run(Event::Wait, 11);
	assert_eq!(script.resting(), None);
	script.saved(script.final_key(), "second", 12);
	assert_eq!(script.resting(), Some("second"));
	script.see(
		ObservationKind::TerminationConfirmed { uid: "u2".into() },
		13,
	);
	script.see(ObservationKind::VolumeGone { claim_uid: None }, 14);
	assert_eq!(script.slot.layer.state, LayerState::Stowed);
	assert_eq!(script.resting(), Some("second"));
}

/// Until a lost Pod is proved stopped, its sandbox may still write, and what it
/// wrote may never be saved. The Layer gives no copy before that is settled.
#[test]
fn a_layer_whose_pod_was_lost_rests_once_the_loss_is_settled() {
	let mut script = Script::running();
	script.run(
		Event::StintEnded {
			stint_id: Uuid::from_u128(1),
		},
		2,
	);
	script.saved(CheckpointKey::Stint(Uuid::from_u128(1)), "first Stint", 3);
	let pod = script.slot.pod.clone().unwrap();
	let lapse = pod.lease_expires_at.unwrap().timestamp();
	script.run(Event::Tick, lapse);
	assert_eq!(script.slot.pod.as_ref().unwrap().state, PodState::Lost);
	assert_eq!(script.slot.layer.state, LayerState::Active);
	assert_eq!(script.resting(), None);

	let task_generation = script.slot.layer.task_generation;
	script.run(
		observed_about(
			Some(pod.generation),
			task_generation,
			ObservationKind::TerminationConfirmed { uid: "u1".into() },
		),
		lapse + 1,
	);
	assert_eq!(script.slot.layer.state, LayerState::Recovering);
	assert_eq!(script.resting(), Some("first Stint"));
}

#[test]
fn idle_stop_requests_idle_stop_only_when_pod_is_live() {
	let mut script = Script::running();
	let pod_gen = script.slot.pod.as_ref().unwrap().generation;
	script.run(Event::IdleStop, 2);
	assert_eq!(
		script.commands,
		[Command::IdleStop {
			pod_generation: pod_gen,
		}]
	);
	assert_eq!(script.slot.pod.as_ref().unwrap().state, PodState::Running);

	let id = Uuid::from_u128(12);
	let key = CheckpointKey::Copy(id);
	script.run(Event::CopyNeeded { id }, 2);
	let old = script.slot.layer.task_generation;
	script.see(
		ObservationKind::PodGone {
			uid: "u1".into(),
			reason: PodEndReason::Stopped,
		},
		3,
	);
	let new = script.slot.layer.task_generation;
	assert!(new > old);
	assert!(!script.slot.can_snapshot(key, old));
	// Unpreventable Pod loss destroys the Pod-owned volume, returns its
	// reservation, and stows fresh without retrying on a dead Pod.
	assert_eq!(script.slot.layer.state, LayerState::Stowed);
	assert!(!script.slot.layer.has_volume);
	assert!(script.commands.contains(&Command::ReturnReservation));
	assert!(script.commands.contains(&Command::NoticeFreshStart));
	assert_eq!(
		script.run(
			observed_about(
				None,
				old,
				ObservationKind::SnapshotUploaded {
					checkpoint: key,
					digest: "old".into(),
					bytes: 3
				}
			),
			4
		),
		Some(Ignored::Stale)
	);
	let generation = script.slot.pod.as_ref().unwrap().generation;
	for time in [34, 64, 94, 334] {
		script.run(Event::Tick, time);
		let pod = script.slot.pod.as_ref().unwrap();
		assert_eq!(pod.state, PodState::Stopped);
		assert_eq!(pod.generation, generation);
		assert!(
			!script
				.commands
				.iter()
				.any(|c| matches!(c, Command::EnsurePod { .. }))
		);
	}
	let ignored = next(&script.slot, &Event::IdleStop, at(335)).unwrap();
	assert!(ignored.commands.is_empty());
	assert_eq!(ignored.ignored, Some(Ignored::Unexpected));
}

#[test]
fn a_successor_never_retries_its_predecessors_final_copy() {
	for failed in [false, true] {
		let mut script = Script::running();
		script.run(Event::TaskEnded { stop_at: at(2) }, 2);
		let checkpoint = script.final_key();
		if failed {
			script.run(
				Event::SaveFailed {
					checkpoint,
					task_generation: script.slot.layer.task_generation,
					counted: true,
				},
				4,
			);
		}
		script.run(
			Event::HandedOver {
				task_id: Uuid::from_u128(7),
			},
			5,
		);
		script.run(Event::Tick, 3605);
		assert!(
			!script
				.commands
				.iter()
				.any(|cmd| matches!(cmd, Command::TakeSnapshot { .. }))
		);
		assert!(
			!script
				.slot
				.checkpoints
				.iter()
				.any(|copy| copy.key == checkpoint && (copy.requested || copy.retry_at.is_some()))
		);
	}
}

#[test]
fn a_delayed_resize_cannot_finish_growth_after_stow_and_restore() {
	let mut script = Script::running();
	let resized = ObservationKind::VolumeResized { bytes: 100 };
	let old = observed(&script.slot, resized.clone());
	script.run(Event::Wait, 2);
	script.see(
		ObservationKind::SnapshotUploaded {
			checkpoint: script.final_key(),
			digest: "saved".into(),
			bytes: 1,
		},
		3,
	);
	script.stopped(4);
	script.see(
		ObservationKind::VolumeGone {
			claim_uid: Some("c1".into()),
		},
		5,
	);
	script.run(Event::Place { pod_id: POD }, 6);
	script.see(
		ObservationKind::PodStarted {
			uid: "u2".into(),
			node: "n1".into(),
			ready: true,
			claim_uid: "c2".into(),
		},
		7,
	);
	script.run(
		Event::GrowthWanted {
			target: 100,
			fits: true,
		},
		8,
	);
	assert_eq!(script.run(old, 9), Some(Ignored::Stale));
	assert_eq!(script.slot.storage.state, StorageState::Growing);
	script.see(resized, 10);
	assert_eq!(script.slot.storage.state, StorageState::Steady);
}

#[test]
fn renewal_at_the_deadline_has_the_same_fence_as_expiry_first() {
	let mut script = Script::running();
	let deadline = script.slot.pod.as_ref().unwrap().lease_expires_at.unwrap();
	let expired = next(&script.slot, &Event::Tick, deadline).unwrap();
	let renewal = ObservationKind::PodStarted {
		uid: "u1".into(),
		node: "n1".into(),
		ready: true,
		claim_uid: "c1".into(),
	};
	assert_eq!(
		script.see(renewal, deadline.timestamp()),
		Some(Ignored::Stale)
	);
	assert_eq!(script.slot, expired.slot);
	assert_eq!(script.commands, expired.commands);
}

#[test]
fn a_resumed_pod_dying_in_saving_before_its_final_starts_loss_recovery() {
	let mut script = Script::running();
	// Stow the first incarnation cleanly with Final(1) saved.
	script.run(Event::Wait, 2);
	let first_final = script.final_key();
	script.see(
		ObservationKind::SnapshotUploaded {
			checkpoint: first_final,
			digest: "d1".into(),
			bytes: 10,
		},
		3,
	);
	assert_eq!(script.slot.layer.state, LayerState::Releasing);
	script.stopped(4);
	script.see(ObservationKind::VolumeGone { claim_uid: None }, 5);
	assert_eq!(script.slot.layer.state, LayerState::Stowed);

	// Resume on a replacement Pod (generation 2).
	script.run(Event::Place { pod_id: POD }, 6);
	script.see(
		ObservationKind::PodStarted {
			uid: "u2".into(),
			node: "n1".into(),
			ready: true,
			claim_uid: "c2".into(),
		},
		7,
	);
	assert_eq!(script.slot.layer.state, LayerState::Active);
	let second_final = script.final_key();
	assert_ne!(second_final, first_final);

	// Enter Saving on the replacement Pod and kill it before Final(2) saves.
	script.run(Event::Wait, 8);
	assert_eq!(script.slot.layer.state, LayerState::Saving);
	script.see(
		ObservationKind::PodGone {
			uid: "u2".into(),
			reason: PodEndReason::Oom,
		},
		9,
	);
	assert_eq!(script.slot.layer.state, LayerState::Recovering);
	assert!(script.slot.layer.lost);
	assert!(!script.slot.layer.has_volume);
	assert!(script.commands.contains(&Command::ReturnReservation));
	assert!(script.commands.contains(&Command::VerifyCopy {
		checkpoint: first_final,
		digest: "d1".into(),
	}));
}

#[test]
fn a_saving_pod_dying_after_its_own_final_is_saved_releases_the_volume() {
	let mut script = Script::running();
	script.run(Event::Wait, 2);
	let key = script.final_key();
	// Seed the current incarnation's final checkpoint as already Saved while
	// still in Saving (before settle transitions to Releasing), then end it.
	let cp = script
		.slot
		.checkpoints
		.iter_mut()
		.find(|c| c.key == key)
		.expect("final checkpoint pending");
	cp.state = CheckpointState::Saved;
	cp.digest = Some("d1".into());
	cp.end_request(None);

	script.see(
		ObservationKind::PodGone {
			uid: "u1".into(),
			reason: PodEndReason::Lost,
		},
		3,
	);
	assert_eq!(script.slot.layer.state, LayerState::Releasing);
	assert!(!script.slot.layer.lost);
	assert_eq!(
		script.commands,
		[Command::DeleteVolume {
			claim_uid: Some("c1".into()),
		}]
	);
}

#[test]
fn a_pod_that_starts_after_its_task_ended_is_saved_before_it_stops() {
	let mut script = Script::new();
	script.run(Event::Place { pod_id: POD }, 0);
	script.run(Event::TaskEnded { stop_at: at(10) }, 1);
	script.see(
		ObservationKind::PodStarted {
			uid: "u1".into(),
			node: "n1".into(),
			ready: true,
			claim_uid: "c1".into(),
		},
		2,
	);
	assert_eq!(script.slot.layer.claim_uid.as_deref(), Some("c1"));
	assert!(script.commands.is_empty(), "{:?}", script.commands);

	script.run(Event::Tick, 10);
	let checkpoint = script.final_key();
	assert_eq!(
		script.commands,
		[Command::TakeSnapshot {
			checkpoint,
			task_generation: script.slot.layer.task_generation,
		}]
	);
}
