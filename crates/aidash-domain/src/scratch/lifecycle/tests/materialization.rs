//! Checkpoint Tree materialization through `lifecycle::next` (ADR 0255 §3).
use super::*;

const C1: Uuid = Uuid::from_u128(11);
const C2: Uuid = Uuid::from_u128(12);

fn tree(seed: u128) -> CheckpointTree {
	CheckpointTree {
		upper_manifest: Uuid::from_u128(seed),
		effective_work: Uuid::from_u128(seed + 1),
		inherited_layout: Uuid::from_u128(seed + 2),
		retained_bytes: 7,
		restore_bytes: 9,
	}
}

fn uploaded(key: CheckpointKey, digest: &str) -> ObservationKind {
	ObservationKind::SnapshotUploaded {
		checkpoint: key,
		digest: digest.into(),
		bytes: 10,
	}
}

impl Script {
	/// Take and save an on-demand copy named `id`.
	fn saved_copy(&mut self, id: Uuid, now: i64) {
		self.run(Event::CopyNeeded { id }, now);
		self.see(uploaded(CheckpointKey::Copy(id), &format!("d{id}")), now);
		assert_eq!(self.checkpoint(id).state, CheckpointState::Saved);
	}

	/// A saved copy whose tree is being derived.
	fn pending_tree(&mut self, id: Uuid, now: i64) {
		self.saved_copy(id, now);
		assert_eq!(self.request(id, now), None);
		assert_eq!(
			self.commands,
			[Command::MaterializeCheckpoint { checkpoint_id: id }]
		);
	}

	fn request(&mut self, id: Uuid, now: i64) -> Option<Ignored> {
		self.run(Event::MaterializationRequested { checkpoint: id }, now)
	}

	/// The row id the seam gave the checkpoint stored under `key`.
	fn id_of(&self, key: CheckpointKey) -> Uuid {
		self.slot
			.checkpoints
			.iter()
			.find(|c| c.key == key)
			.and_then(|c| c.id)
			.expect("named checkpoint")
	}

	fn checkpoint(&self, id: Uuid) -> &Checkpoint {
		self.slot.checkpoint_by_id(id).expect("checkpoint")
	}

	fn tree_state(&self, id: Uuid) -> MaterializationState {
		self.checkpoint(id).materialization.state
	}
}

#[test]
fn requests_coalesce_into_one_command_and_one_published_tree() {
	let mut script = Script::running();
	script.pending_tree(C1, 2);
	let m = &script.checkpoint(C1).materialization;
	assert_eq!(m.state, MaterializationState::Pending);
	assert_eq!(m.requested_at, Some(at(2)));

	// A second waiting child joins the request already running.
	assert_eq!(script.request(C1, 3), Some(Ignored::Duplicate));
	assert!(script.commands.is_empty());

	assert_eq!(
		script.run(
			Event::Materialized {
				checkpoint: C1,
				tree: tree(100)
			},
			4
		),
		None
	);
	let m = &script.checkpoint(C1).materialization;
	assert_eq!(m.state, MaterializationState::Ready);
	assert_eq!(m.tree, Some(tree(100)));
	assert_eq!(m.updated_at, Some(at(4)));
	assert!(script.commands.is_empty());

	// A Ready tree is immutable: a new request, a late duplicate worker and
	// maintenance cannot change it.
	assert_eq!(script.request(C1, 5), Some(Ignored::Duplicate));
	assert!(script.commands.is_empty());
	assert_eq!(
		script.run(
			Event::Materialized {
				checkpoint: C1,
				tree: tree(200)
			},
			5
		),
		Some(Ignored::Stale)
	);
	assert_eq!(
		script.run(Event::MaterializationRequeued { checkpoint: C1 }, 5),
		Some(Ignored::Stale)
	);
	assert_eq!(script.checkpoint(C1).materialization.tree, Some(tree(100)));
}

#[test]
fn a_tree_asked_for_during_capture_starts_once_the_copy_is_saved() {
	let mut script = Script::running();
	script.run(Event::CopyNeeded { id: C1 }, 2);
	assert_eq!(script.request(C1, 3), None);
	assert!(script.commands.is_empty(), "nothing to derive yet");
	let m = &script.checkpoint(C1).materialization;
	assert_eq!(m.state, MaterializationState::NotRequested);
	assert_eq!(m.requested_at, Some(at(3)));
	assert_eq!(script.request(C1, 4), Some(Ignored::Duplicate));

	script.see(uploaded(CheckpointKey::Copy(C1), "copy"), 5);
	assert!(
		script
			.commands
			.contains(&Command::MaterializeCheckpoint { checkpoint_id: C1 }),
		"{:?}",
		script.commands
	);
	let m = &script.checkpoint(C1).materialization;
	assert_eq!(m.state, MaterializationState::Pending);
	assert_eq!(m.requested_at, Some(at(3)), "the first request is kept");
}

#[test]
fn a_full_quota_pauses_without_burning_attempts_or_unsaving() {
	let mut script = Script::running();
	script.pending_tree(C1, 2);
	let layer = script.slot.layer.state;
	assert_eq!(
		script.run(
			Event::MaterializationBlocked {
				checkpoint: C1,
				detail: "tenant storage full".into()
			},
			3
		),
		None
	);
	let checkpoint = script.checkpoint(C1);
	assert_eq!(checkpoint.state, CheckpointState::Saved);
	assert!(checkpoint.digest.is_some());
	let m = &checkpoint.materialization;
	assert_eq!(m.state, MaterializationState::QuotaBlocked);
	assert_eq!(m.attempts, 0);
	assert_eq!(
		m.error.as_ref().map(|e| e.kind),
		Some(MaterializationErrorKind::Quota)
	);
	assert!(script.commands.is_empty());
	assert_eq!(script.slot.layer.state, layer);

	// A paused derivation cannot publish; a new request resumes it.
	assert_eq!(
		script.run(
			Event::Materialized {
				checkpoint: C1,
				tree: tree(100)
			},
			4
		),
		Some(Ignored::Stale)
	);
	assert_eq!(script.request(C1, 5), None);
	assert_eq!(
		script.commands,
		[Command::MaterializeCheckpoint { checkpoint_id: C1 }]
	);
	let m = &script.checkpoint(C1).materialization;
	assert_eq!(m.state, MaterializationState::Pending);
	assert_eq!(m.error, None);
	assert_eq!(m.requested_at, Some(at(2)));
}

#[test]
fn transient_failures_retry_until_the_budget_then_fail_keeping_the_copy() {
	let mut script = Script::running();
	script.pending_tree(C1, 2);
	let failed = |now| Event::MaterializationFailed {
		checkpoint: C1,
		kind: MaterializationErrorKind::Transient,
		detail: format!("blob store timeout {now}"),
	};
	for attempt in 1..MATERIALIZE_ATTEMPTS {
		assert_eq!(script.run(failed(attempt), 3), None);
		let m = &script.checkpoint(C1).materialization;
		assert_eq!(m.attempts, attempt);
		assert_eq!(m.state, MaterializationState::Pending);
		assert_eq!(
			script.commands,
			[Command::MaterializeCheckpoint { checkpoint_id: C1 }]
		);
	}
	script.run(failed(MATERIALIZE_ATTEMPTS), 4);
	let checkpoint = script.checkpoint(C1);
	assert_eq!(checkpoint.state, CheckpointState::Saved, "never Unsaved");
	assert_eq!(
		checkpoint.materialization.state,
		MaterializationState::Failed
	);
	assert_eq!(checkpoint.materialization.attempts, MATERIALIZE_ATTEMPTS);
	assert!(script.commands.is_empty());
	assert_eq!(script.slot.layer.state, LayerState::Active);

	// A failed tree is not retried by asking again, and a stale worker
	// cannot publish over it.
	assert_eq!(script.request(C1, 5), Some(Ignored::Duplicate));
	assert!(script.commands.is_empty());
	assert_eq!(
		script.run(
			Event::Materialized {
				checkpoint: C1,
				tree: tree(1)
			},
			5
		),
		Some(Ignored::Stale)
	);

	// A newer checkpoint materializes independently of the older failure.
	script.pending_tree(C2, 6);
	script.run(
		Event::Materialized {
			checkpoint: C2,
			tree: tree(300),
		},
		7,
	);
	assert_eq!(script.tree_state(C2), MaterializationState::Ready);
	assert_eq!(script.tree_state(C1), MaterializationState::Failed);
}

#[test]
fn a_permanent_failure_stops_at_once() {
	for kind in MaterializationErrorKind::ALL
		.iter()
		.copied()
		.filter(|kind| kind.permanent())
	{
		let mut script = Script::running();
		script.pending_tree(C1, 2);
		script.run(
			Event::MaterializationFailed {
				checkpoint: C1,
				kind,
				detail: "cannot derive".into(),
			},
			3,
		);
		let m = &script.checkpoint(C1).materialization;
		assert_eq!(m.state, MaterializationState::Failed, "{kind:?}");
		assert_eq!(m.attempts, 1);
		assert_eq!(m.error.as_ref().map(|e| e.kind), Some(kind));
		assert!(script.commands.is_empty());
	}
}

#[test]
fn newer_checkpoints_and_pod_stops_leave_a_pending_tree_alone() {
	// C2 and a Stint copy are saved while C1 derives.
	let mut script = Script::running();
	script.pending_tree(C1, 2);
	script.saved_copy(C2, 3);
	let stint = Uuid::from_u128(13);
	script.run(Event::StintEnded { stint_id: stint }, 4);
	script.see(uploaded(CheckpointKey::Stint(stint), "s13"), 5);
	assert_eq!(script.tree_state(C1), MaterializationState::Pending);
	assert_eq!(script.tree_state(C2), MaterializationState::NotRequested);

	// The parent Pod stops and the Layer is stowed.
	script.run(Event::Wait, 6);
	script.stopped(7);
	let key = script.final_key();
	script.see(uploaded(key, "f1"), 8);
	script.see(ObservationKind::VolumeGone { claim_uid: None }, 9);
	assert_eq!(script.slot.layer.state, LayerState::Stowed);
	assert_eq!(script.tree_state(C1), MaterializationState::Pending);

	// A replacement Pod starts from the stowed copy.
	script.run(Event::Place { pod_id: POD }, 10);
	assert_eq!(script.tree_state(C1), MaterializationState::Pending);
	script.run(
		Event::Materialized {
			checkpoint: C1,
			tree: tree(100),
		},
		11,
	);
	assert_eq!(script.tree_state(C1), MaterializationState::Ready);
}

#[test]
fn a_hand_over_and_a_release_keep_a_pending_tree() {
	let mut handed = Script::running();
	handed.pending_tree(C1, 2);
	handed.run(
		Event::HandedOver {
			task_id: Uuid::from_u128(7),
		},
		3,
	);
	assert_eq!(handed.checkpoint(C1).state, CheckpointState::Saved);
	assert_eq!(handed.tree_state(C1), MaterializationState::Pending);
	handed.run(
		Event::Materialized {
			checkpoint: C1,
			tree: tree(100),
		},
		4,
	);
	assert_eq!(handed.tree_state(C1), MaterializationState::Ready);

	let mut released = Script::running();
	released.pending_tree(C1, 2);
	released.run(Event::TaskEnded { stop_at: at(3) }, 3);
	released.stopped(4);
	let key = released.final_key();
	released.see(uploaded(key, "f1"), 5);
	released.see(
		ObservationKind::VolumeGone {
			claim_uid: Some("c1".into()),
		},
		6,
	);
	assert_eq!(released.slot.layer.state, LayerState::Released);
	assert_eq!(released.tree_state(C1), MaterializationState::Pending);
	released.run(
		Event::Materialized {
			checkpoint: C1,
			tree: tree(100),
		},
		7,
	);
	assert_eq!(released.tree_state(C1), MaterializationState::Ready);
}

#[test]
fn a_deleted_thread_ends_in_flight_trees_but_keeps_published_ones() {
	let mut script = Script::running();
	script.pending_tree(C2, 2);
	script.run(
		Event::Materialized {
			checkpoint: C2,
			tree: tree(300),
		},
		3,
	);
	script.pending_tree(C1, 4);
	script.run(Event::ThreadDeleted, 5);
	let m = &script.checkpoint(C1).materialization;
	assert_eq!(m.state, MaterializationState::NotRequested);
	assert_eq!(m.requested_at, None);
	assert_eq!(m.updated_at, Some(at(5)));
	assert_eq!(script.tree_state(C2), MaterializationState::Ready);

	// The worker that was deriving C1 finds nothing to publish, and nobody
	// may ask again.
	assert_eq!(
		script.run(
			Event::Materialized {
				checkpoint: C1,
				tree: tree(100)
			},
			6
		),
		Some(Ignored::Stale)
	);
	assert_eq!(script.request(C1, 6), Some(Ignored::Unexpected));
	assert!(script.commands.is_empty());
}

/// A Stint copy whose tree is pending when the volume vanishes after the
/// Task ended: the Layer recovers from that copy.
fn recovering_with_pending_tree() -> (Script, CheckpointKey, Uuid) {
	let key = CheckpointKey::Stint(Uuid::from_u128(9));
	let mut script = Script::running();
	script.run(
		Event::StintEnded {
			stint_id: Uuid::from_u128(9),
		},
		2,
	);
	script.see(uploaded(key, "s9"), 3);
	let stint = script.id_of(key);
	assert_eq!(script.request(stint, 3), None);
	script.run(Event::TaskEnded { stop_at: at(4) }, 4);
	script.stopped(5);
	script.see(
		ObservationKind::VolumeGone {
			claim_uid: Some("c1".into()),
		},
		6,
	);
	assert_eq!(script.slot.layer.state, LayerState::Recovering);
	assert_eq!(script.tree_state(stint), MaterializationState::Pending);
	(script, key, stint)
}

#[test]
fn discarding_the_layer_ends_a_pending_tree() {
	let (mut script, _, stint) = recovering_with_pending_tree();
	script.run(Event::Discard, 7);
	assert_eq!(script.slot.layer.state, LayerState::Released);
	assert_eq!(script.checkpoint(stint).state, CheckpointState::Saved);
	assert_eq!(script.tree_state(stint), MaterializationState::NotRequested);
	assert_eq!(
		script.run(
			Event::Materialized {
				checkpoint: stint,
				tree: tree(100)
			},
			8
		),
		Some(Ignored::Stale)
	);
}

#[test]
fn a_missing_copy_ends_its_tree() {
	let (mut script, key, stint) = recovering_with_pending_tree();
	script.run(
		Event::CopyChecked {
			checkpoint: key,
			present: false,
		},
		7,
	);
	let checkpoint = script.checkpoint(stint);
	assert_eq!(checkpoint.state, CheckpointState::Missing);
	assert_eq!(
		checkpoint.materialization.state,
		MaterializationState::NotRequested
	);
	assert_eq!(checkpoint.materialization.requested_at, None);
	assert_eq!(script.request(stint, 8), Some(Ignored::Stale));
	assert_eq!(
		script.run(
			Event::MaterializationFailed {
				checkpoint: stint,
				kind: MaterializationErrorKind::Transient,
				detail: "late".into()
			},
			8
		),
		Some(Ignored::Stale)
	);
	assert!(script.commands.is_empty());
}

#[test]
fn a_capture_that_goes_missing_drops_its_deferred_request() {
	let mut script = Script::running();
	script.run(Event::CopyNeeded { id: C1 }, 2);
	script.request(C1, 3);
	script.see(
		ObservationKind::VolumeGone {
			claim_uid: Some("c1".into()),
		},
		4,
	);
	let checkpoint = script.checkpoint(C1);
	assert_eq!(checkpoint.state, CheckpointState::Missing);
	assert_eq!(checkpoint.materialization.requested_at, None);
	assert!(
		!script.commands.iter().any(Command::materializes),
		"{:?}",
		script.commands
	);
}

#[test]
fn maintenance_requeues_only_a_pending_tree() {
	let mut script = Script::running();
	script.saved_copy(C1, 2);
	assert_eq!(
		script.run(Event::MaterializationRequeued { checkpoint: C1 }, 3),
		Some(Ignored::Stale)
	);
	script.request(C1, 3);
	assert_eq!(
		script.run(Event::MaterializationRequeued { checkpoint: C1 }, 4),
		None
	);
	assert_eq!(
		script.commands,
		[Command::MaterializeCheckpoint { checkpoint_id: C1 }]
	);
	assert_eq!(
		script.run(
			Event::MaterializationRequeued {
				checkpoint: Uuid::from_u128(99)
			},
			4
		),
		Some(Ignored::Stale)
	);
}

#[test]
fn a_final_copy_materializes_once_the_seam_names_it() {
	let mut script = Script::running();
	script.run(Event::TaskEnded { stop_at: at(2) }, 2);
	script.run(Event::Tick, 2);
	// The reducer creates a final copy unnamed; the seam gives it its row id.
	let stopped = next(
		&script.slot,
		&observed(
			&script.slot,
			ObservationKind::TerminationConfirmed { uid: "u1".into() },
		),
		at(3),
	)
	.unwrap();
	// The stop advances the Task generation, so the final copy is keyed by
	// the new one.
	let key = CheckpointKey::Final(stopped.slot.layer.task_generation);
	let created = stopped.slot.checkpoints.iter().find(|c| c.key == key);
	assert_eq!(created.map(|c| c.id), Some(None));
	script.stopped(3);
	script.see(uploaded(key, "f1"), 4);
	let id = script.id_of(key);
	assert_eq!(script.request(id, 5), None);
	assert_eq!(
		script.commands,
		[Command::MaterializeCheckpoint { checkpoint_id: id }]
	);
}

#[test]
fn text_values_and_backoff_are_stable() {
	for state in MaterializationState::ALL {
		assert_eq!(MaterializationState::parse(state.as_str()), Some(*state));
	}
	for kind in MaterializationErrorKind::ALL {
		assert_eq!(MaterializationErrorKind::parse(kind.as_str()), Some(*kind));
	}
	assert_eq!(MaterializationState::parse("unsaved"), None);
	assert_eq!(
		MaterializationState::default(),
		MaterializationState::NotRequested
	);
	assert!(!MaterializationErrorKind::Transient.permanent());
	assert!(!MaterializationErrorKind::Quota.permanent());
	assert!(MaterializationErrorKind::LegacyUnreconstructable.permanent());
	assert_eq!(
		(1..=4).map(materialize_backoff).collect::<Vec<_>>(),
		[1, 4, 16, 16].map(Duration::minutes)
	);
	assert!(
		Command::MaterializeCheckpoint { checkpoint_id: C1 }.materializes()
			&& !Command::ReturnReservation.materializes()
	);
	// The outbox stores commands as externally tagged JSON.
	let json = serde_json::to_value(Command::MaterializeCheckpoint { checkpoint_id: C1 }).unwrap();
	assert_eq!(
		json,
		serde_json::json!({ "MaterializeCheckpoint": { "checkpoint_id": C1 } })
	);
	assert_eq!(
		serde_json::from_value::<Command>(json).unwrap(),
		Command::MaterializeCheckpoint { checkpoint_id: C1 }
	);
}

#[test]
fn a_checkpoint_stored_before_trees_reads_as_not_requested() {
	let legacy = serde_json::json!({
		"key": { "of": "copy", "id": C1 },
		"state": "saved",
		"digest": "d",
		"attempts": 0,
		"requested": false,
		"retry_at": null
	});
	let checkpoint: Checkpoint = serde_json::from_value(legacy).unwrap();
	assert_eq!(checkpoint.id, None);
	assert_eq!(checkpoint.materialization, Materialization::default());
	assert!(checkpoint.consistent());
}

#[test]
fn the_consistency_predicate_mirrors_the_database_checks() {
	let mut checkpoint = Checkpoint::pending(CheckpointKey::Copy(C1));
	assert_eq!(checkpoint.id, Some(C1));
	assert!(checkpoint.consistent());
	checkpoint.materialization.state = MaterializationState::Pending;
	assert!(!checkpoint.consistent(), "pending tree on an unsaved copy");
	checkpoint.state = CheckpointState::Saved;
	checkpoint.digest = Some("d".into());
	assert!(checkpoint.consistent());
	checkpoint.materialization.state = MaterializationState::Ready;
	assert!(!checkpoint.consistent(), "ready without outputs");
	checkpoint.materialization.tree = Some(tree(1));
	assert!(checkpoint.consistent());
	checkpoint.materialization.state = MaterializationState::Failed;
	assert!(!checkpoint.consistent(), "outputs without ready");
}
