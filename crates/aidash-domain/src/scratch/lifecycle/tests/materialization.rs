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
