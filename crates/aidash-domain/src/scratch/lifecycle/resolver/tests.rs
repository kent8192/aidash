use super::*;
use crate::scratch::lifecycle::{
	Command, Event, Ignored, Layer, Observation, ObservationKind as Seen, PodEndReason,
	SAVE_ATTEMPTS, next,
};
use LayerWaitResolver as W;
use PodWaitResolver as R;
use SlotWaitResolver::{Layer as L, Pod as P};
use chrono::Duration;
use uuid::Uuid;

const NOW: DateTime<Utc> = DateTime::UNIX_EPOCH;
const FIRST: NonZeroU64 = NonZeroU64::MIN;

fn apply(slot: &mut Slot, event: Event, now: DateTime<Utc>) {
	let step = next(slot, &event, now).unwrap();
	assert_eq!(step.ignored, None);
	*slot = step.slot;
	let waits = slot.wait_resolvers();
	match slot.activity() {
		SlotActivity::Quiet => assert!(waits.is_empty()),
		SlotActivity::Active => assert!(matches!(
			waits.as_slice(),
			[P(R::RunningLease { stop_at: None, .. })]
		)),
		SlotActivity::Suspended(wait) => assert!(waits.contains(&wait)),
	}
}

fn see(slot: &mut Slot, generation: NonZeroU64, kind: Seen, now: DateTime<Utc>) {
	let observation = Observation {
		pod_id: slot.pod.as_ref().map(|pod| pod.id),
		task_layer_id: Some(slot.layer.id),
		pod_generation: Some(generation),
		task_generation: Some(slot.layer.task_generation),
		observed_at: now,
		kind,
	};
	apply(slot, Event::Observed(observation), now);
}

fn started(ready: bool) -> Seen {
	Seen::PodStarted {
		uid: "pod".into(),
		node: "node".into(),
		ready,
		claim_uid: "claim".into(),
	}
}

fn placed(ready: bool) -> Slot {
	let mut slot = Slot::new(Layer::new(Uuid::nil(), Uuid::from_u128(1)));
	apply(
		&mut slot,
		Event::Place {
			pod_id: Uuid::from_u128(2),
		},
		NOW,
	);
	assert_eq!(
		slot.activity(),
		SlotActivity::Suspended(P(R::RunnerProvision {
			generation: FIRST,
			lease_expires_at: None
		}))
	);
	see(&mut slot, FIRST, started(ready), NOW);
	slot
}

fn uploaded(checkpoint: CheckpointKey) -> Seen {
	Seen::SnapshotUploaded {
		checkpoint,
		digest: "copy".into(),
		bytes: 10,
	}
}

fn gone() -> Seen {
	Seen::VolumeGone {
		claim_uid: Some("claim".into()),
	}
}

#[test]
fn expired_provisioning_needs_proof_even_after_loss() {
	for proof in [
		Seen::PodGone {
			uid: "pod".into(),
			reason: PodEndReason::Lost,
		},
		Seen::NodeGone {
			node: "node".into(),
			uid: None,
			boot_id: None,
		},
	] {
		let mut slot = placed(false);
		let [
			P(R::RunnerProvision {
				lease_expires_at: Some(deadline),
				..
			}),
		] = slot.wait_resolvers()[..]
		else {
			panic!()
		};
		apply(&mut slot, Event::Tick, deadline);
		let pod = slot.pod.as_ref().unwrap();
		assert_eq!(pod.state, PodState::Lost);
		let wait = R::RetiringProof {
			generations: vec![FIRST],
		};
		assert_eq!(pod.activity(), PodActivity::Suspended(wait.clone()));
		assert_eq!(slot.wait_resolvers(), [P(wait)]);
		see(&mut slot, FIRST, proof, deadline);
		// Once the lost Pod is proved gone, its Pod-owned volume is gone with it.
		assert_eq!(slot.layer.state, LayerState::Stowed);
		assert!(!slot.layer.has_volume);
		assert_eq!(slot.activity(), SlotActivity::Quiet);
	}
}

#[test]
fn handover_keeps_retirement_visible_during_replacement_and_save() {
	let mut slot = placed(true);
	apply(
		&mut slot,
		Event::HandedOver {
			task_id: Uuid::from_u128(3),
		},
		NOW,
	);
	assert_eq!(slot.pod.as_ref().unwrap().state, PodState::Stopped);
	assert_eq!(slot.layer.state, LayerState::Stowed);
	let proof = P(R::RetiringProof {
		generations: vec![FIRST],
	});
	assert_eq!(slot.wait_resolvers(), std::slice::from_ref(&proof));
	apply(
		&mut slot,
		Event::Place {
			pod_id: Uuid::from_u128(2),
		},
		NOW,
	);
	assert!(matches!(&slot.wait_resolvers()[..], [p, P(R::RunnerProvision { .. })] if p == &proof));
	see(&mut slot, FIRST.saturating_add(1), started(true), NOW);
	apply(&mut slot, Event::Wait, NOW);
	assert!(matches!(
		&slot.wait_resolvers()[..],
		[p, P(R::RunnerTermination { .. }), L(W::PodQuiet { .. })] if p == &proof
	));
	see(
		&mut slot,
		FIRST,
		Seen::TerminationConfirmed { uid: "pod".into() },
		NOW,
	);
	assert!(matches!(
		&slot.wait_resolvers()[..],
		[P(R::RunnerTermination { .. }), L(W::Snapshot { .. })]
	));
}

#[test]
fn save_then_stop_retry_and_release() {
	let mut slot = placed(true);
	assert_eq!(slot.activity(), SlotActivity::Active);
	let stop_at = NOW + Duration::seconds(2);
	apply(&mut slot, Event::TaskEnded { stop_at }, NOW);
	assert!(
		matches!(slot.wait_resolvers()[..], [P(R::RunningLease { stop_at: Some(at), .. }), L(W::PodQuiet { .. })] if at == stop_at)
	);
	apply(&mut slot, Event::Tick, stop_at);
	assert_eq!(slot.layer.state, LayerState::Saving);
	let task_generation = slot.layer.task_generation;
	let checkpoint = CheckpointKey::Final(task_generation);
	let mut now = stop_at;
	for attempt in 1..=SAVE_ATTEMPTS {
		assert_eq!(
			slot.wait_resolvers(),
			[
				P(R::RunnerTermination {
					generation: FIRST,
					lease_expires_at: slot.pod.as_ref().unwrap().lease_expires_at,
				}),
				L(W::Snapshot {
					checkpoint,
					task_generation,
					answer_by: Some(now + layer::ANSWER_DEADLINE)
				})
			]
		);
		apply(
			&mut slot,
			Event::SaveFailed {
				task_generation,
				checkpoint,
				counted: true,
			},
			now,
		);
		if attempt < SAVE_ATTEMPTS {
			let target = now + layer::save_backoff(attempt);
			assert_eq!(
				slot.wait_resolvers(),
				[
					P(R::RunnerTermination {
						generation: FIRST,
						lease_expires_at: slot.pod.as_ref().unwrap().lease_expires_at,
					}),
					L(W::RetrySnapshot {
						checkpoint,
						task_generation,
						retry_at: target
					})
				]
			);
			while now + Duration::seconds(20) < target {
				now += Duration::seconds(20);
				see(&mut slot, FIRST, started(true), now);
			}
			now = target;
			see(&mut slot, FIRST, started(true), now);
			apply(&mut slot, Event::Tick, now);
		}
	}
	assert_eq!(
		slot.wait_resolvers(),
		[
			P(R::RunnerTermination {
				generation: FIRST,
				lease_expires_at: slot.pod.as_ref().unwrap().lease_expires_at,
			}),
			L(W::SaveAgainOrDiscard {
				task_generation,
				can_discard: true
			})
		]
	);
	apply(&mut slot, Event::SaveAgain, now);
	assert!(slot.can_snapshot(checkpoint, task_generation));
	see(&mut slot, FIRST, uploaded(checkpoint), now);
	assert_eq!(slot.layer.state, LayerState::Releasing);
	assert!(matches!(
		slot.wait_resolvers()[..],
		[P(R::RunnerTermination {
			generation: FIRST,
			..
		})]
	));
	see(
		&mut slot,
		FIRST,
		Seen::TerminationConfirmed { uid: "pod".into() },
		now,
	);
	assert_eq!(slot.pod.as_ref().unwrap().activity(), PodActivity::Quiet);
	assert_eq!(
		slot.wait_resolvers(),
		[L(W::VolumeGone {
			task_generation: slot.layer.task_generation,
			claim_uid: Some("claim".into())
		})]
	);
	see(&mut slot, FIRST, gone(), now);
	assert_eq!(slot.activity(), SlotActivity::Quiet);
}

#[test]
fn growth_and_copy_progress_independently_then_recovery_checks_the_copy() {
	let mut slot = placed(true);
	let id = Uuid::from_u128(4);
	let checkpoint = CheckpointKey::Copy(id);
	apply(
		&mut slot,
		Event::GrowthWanted {
			target: 42,
			fits: false,
		},
		NOW,
	);
	assert_eq!(
		slot.activity(),
		SlotActivity::Suspended(L(W::GrowthWanted { target: Some(42) }))
	);
	apply(
		&mut slot,
		Event::GrowthWanted {
			target: 42,
			fits: true,
		},
		NOW,
	);
	apply(&mut slot, Event::CopyNeeded { id }, NOW);
	assert!(
		matches!(slot.wait_resolvers()[..], [P(R::RunningLease { .. }), L(W::Snapshot { checkpoint: key, .. }), L(W::VolumeResized { task_generation: FIRST, target: Some(42) })] if key == checkpoint)
	);
	see(&mut slot, FIRST, Seen::VolumeResized { bytes: 42 }, NOW);
	assert!(matches!(
		slot.activity(),
		SlotActivity::Suspended(L(W::Snapshot { .. }))
	));
	see(&mut slot, FIRST, uploaded(checkpoint), NOW);
	assert_eq!(slot.activity(), SlotActivity::Active);
	see(
		&mut slot,
		FIRST,
		Seen::PodGone {
			uid: "pod".into(),
			reason: PodEndReason::Stopped,
		},
		NOW,
	);
	assert_eq!(slot.layer.state, LayerState::Recovering);
	assert!(!slot.layer.has_volume);
	assert_eq!(
		slot.wait_resolvers(),
		[L(W::CopyChecked {
			checkpoint,
			digest: "copy".into()
		})]
	);
	apply(
		&mut slot,
		Event::CopyChecked {
			checkpoint,
			present: true,
		},
		NOW,
	);
	assert_eq!(slot.layer.restore.as_deref(), Some("copy"));
	assert_eq!(slot.activity(), SlotActivity::Quiet);
}

#[test]
fn warm_start_then_retirement() {
	// Initial server insert_warm record. All subsequent changes go through Pod.
	let warm = Pod {
		state: PodState::Provisioning,
		..Pod::new(Uuid::nil(), None)
	};
	let (pooled, _, _) = warm.next_warm(Some((Some(FIRST), &started(true))), NOW);
	assert!(matches!(
		pooled.activity(),
		PodActivity::Suspended(R::PooledIdle {
			generation: FIRST,
			lease_expires_at: Some(_)
		})
	));
	let (draining, _) = pooled.retire();
	assert!(matches!(
		draining.wait_resolver(),
		Some(R::RunnerTermination { .. })
	));
	let (stopped, _, _) = draining.next_warm(
		Some((
			Some(FIRST),
			&Seen::TerminationConfirmed { uid: "pod".into() },
		)),
		NOW,
	);
	assert_eq!(stopped.activity(), PodActivity::Quiet);
}

#[test]
fn hold_requires_a_sample_and_unanswered_copy_is_reissued_on_tick() {
	let mut slot = placed(true);
	apply(
		&mut slot,
		Event::Sample {
			urgent: true,
			recovered: false,
		},
		NOW,
	);
	assert_eq!(
		slot.activity(),
		SlotActivity::Suspended(L(W::RecoveredSample { clear_at: None }))
	);
	let recovered = Event::Sample {
		urgent: false,
		recovered: true,
	};
	apply(&mut slot, recovered.clone(), NOW);
	let clear = NOW + layer::HOLD_CLEARS_AFTER;
	assert_eq!(
		slot.activity(),
		SlotActivity::Suspended(L(W::RecoveredSample {
			clear_at: Some(clear)
		}))
	);
	apply(&mut slot, recovered, clear);
	assert_eq!(slot.activity(), SlotActivity::Active);
	let stint_id = Uuid::from_u128(5);
	apply(&mut slot, Event::StintEnded { stint_id }, clear);
	let deadline = clear + layer::ANSWER_DEADLINE;
	assert!(
		matches!(slot.activity(), SlotActivity::Suspended(L(W::Snapshot { answer_by: Some(at), .. })) if at == deadline)
	);
	apply(&mut slot, Event::Tick, deadline);
	// The lease also expired so no live Pod remains to retry the Stint copy;
	// the copy becomes Missing while waiting for retirement proof.
	assert_eq!(
		slot.wait_resolvers(),
		[P(R::RetiringProof {
			generations: vec![FIRST]
		})]
	);
	see(
		&mut slot,
		FIRST,
		Seen::TerminationConfirmed { uid: "pod".into() },
		deadline,
	);
	assert_eq!(slot.layer.state, LayerState::Stowed);
	assert!(!slot.layer.has_volume);
	assert_eq!(slot.activity(), SlotActivity::Quiet);
}

fn stint_snapshots(slot: &Slot) -> Vec<LayerWaitResolver> {
	slot.wait_resolvers()
		.into_iter()
		.filter_map(|wait| match wait {
			L(wait @ (W::Snapshot { .. } | W::StaleSnapshot { .. } | W::RetrySnapshot { .. })) => {
				Some(wait)
			}
			_ => None,
		})
		.collect()
}

fn stale_reply(slot: &Slot, checkpoint: CheckpointKey, now: DateTime<Utc>) -> Option<Ignored> {
	let observation = Observation {
		pod_id: slot.pod.as_ref().map(|pod| pod.id),
		task_layer_id: Some(slot.layer.id),
		pod_generation: Some(FIRST),
		task_generation: Some(FIRST),
		observed_at: now,
		kind: uploaded(checkpoint),
	};
	next(slot, &Event::Observed(observation), now)
		.unwrap()
		.ignored
}

#[test]
fn a_hand_over_before_the_reply_never_advertises_an_unsent_request() {
	let stint_id = Uuid::from_u128(5);
	let checkpoint = CheckpointKey::Stint(stint_id);
	let answer_by = Some(NOW + layer::ANSWER_DEADLINE);

	// Under ADR 0278, handing over ends the Pod and its Pod-owned volume,
	// leaving the pending Stint request stale until its answer deadline.
	let mut handed = placed(true);
	apply(&mut handed, Event::StintEnded { stint_id }, NOW);
	assert_eq!(
		stint_snapshots(&handed),
		[W::Snapshot {
			checkpoint,
			task_generation: FIRST,
			answer_by
		}]
	);
	let step = next(
		&handed,
		&Event::HandedOver {
			task_id: Uuid::from_u128(3),
		},
		NOW,
	)
	.unwrap();
	assert!(
		!step
			.commands
			.iter()
			.any(|c| matches!(c, Command::TakeSnapshot { .. })),
		"{:?}",
		step.commands
	);
	handed = step.slot;
	assert_eq!(handed.layer.state, LayerState::Stowed);
	let stale = W::StaleSnapshot {
		checkpoint,
		sent_generation: FIRST,
		answer_by,
	};
	assert_eq!(stint_snapshots(&handed), std::slice::from_ref(&stale));
	assert_eq!(stale_reply(&handed, checkpoint, NOW), Some(Ignored::Stale));

	// Saving captures Final on the live Pod before releasing, and a hand-over
	// while releasing leaves no volume to re-send from.
	let mut stowed = placed(true);
	apply(&mut stowed, Event::StintEnded { stint_id }, NOW);
	apply(&mut stowed, Event::TaskEnded { stop_at: NOW }, NOW);
	let final_key = CheckpointKey::Final(stowed.layer.task_generation);
	see(&mut stowed, FIRST, uploaded(final_key), NOW);
	assert_eq!(stowed.layer.state, LayerState::Releasing);
	let step = next(
		&stowed,
		&Event::HandedOver {
			task_id: Uuid::from_u128(3),
		},
		NOW,
	)
	.unwrap();
	assert!(
		!step
			.commands
			.iter()
			.any(|c| matches!(c, Command::TakeSnapshot { .. }))
	);
	stowed = step.slot;
	assert_eq!(stowed.layer.state, LayerState::Stowed);
	assert_eq!(stint_snapshots(&stowed), [stale]);
	assert_eq!(stale_reply(&stowed, checkpoint, NOW), Some(Ignored::Stale));
	// At the answer deadline Tick retires it. With no volume the copy is missing.
	apply(&mut stowed, Event::Tick, NOW + layer::ANSWER_DEADLINE);
	assert!(stint_snapshots(&stowed).is_empty());
}
