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

	fn stopped(&mut self, now: i64) {
		self.see(
			ObservationKind::TerminationConfirmed { uid: "u1".into() },
			now,
		);
	}

	fn final_key(&self) -> CheckpointKey {
		CheckpointKey::Final(self.slot.layer.task_generation)
	}
}

#[test]
fn an_ended_task_saves_after_its_pod_stops_then_returns_its_reservation() {
	let mut script = Script::running();
	script.run(Event::TaskEnded { stop_at: at(5) }, 2);
	assert_eq!(script.slot.layer.state, LayerState::Saving);
	assert!(script.commands.is_empty(), "the Pod keeps running until 5");

	script.run(Event::Tick, 5);
	assert!(matches!(script.commands[..], [Command::StopPod { .. }]));
	script.stopped(6);
	let key = script.final_key();
	assert!(
		script.commands.contains(&Command::TakeSnapshot {
			checkpoint: key,
			task_generation: script.slot.layer.task_generation,
		}),
		"{:?}",
		script.commands
	);

	script.see(
		ObservationKind::SnapshotUploaded {
			checkpoint: key,
			digest: "d1".into(),
			bytes: 10,
		},
		7,
	);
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
	assert!(matches!(script.commands[..], [Command::StopPod { .. }]));
	script.stopped(3);
	let key = script.final_key();
	script.see(
		ObservationKind::SnapshotUploaded {
			checkpoint: key,
			digest: "d1".into(),
			bytes: 10,
		},
		4,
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
fn five_counted_failures_wait_for_a_person_who_may_discard() {
	let mut script = Script::running();
	script.run(Event::TaskEnded { stop_at: at(2) }, 2);
	script.stopped(3);
	let mut now = 3;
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
			now += layer::save_backoff(attempt).num_seconds();
			script.run(Event::Tick, now);
			// The fourth retry comes after 15 minutes in Saving, so the
			// one-time wait warning may ride along with it.
			assert!(
				matches!(script.commands.first(), Some(Command::TakeSnapshot { .. })),
				"retry {attempt}: {:?}",
				script.commands
			);
		}
	}
	assert_eq!(script.slot.layer.state, LayerState::Unsaved);
	script.run(Event::Tick, now + 86_400);
	assert_eq!(script.slot.layer.state, LayerState::Unsaved, "no timer");

	script.run(Event::Discard, now + 86_401);
	assert_eq!(script.slot.layer.state, LayerState::Releasing);
	script.see(
		ObservationKind::VolumeGone { claim_uid: None },
		now + 86_402,
	);
	assert_eq!(script.slot.layer.outcome, Some(Outcome::Discarded));
	script.run(
		Event::HandedOver {
			task_id: Uuid::from_u128(12),
		},
		now + 86_403,
	);
	assert!(!script.slot.layer.discarded);
	assert_eq!(script.slot.layer.state, LayerState::Stowed);
	assert!(script.commands.contains(&Command::NoticeFreshStart));
	script.run(Event::Place { pod_id: POD }, now + 86_404);
	assert_eq!(script.slot.layer.state, LayerState::Active);
}

#[test]
fn an_uncounted_failure_retries_soon_without_giving_up() {
	let mut script = Script::running();
	script.run(Event::TaskEnded { stop_at: at(2) }, 2);
	script.stopped(3);
	for round in 0..20 {
		let key = script.final_key();
		let now = 4 + round * 10;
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
	script.stopped(5);
	script.see(
		ObservationKind::VolumeGone {
			claim_uid: Some("c1".into()),
		},
		6,
	);
	assert_eq!(script.slot.layer.state, LayerState::Recovering);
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
fn a_hand_over_keeps_a_saving_volume_and_fences_the_old_pod() {
	let mut script = Script::running();
	script.run(Event::TaskEnded { stop_at: at(100) }, 2);
	let before = script.slot.layer.task_generation;
	let new_task = Uuid::from_u128(7);
	script.run(Event::HandedOver { task_id: new_task }, 3);
	assert_eq!(script.slot.layer.state, LayerState::Active);
	assert_eq!(script.slot.layer.task_id, new_task);
	assert!(script.slot.layer.task_generation > before);
	assert!(!script.slot.layer.task_ended);
	let pod = script.slot.pod.as_ref().unwrap();
	assert_eq!(pod.retiring.len(), 1);
	assert_eq!(pod.stop_at, None);
	assert!(matches!(script.commands[..], [Command::DeletePod { .. }]));

	// A final copy asked for before the hand-over belongs to the old Task.
	let mut script = Script::running();
	script.run(Event::TaskEnded { stop_at: at(2) }, 2);
	script.stopped(3);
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
fn a_lapsed_lease_waits_for_proof_before_the_final_copy() {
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
	script.see(
		ObservationKind::NodeGone {
			node: "n1".into(),
			uid: None,
			boot_id: None,
		},
		41,
	);
	assert!(
		script
			.commands
			.iter()
			.any(|c| matches!(c, Command::TakeSnapshot { .. }))
	);
}

// Defects the model test found, pinned so that CI's random cases need not
// find them again.

#[test]
fn a_delayed_volume_refusal_cannot_release_a_successors_retained_claim() {
	let mut script = Script::running();
	let old = script.slot.layer.task_generation;
	script.run(
		Event::HandedOver {
			task_id: Uuid::from_u128(7),
		},
		2,
	);
	let missing = ObservationKind::VolumeGone {
		claim_uid: Some("c1".into()),
	};
	let after_handover = script.slot.clone();
	assert_eq!(
		script.run(observed_about(None, old, missing.clone()), 3),
		Some(Ignored::Stale)
	);
	assert_eq!(script.slot, after_handover);
	assert!(script.commands.is_empty());

	// A fresh inventory can still establish absence of the retained UID.
	assert_eq!(script.see(missing, 4), None);
	assert!(script.commands.contains(&Command::ReturnReservation));
	assert!(!script.slot.layer.has_volume);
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
	assert!(script.slot.can_snapshot(key, new));
	assert_eq!(
		script.commands,
		[Command::TakeSnapshot {
			checkpoint: key,
			task_generation: new
		}]
	);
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
