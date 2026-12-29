//! The Materializer through its database seam (ADR 0255 §3b, §5): a saved
//! checkpoint's archive derives into one tree, requests coalesce, a crash or
//! a lost command converges on the same tree, a long derivation keeps its
//! claim through the heartbeat without holding the Layer, a full Tenant
//! pauses the tree, and the version collector keeps exactly what a tree or a
//! pending construction still names.
use super::super::{
	bases, fold, outbox, preservation, snapshot,
	snapshot::tests::{finish, member},
	tests::machines::{Lost, Rig, observed, started},
	waits,
};
use super::*;
use crate::apps::execution::repositories::task_pods::publication::fixtures;
use crate::apps::execution::{
	models::task_pods::TaskLayerCommand,
	test_database::{DatabaseFixture, database},
};
use crate::database::fixture::PoolFixture as _;
use crate::database::test_root;
use aidash_application::{ports::blob_store::BlobStore, scratch::space_base::TaskPlacement};
use aidash_domain::{
	capabilities::Digest,
	scratch::lifecycle::{
		CheckpointKey, Command, Ignored, LayerState, Observation, ObservationKind, PodEndReason,
	},
};
use chrono::DateTime;
use sha2::{Digest as _, Sha256};
use std::{collections::BTreeMap, sync::Arc};
use tokio::{sync::Notify, time::timeout};

/// Clocks short enough for a test; a busy command runs again at once.
const FAST: Timing = Timing {
	lease: Duration::from_secs(30),
	heartbeat: Duration::from_millis(200),
	idle: Duration::from_millis(50),
	busy_retry: Duration::ZERO,
	quota_retry: Duration::ZERO,
	maintenance: Duration::from_millis(100),
};

/// How long a step that must not wait on a materialization may take.
const PROMPT: Duration = Duration::from_secs(5);

fn sha(bytes: &[u8]) -> Digest {
	Digest::from_bytes(Sha256::digest(bytes).into())
}

/// A PAX extended header for the next member, as the Runner writes one.
fn pax(out: &mut Vec<u8>, records: &[(&str, &str)]) {
	let mut data = Vec::new();
	for (key, value) in records {
		let body = format!(" {key}={value}\n");
		// The length counts its own digits.
		let mut len = body.len() + 1;
		while format!("{len}{body}").len() != len {
			len += 1;
		}
		data.extend_from_slice(format!("{len}{body}").as_bytes());
	}
	member(out, "PaxHeader", b'x', &data, "");
}

/// The change time the Runner records on `work/a.txt`.
const CTIME_NS: i64 = 1_700_000_000_123_456_789;

/// An archive with every kind an Upper manifest records: two files (one
/// with a change time), a hardlink, a directory, an opaque directory, a
/// whiteout, a symlink and a FIFO.
fn archive(text: &[u8]) -> Vec<u8> {
	let mut out = Vec::new();
	pax(&mut out, &[("AIDASH.ctime_ns", &CTIME_NS.to_string())]);
	member(&mut out, "work/a.txt", b'0', text, "");
	member(&mut out, "work/link", b'1', b"", "work/a.txt");
	member(&mut out, "work/dir/", b'5', b"", "");
	pax(&mut out, &[("AIDASH.xattr.trusted.overlay.opaque", "eQ==")]);
	member(&mut out, "work/fresh/", b'5', b"", "");
	member(&mut out, "work/gone", b'3', b"", "");
	member(&mut out, "work/sym", b'2', b"", "a.txt");
	member(&mut out, "work/pipe", b'6', b"", "");
	member(&mut out, "home/.profile", b'0', b"export X=1\n", "");
	finish(out)
}

/// A running Layer of a new Task, with its placement.
async fn placed_layer(rig: &Rig) -> (Uuid, Uuid, TaskPlacement) {
	let task = rig.task().await;
	let (layer, placed) = run_layer(rig, task).await;
	(task, layer, placed)
}

/// Place `task` and report that its sandbox started.
async fn run_layer(rig: &Rig, task: Uuid) -> (Uuid, TaskPlacement) {
	let (layer, placed) = rig.place(task).await;
	let now = lifecycle::clock(Utc::now());
	rig.step(layer, observed(&placed, started("claim-1"), now), now)
		.await;
	(layer, placed)
}

/// A running Layer of a new Task.
async fn running_layer(rig: &Rig) -> (Uuid, Uuid) {
	let (task, layer, _) = placed_layer(rig).await;
	(task, layer)
}

/// The observation of `kind` the Runner reports for the Layer itself.
fn layer_report(layer: Uuid, generation: std::num::NonZeroU64, kind: ObservationKind) -> Event {
	Event::Observed(Observation {
		pod_id: None,
		task_layer_id: Some(layer),
		pod_generation: None,
		task_generation: Some(generation),
		observed_at: lifecycle::clock(Utc::now()),
		kind,
	})
}

/// End the Layer's Task and drive the Layer to `Released` through its final
/// copy, as the Runner's reports would under ADR 0278.
async fn release_layer(rig: &Rig, layer: Uuid, placed: &TaskPlacement) {
	let now = lifecycle::clock(Utc::now());
	let ended = rig
		.step(layer, Event::TaskEnded { stop_at: now }, now)
		.await;
	assert_eq!(ended.step.slot.layer.state, LayerState::Saving);
	let key = ended
		.step
		.commands
		.iter()
		.find_map(|c| match c {
			Command::TakeSnapshot { checkpoint, .. } => Some(*checkpoint),
			_ => None,
		})
		.expect("the final copy is taken from the live Draining Pod");
	let generation = ended.step.slot.layer.task_generation;
	let saved = rig
		.step(
			layer,
			layer_report(
				layer,
				generation,
				ObservationKind::SnapshotUploaded {
					checkpoint: key,
					digest: Digest::from_bytes([7; 32]).to_string(),
					bytes: 10,
				},
			),
			now,
		)
		.await;
	assert_eq!(saved.step.slot.layer.state, LayerState::Releasing);
	let gone = rig
		.step(
			layer,
			observed(
				placed,
				ObservationKind::PodGone {
					uid: "uid-1".into(),
					reason: PodEndReason::Stopped,
				},
				now,
			),
			now,
		)
		.await;
	let generation = gone.step.slot.layer.task_generation;
	let released = rig
		.step(
			layer,
			layer_report(
				layer,
				generation,
				ObservationKind::VolumeGone {
					claim_uid: Some("claim-1".into()),
				},
			),
			now,
		)
		.await;
	assert_eq!(released.step.slot.layer.state, LayerState::Released);
}

/// Delete the Thread of a running Layer and drive it until the seam forgets
/// it: the Pod stops, the volume goes, and the Layer's rows are deleted.
async fn forget_layer(rig: &Rig, layer: Uuid, placed: &TaskPlacement) {
	let now = lifecycle::clock(Utc::now());
	rig.step(layer, Event::ThreadDeleted, now).await;
	rig.step(layer, Event::Tick, now).await;
	rig.step(
		layer,
		observed(
			placed,
			ObservationKind::PodGone {
				uid: "uid-1".into(),
				reason: PodEndReason::Stopped,
			},
			now,
		),
		now,
	)
	.await;
	let generation = rig.slot(layer).await.layer.task_generation;
	let gone = rig
		.step(
			layer,
			layer_report(
				layer,
				generation,
				ObservationKind::VolumeGone {
					claim_uid: Some("claim-1".into()),
				},
			),
			now,
		)
		.await;
	assert!(
		gone.step
			.commands
			.iter()
			.any(|c| matches!(c, Command::ForgetLayer)),
		"the deleted Thread's Layer is forgotten"
	);
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	assert!(lifecycle::load(&mut tx, layer).await.unwrap().is_none());
	tx.commit().await.unwrap();
}

/// Claim the command that is due first, as a worker does.
async fn claim_due(rig: &Rig, timing: Timing) -> Option<Claimed> {
	let (command, _) = test_root(async |outside| claim::peek(outside, &rig.store).await)
		.await
		.unwrap()?;
	test_root(async |outside| claim::claim(outside, &rig.store, command, timing).await)
		.await
		.unwrap()
}

/// Claim the due command and build its tree, stopping before Phase C.
async fn mid_flight(rig: &Rig, timing: Timing) -> (Claimed, construct::Built) {
	let (_stop, stopping) = watch::channel(false);
	let permit = snapshot::spool_permit(1 << 20).await.unwrap();
	let claimed = claim_due(rig, timing).await.expect("the command is due");
	let built = test_root(async |outside| {
		construct::run(
			outside,
			&rig.store,
			&claimed,
			Some(permit),
			snapshot::spool_capacity(),
			Arc::new(AtomicBool::new(false)),
			&stopping,
		)
		.await
	})
	.await
	.unwrap_or_else(|failure| panic!("the build succeeds: {failure:?}"));
	(claimed, built)
}

/// Delete the lifecycle commands, so a test runs the Layer outbox over the
/// materialize command alone; this Rig has no Runner to answer the others.
async fn drop_lifecycle_commands(rig: &Rig) {
	sqlx::query("DELETE FROM execution_task_layer_commands WHERE command_kind = $1")
		.bind(lifecycle::LIFECYCLE_COMMANDS)
		.execute(rig.store.pool.fixture_driver())
		.await
		.unwrap();
}

/// Store `bytes` as a durable archive blob.
async fn store_archive(rig: &Rig, bytes: &[u8]) -> Digest {
	fixtures::store_blobs(&rig.store, "acme", [bytes.to_vec()]).await[0]
}

/// Save a copy of `layer` whose archive is `bytes`, as the outbox's snapshot
/// answer does; `provenance` false leaves a legacy row without capture
/// inputs.
async fn save_copy(rig: &Rig, layer: Uuid, bytes: &[u8], provenance: bool) -> Uuid {
	let id = Uuid::new_v4();
	let now = lifecycle::clock(Utc::now());
	rig.step(layer, Event::CopyNeeded { id }, now).await;
	upload_copy(rig, layer, id, bytes, provenance).await;
	id
}

async fn upload_copy(rig: &Rig, layer: Uuid, id: Uuid, bytes: &[u8], provenance: bool) {
	upload(rig, layer, CheckpointKey::Copy(id), bytes, provenance).await;
}

/// Answer the copy `key` of `layer` already asked for with an archive of
/// `bytes`, as the outbox's snapshot answer does.
async fn upload(rig: &Rig, layer: Uuid, key: CheckpointKey, bytes: &[u8], provenance: bool) {
	let now = lifecycle::clock(Utc::now());
	let digest = store_archive(rig, bytes).await;
	let generation = rig.slot(layer).await.layer.task_generation;
	let saved = rig
		.step(
			layer,
			Event::Observed(Observation {
				pod_id: None,
				task_layer_id: Some(layer),
				pod_generation: None,
				task_generation: Some(generation),
				observed_at: now,
				kind: ObservationKind::SnapshotUploaded {
					checkpoint: key,
					digest: digest.to_string(),
					bytes: bytes.len() as u64,
				},
			}),
			now,
		)
		.await;
	assert_eq!(saved.step.ignored, None, "the copy is saved");
	if provenance {
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
		let mut rows = lifecycle::load(&mut tx, layer).await.unwrap().unwrap();
		let capture = lifecycle::Capture::of(&rows.layer, generation);
		lifecycle::record_capture(&mut *tx, &mut rows, key, &capture, bytes.len() as u64)
			.await
			.unwrap();
		tx.commit().await.unwrap();
	}
}

async fn request(rig: &Rig, layer: Uuid, checkpoint: Uuid) -> lifecycle::Applied {
	let now = lifecycle::clock(Utc::now());
	rig.step(layer, Event::MaterializationRequested { checkpoint }, now)
		.await
}

async fn checkpoint(rig: &Rig, layer: Uuid, id: Uuid) -> LayerCheckpoint {
	rig.rows(layer)
		.await
		.checkpoints
		.into_iter()
		.find(|row| row.id == id)
		.expect("the checkpoint is stored")
}

async fn materialize_commands(rig: &Rig) -> Vec<TaskLayerCommand> {
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	let rows = TaskLayerCommand::objects()
		.filter(
			TaskLayerCommand::field_command_kind().eq(lifecycle::MATERIALIZE_COMMANDS.to_owned()),
		)
		.all_with_executor(&mut *tx)
		.await
		.unwrap();
	tx.commit().await.unwrap();
	rows
}

async fn tree(rig: &Rig, checkpoint: Uuid) -> read::TreeStatus {
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	let status = read::tree_of(&mut *tx, checkpoint)
		.await
		.unwrap()
		.expect("the checkpoint is stored");
	tx.commit().await.unwrap();
	status
}

async fn ready(rig: &Rig, checkpoint: Uuid) -> read::ReadyTree {
	match tree(rig, checkpoint).await {
		read::TreeStatus::Ready(tree) => tree,
		other => panic!("the tree is not ready: {other:?}"),
	}
}

async fn versions(rig: &Rig) -> Vec<SpaceBaseVersion> {
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	let rows = SpaceBaseVersion::objects()
		.filter(SpaceBaseVersion::field_scratch_space_id().eq(rig.space))
		.all_with_executor(&mut *tx)
		.await
		.unwrap();
	tx.commit().await.unwrap();
	rows
}

/// The files the version `id` names.
async fn files_of(rig: &Rig, id: Uuid) -> fold::Files {
	let version = versions(rig)
		.await
		.into_iter()
		.find(|version| version.id == id)
		.expect("the version is stored");
	fold::load_base(
		&rig.store,
		"acme",
		&version.digest,
		version.manifest_bytes as u64,
	)
	.await
	.unwrap()
}

/// The members the inherited layout `id` restores, by their path in the volume.
async fn layout_of(rig: &Rig, id: Uuid) -> BTreeMap<String, serde_json::Value> {
	let digest = files_of(rig, id).await["layout.json"];
	let bytes = fold::blob(&rig.store, "acme", digest, 1 << 20)
		.await
		.unwrap();
	serde_json::from_slice(&bytes).unwrap()
}

async fn version_exists(rig: &Rig, id: Uuid) -> bool {
	versions(rig).await.iter().any(|row| row.id == id)
}

/// Run due commands until none is left, then one batch of the Folds they
/// unblocked.
async fn drain(rig: &Rig) {
	let (_stop, stopping) = watch::channel(false);
	for _ in 0..16 {
		if !test_root(async |outside| once(outside, &rig.store, FAST, &stopping).await)
			.await
			.unwrap()
		{
			return test_root(async |outside| {
				super::super::events::folds(outside, &rig.store).await
			})
			.await
			.unwrap();
		}
	}
	panic!("the Materializer kept finding work");
}

/// Collect the Space's unreferenced versions under its locks.
async fn collect(rig: &Rig) {
	test_root(async |outside| collect_abandoned(outside, &rig.store, rig.space).await)
		.await
		.unwrap();
}

/// A version of `files` that nothing names yet.
async fn loose_version(rig: &Rig, files: &[(&str, &[u8])]) -> SpaceBaseVersion {
	let mut manifest = BTreeMap::new();
	for (path, bytes) in files {
		manifest.insert((*path).to_owned(), store_archive(rig, bytes).await);
	}
	fixtures::store_version(&rig.store, "acme", rig.space, manifest, false).await
}

async fn set_retained_limit(rig: &Rig, limit: Option<i64>) {
	let pool = rig.store.pool.fixture_driver();
	sqlx::query("DELETE FROM core_capacity_limits WHERE tenant = 'acme'")
		.execute(pool)
		.await
		.unwrap();
	if let Some(limit) = limit {
		sqlx::query(
			"INSERT INTO core_capacity_limits (tenant, retained_bytes, revision) VALUES ('acme', $1, 1)",
		)
		.bind(limit)
		.execute(pool)
		.await
		.unwrap();
	}
}

/// A saved checkpoint derives into the same work tree and layout a live
/// hand-off of its archive builds, plus an Upper manifest of the archive's
/// own members; the published tree pins its versions and ends their
/// construction.
#[rstest::rstest]
#[tokio::test]
async fn a_saved_checkpoint_derives_the_tree_a_live_hand_off_builds(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = Rig::new(&db, None).await;
	let (_, layer) = running_layer(&rig).await;
	let bytes = archive(b"alpha");
	let id = save_copy(&rig, layer, &bytes, true).await;
	assert!(matches!(
		tree(&rig, id).await,
		read::TreeStatus::NotRequested
	));
	let requested = request(&rig, layer, id).await;
	assert!(requested.step.commands.iter().any(
		|c| matches!(c, Command::MaterializeCheckpoint { checkpoint_id } if *checkpoint_id == id)
	));
	assert!(matches!(tree(&rig, id).await, read::TreeStatus::Pending));

	drain(&rig).await;

	let published = ready(&rig, id).await;
	let row = checkpoint(&rig, layer, id).await;
	assert_eq!(
		row.materialization_state,
		MaterializationState::Ready.as_str()
	);
	assert_eq!(row.materialization_attempts, 0);
	assert!(materialize_commands(&rig).await.is_empty());
	for version in [
		&published.upper_manifest,
		&published.effective_work,
		&published.inherited_layout,
	] {
		assert_eq!(version.constructing_for, None, "construction ended");
	}

	// The live hand-off derivation of the same archive over the same inputs.
	let blobs = rig.store.capabilities.blob_store().await.unwrap();
	let base = versions(&rig)
		.await
		.into_iter()
		.find(|version| Some(version.id) == row.input_base_version_id)
		.expect("the capture base exists");
	let (work, layout) = fold::load_release_inputs_with(
		blobs.as_ref(),
		"acme",
		(&base.digest, u64::try_from(base.manifest_bytes).unwrap()),
		None,
	)
	.await
	.unwrap();
	let spool = snapshot::spool_verified_blob(blobs.as_ref(), "acme", sha(&bytes))
		.await
		.unwrap();
	let members = spool.members().await.unwrap();
	let restore = snapshot::restore_bytes(&members).unwrap();
	let live = fold::derive_release(spool, members, work, layout)
		.await
		.unwrap();
	assert_eq!(
		read::effective_work(blobs.as_ref(), "acme", &published)
			.await
			.unwrap(),
		live.work
	);
	assert_eq!(
		read::inherited_layout(blobs.as_ref(), "acme", &published)
			.await
			.unwrap(),
		live.layout
	);
	let recorded = |bytes: u64| Some(i64::try_from(bytes).unwrap());
	assert_eq!(row.restore_uncompressed_bytes, recorded(restore));
	let retained: u64 = live.files.values().map(|blob| blob.size).sum();
	assert_eq!(row.retained_bytes, recorded(retained));
	let upper = read::upper_manifest(blobs.as_ref(), "acme", &published)
		.await
		.unwrap();
	assert_eq!(
		upper.keys().map(String::as_str).collect::<Vec<_>>(),
		[
			"home/.profile",
			"work/a.txt",
			"work/dir",
			"work/fresh",
			"work/gone",
			"work/link",
			"work/pipe",
			"work/sym",
		],
		"the Upper manifest lists exactly the archive's own members"
	);
	let alpha = sha(b"alpha").to_string();
	let file = &upper["work/a.txt"];
	assert_eq!(file["kind"], "file");
	assert_eq!(file["digest"], alpha);
	assert_eq!(file["size"], 5);
	assert_eq!(file["ctime_ns"], CTIME_NS);
	assert_eq!(file["hardlink"], serde_json::Value::Null);
	assert_eq!(upper["home/.profile"]["size"], 11);
	assert_eq!(upper["home/.profile"]["ctime_ns"], serde_json::Value::Null);
	let link = &upper["work/link"];
	assert_eq!(link["kind"], "file");
	assert_eq!(link["digest"], alpha);
	assert_eq!(link["size"], 5);
	assert_eq!(link["hardlink"], "work/a.txt");
	assert_eq!(upper["work/dir"]["kind"], "directory");
	assert_eq!(upper["work/fresh"]["kind"], "opaque");
	assert_eq!(upper["work/gone"]["kind"], "deleted");
	let symlink = &upper["work/sym"];
	assert_eq!(symlink["kind"], "symlink");
	assert_eq!(symlink["symlink"], "a.txt");
	assert_eq!(upper["work/pipe"]["kind"], "fifo");
	assert_eq!(upper["work/pipe"]["fifo"], true);
	for (path, entry) in &upper {
		let file = entry["kind"] == "file";
		assert_eq!(
			entry.get("size").is_some(),
			file,
			"{path}: only files carry a size"
		);
		assert_eq!(
			entry.get("digest").is_some(),
			file,
			"{path}: only files carry a digest"
		);
		// Everything else is the layout entry a Runner restores.
		let mut restored = entry.clone();
		restored.as_object_mut().unwrap().remove("size");
		assert_eq!(restored, live.layout[path], "{path}");
	}
	assert!(
		live.layout
			.values()
			.all(|entry| entry.get("size").is_none()),
		"the layout keeps the shape Runners restore"
	);
}

/// A checkpoint saved before capture provenance existed fails for good as
/// `LegacyUnreconstructable`; nothing guesses its inputs from the live Layer.
#[rstest::rstest]
#[tokio::test]
async fn a_legacy_checkpoint_fails_without_guessing_its_inputs(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = Rig::new(&db, None).await;
	let (_, layer) = running_layer(&rig).await;
	let id = save_copy(&rig, layer, &archive(b"legacy"), false).await;
	request(&rig, layer, id).await;
	let before = versions(&rig).await.len();

	drain(&rig).await;

	match tree(&rig, id).await {
		read::TreeStatus::Failed(error) => {
			assert_eq!(
				error.kind,
				MaterializationErrorKind::LegacyUnreconstructable
			);
		}
		other => panic!("expected a terminal failure, got {other:?}"),
	}
	let row = checkpoint(&rig, layer, id).await;
	assert_eq!(row.materialization_attempts, 1);
	assert!(materialize_commands(&rig).await.is_empty());
	assert_eq!(versions(&rig).await.len(), before, "no version was started");
}

/// Neither Layer outbox path runs a materialize command: it stays queued
/// and unclaimed for the Materializer.
#[rstest::rstest]
#[tokio::test]
async fn the_layer_outbox_never_runs_a_materialize_command(#[future] database: DatabaseFixture) {
	let db = database.await;
	let rig = Rig::new(&db, None).await;
	let (_, layer) = running_layer(&rig).await;
	let id = save_copy(&rig, layer, &archive(b"outbox"), true).await;
	request(&rig, layer, id).await;
	drop_lifecycle_commands(&rig).await;
	let queued = materialize_commands(&rig).await;
	assert_eq!(queued.len(), 1);

	test_root(async |outside| outbox::run_layer_now(outside, &rig.store, layer).await)
		.await
		.unwrap();
	test_root(async |outside| outbox::run(outside, &rig.store).await)
		.await
		.unwrap();

	let commands = materialize_commands(&rig).await;
	assert_eq!(commands.len(), 1);
	assert_eq!(commands[0].id, queued[0].id);
	assert_eq!(commands[0].checkpoint_id, Some(id));
	assert_eq!(commands[0].attempts, 0);
	assert_eq!(commands[0].claim_token, None);
	assert_eq!(commands[0].next_attempt_at, queued[0].next_attempt_at);
	assert!(matches!(tree(&rig, id).await, read::TreeStatus::Pending));
}

/// Regression 3: while C1's tree is pending, a newer copy C2, a hand-over
/// and a rebase of the Layer change nothing C1 derives from; C1 publishes
/// from its own archive and pinned inputs.
#[rstest::rstest]
#[tokio::test]
async fn a_pending_tree_keeps_its_inputs_through_a_newer_copy_a_hand_over_and_a_rebase(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = Rig::new(&db, None).await;
	let (_, layer) = running_layer(&rig).await;
	let c1 = save_copy(&rig, layer, &archive(b"first"), true).await;
	request(&rig, layer, c1).await;
	let pinned_base = checkpoint(&rig, layer, c1)
		.await
		.input_base_version_id
		.unwrap();

	let c2 = save_copy(&rig, layer, &archive(b"second"), true).await;
	let successor = rig.task().await;
	let now = lifecycle::clock(Utc::now());
	rig.step(layer, Event::HandedOver { task_id: successor }, now)
		.await;
	// A rebase moves the Layer onto a new base; the old one is no longer
	// current and only C1's capture names it.
	let rebased = loose_version(&rig, &[("README.md", b"rebased")]).await;
	sqlx::query(
		"UPDATE execution_task_layers SET base_version_id = $1, space_ancestor_id = NULL WHERE id = $2",
	)
	.bind(rebased.id)
	.bind(layer)
	.execute(rig.store.pool.fixture_driver())
	.await
	.unwrap();
	sqlx::query(
		"UPDATE execution_space_base_versions SET is_current = (id = $1) WHERE scratch_space_id = $2",
	)
	.bind(rebased.id)
	.bind(rig.space)
	.execute(rig.store.pool.fixture_driver())
	.await
	.unwrap();
	collect(&rig).await;
	assert!(
		version_exists(&rig, pinned_base).await,
		"C1's capture base survives the rebase"
	);

	drain(&rig).await;

	let published = ready(&rig, c1).await;
	let blobs = rig.store.capabilities.blob_store().await.unwrap();
	let upper = read::upper_manifest(blobs.as_ref(), "acme", &published)
		.await
		.unwrap();
	assert_eq!(upper["work/a.txt"]["digest"], sha(b"first").to_string());
	let work = read::effective_work(blobs.as_ref(), "acme", &published)
		.await
		.unwrap();
	assert!(
		!work.contains_key("README.md"),
		"the rebased base is not C1's input"
	);
	assert!(matches!(
		tree(&rig, c2).await,
		read::TreeStatus::NotRequested
	));
}

/// Regression 3: deleting the Thread while the tree is pending discards the
/// Layer and ends the request; the queued command finds nothing to publish,
/// drops without an event, and leaves no version under construction. (A
/// person's discard needs an ended, Unsaved Layer; the reducer tests cover
/// it.)
#[rstest::rstest]
#[tokio::test]
async fn a_thread_deletion_while_pending_drops_the_command_without_a_tree(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = Rig::new(&db, None).await;
	let (_, layer) = running_layer(&rig).await;
	let id = save_copy(&rig, layer, &archive(b"discarded"), true).await;
	request(&rig, layer, id).await;
	let now = lifecycle::clock(Utc::now());
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	lifecycle::apply(&mut tx, layer, &Event::ThreadDeleted, now)
		.await
		.unwrap();
	tx.commit().await.unwrap();

	drain(&rig).await;

	assert!(materialize_commands(&rig).await.is_empty());
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	if let Some(status) = read::tree_of(&mut *tx, id).await.unwrap() {
		assert!(
			matches!(status, read::TreeStatus::NotRequested),
			"the request ended: {status:?}"
		);
	}
	tx.commit().await.unwrap();
	assert!(
		versions(&rig)
			.await
			.iter()
			.all(|row| row.constructing_for.is_none()),
		"no construction is left"
	);
}

/// Regression 3: a tree invalidated while a worker is between building and
/// publishing it (the Thread is deleted, or the Layer is forgotten
/// altogether) publishes nothing; the command ends without an event and
/// maintenance collects the versions the worker began.
#[rstest::rstest]
#[case::thread_deleted(false)]
#[case::forgotten(true)]
#[tokio::test]
async fn a_tree_invalidated_mid_flight_publishes_nothing_and_its_versions_are_collected(
	#[future] database: DatabaseFixture,
	#[case] forget: bool,
) {
	let db = database.await;
	let rig = Rig::new(&db, None).await;
	let (_, layer, placed) = placed_layer(&rig).await;
	let id = save_copy(&rig, layer, &archive(b"mid-flight"), true).await;
	request(&rig, layer, id).await;
	let (claimed, built) = mid_flight(&rig, FAST).await;
	let begun: Vec<Uuid> = versions(&rig)
		.await
		.iter()
		.filter(|row| row.constructing_for == Some(id))
		.map(|row| row.id)
		.collect();
	assert_eq!(begun.len(), 3, "the worker began all three versions");

	if forget {
		forget_layer(&rig, layer, &placed).await;
	} else {
		let now = lifecycle::clock(Utc::now());
		rig.step(layer, Event::ThreadDeleted, now).await;
	}
	let failure =
		test_root(async |outside| construct::finalize(outside, &rig.store, &claimed, built).await)
			.await
			.expect_err("nothing publishes");
	assert!(matches!(failure, Failure::Stale), "{failure:?}");
	crate::database::test_root(async |outside| {
		settle(outside, &rig.store, &claimed, failure, FAST).await
	})
	.await
	.unwrap();

	assert!(materialize_commands(&rig).await.is_empty());
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	let status = read::tree_of(&mut *tx, id).await.unwrap();
	tx.commit().await.unwrap();
	if forget {
		assert!(status.is_none(), "the checkpoint went with the Layer");
	} else {
		assert!(
			matches!(status, Some(read::TreeStatus::NotRequested)),
			"the request ended: {status:?}"
		);
	}
	crate::database::test_root(async |outside| maintain(outside, &rig.store, FAST).await)
		.await
		.unwrap();
	for version in begun {
		assert!(
			!version_exists(&rig, version).await,
			"abandoned version {version} is collected"
		);
	}
}

/// Regression 4: repeated requests coalesce into one command; a worker that
/// built the versions and crashed before publishing, then a lost command,
/// converge on one tree that reuses the versions the crashed attempt began.
#[rstest::rstest]
#[tokio::test]
async fn coalesced_requests_a_crash_and_a_lost_command_converge_on_one_tree(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = Rig::new(&db, None).await;
	let (_, layer) = running_layer(&rig).await;
	let id = save_copy(&rig, layer, &archive(b"crash"), true).await;
	request(&rig, layer, id).await;
	let again = request(&rig, layer, id).await;
	assert_eq!(again.step.ignored, Some(Ignored::Duplicate));
	assert_eq!(materialize_commands(&rig).await.len(), 1);

	// A worker claims with a short lease, builds, and dies before Phase C.
	let short = Timing {
		lease: Duration::from_millis(500),
		..FAST
	};
	let (_stop, stopping) = watch::channel(false);
	let permit = snapshot::spool_permit(1 << 20).await.unwrap();
	let claimed = claim_due(&rig, short).await.expect("the command is due");
	let built = test_root(async |outside| {
		construct::run(
			outside,
			&rig.store,
			&claimed,
			Some(permit),
			snapshot::spool_capacity(),
			Arc::new(AtomicBool::new(false)),
			&stopping,
		)
		.await
	})
	.await
	.unwrap_or_else(|failure| panic!("the build succeeds: {failure:?}"));
	let crashed = built.tree;
	assert!(
		versions(&rig)
			.await
			.iter()
			.any(|row| row.constructing_for == Some(id)),
		"the crashed attempt left its versions under construction"
	);
	// Its versions survive collection while the tree is pending.
	collect(&rig).await;
	for version in [
		crashed.upper_manifest,
		crashed.effective_work,
		crashed.inherited_layout,
	] {
		assert!(version_exists(&rig, version).await);
	}
	tokio::time::sleep(Duration::from_millis(700)).await;
	// The command is lost too; maintenance requeues the pending tree.
	sqlx::query("DELETE FROM execution_task_layer_commands WHERE checkpoint_id = $1")
		.bind(id)
		.execute(rig.store.pool.fixture_driver())
		.await
		.unwrap();
	crate::database::test_root(async |outside| maintain(outside, &rig.store, FAST).await)
		.await
		.unwrap();
	let requeued = materialize_commands(&rig).await;
	assert_eq!(requeued.len(), 1);
	assert_eq!(requeued[0].checkpoint_id, Some(id));
	// Maintenance is idempotent: a second pass adds nothing.
	crate::database::test_root(async |outside| maintain(outside, &rig.store, FAST).await)
		.await
		.unwrap();
	assert_eq!(materialize_commands(&rig).await.len(), 1);

	drain(&rig).await;

	let published = ready(&rig, id).await;
	assert_eq!(published.upper_manifest.id, crashed.upper_manifest);
	assert_eq!(published.effective_work.id, crashed.effective_work);
	assert_eq!(published.inherited_layout.id, crashed.inherited_layout);
	assert!(materialize_commands(&rig).await.is_empty());
	let rows = versions(&rig).await;
	assert!(rows.iter().all(|row| row.constructing_for.is_none()));
	let mut digests: Vec<&str> = rows.iter().map(|row| row.digest.as_str()).collect();
	digests.sort_unstable();
	digests.dedup();
	assert_eq!(digests.len(), rows.len(), "one version per digest");
	assert_eq!(
		checkpoint(&rig, layer, id).await.materialization_attempts,
		0
	);
}

/// Regression 4: two checkpoints with the same archive, run by two workers
/// at once, share one set of versions: one constructs, the other waits and
/// adopts them.
#[rstest::rstest]
#[tokio::test]
async fn concurrent_workers_on_identical_archives_share_one_tree(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = Rig::new(&db, None).await;
	let (_, layer) = running_layer(&rig).await;
	let bytes = archive(b"same");
	let first = save_copy(&rig, layer, &bytes, true).await;
	let second = save_copy(&rig, layer, &bytes, true).await;
	request(&rig, layer, first).await;
	request(&rig, layer, second).await;

	// Each worker runs on its own task, as the pool runs them: a task holds
	// at most one open transaction across blob IO (ADR 0224).
	let (_stop, stopping) = watch::channel(false);
	let worker = || {
		let store = rig.store.clone();
		let stopping = stopping.clone();
		tokio::spawn(async move {
			test_root(async |outside| once(outside, &store, FAST, &stopping).await).await
		})
	};
	let (a, b) = tokio::join!(worker(), worker());
	a.unwrap().unwrap();
	b.unwrap().unwrap();
	drain(&rig).await;

	let one = ready(&rig, first).await;
	let two = ready(&rig, second).await;
	assert_eq!(one.upper_manifest.id, two.upper_manifest.id);
	assert_eq!(one.effective_work.id, two.effective_work.id);
	assert_eq!(one.inherited_layout.id, two.inherited_layout.id);
	assert_eq!(
		checkpoint(&rig, layer, first)
			.await
			.materialization_attempts,
		0
	);
	assert_eq!(
		checkpoint(&rig, layer, second)
			.await
			.materialization_attempts,
		0
	);
	assert!(
		versions(&rig)
			.await
			.iter()
			.all(|row| row.constructing_for.is_none())
	);
}

/// A worker claims only the command it prepared for. Two workers that saw the
/// same archive beyond the spool budget do not fail the archive behind it,
/// which one of them would otherwise claim without any reservation.
#[rstest::rstest]
#[tokio::test]
async fn a_worker_claims_only_the_archive_it_reserved_for(#[future] database: DatabaseFixture) {
	let db = database.await;
	let rig = Rig::new(&db, None).await;
	let (_, layer) = running_layer(&rig).await;
	let oversized = save_copy(&rig, layer, &archive(b"oversized"), true).await;
	let small = save_copy(&rig, layer, &archive(b"small"), true).await;
	request(&rig, layer, oversized).await;
	request(&rig, layer, small).await;
	let pool = rig.store.pool.fixture_driver();
	sqlx::query("UPDATE execution_layer_checkpoints SET archive_bytes = $1 WHERE id = $2")
		.bind(i64::try_from(snapshot::spool_capacity()).unwrap() + 1)
		.bind(oversized)
		.execute(pool)
		.await
		.unwrap();
	sqlx::query(
		"UPDATE execution_task_layer_commands SET next_attempt_at = now() - interval '1 minute' WHERE checkpoint_id = $1",
	)
	.bind(oversized)
	.execute(pool)
	.await
	.unwrap();

	let (first, _) = test_root(async |outside| claim::peek(outside, &rig.store).await)
		.await
		.unwrap()
		.unwrap();
	let (second, _) = test_root(async |outside| claim::peek(outside, &rig.store).await)
		.await
		.unwrap()
		.unwrap();
	assert_eq!(first, second, "both workers see the oversized archive");
	let claimed = test_root(async |outside| claim::claim(outside, &rig.store, first, FAST).await)
		.await
		.unwrap()
		.expect("the first worker claims it");
	assert_eq!(claimed.checkpoint, oversized);
	assert!(
		test_root(async |outside| claim::claim(outside, &rig.store, second, FAST).await)
			.await
			.unwrap()
			.is_none(),
		"the second worker takes nothing else in its place"
	);

	// It looks again, and builds the archive behind.
	drain(&rig).await;
	ready(&rig, small).await;
	assert_eq!(
		checkpoint(&rig, layer, small)
			.await
			.materialization_attempts,
		0
	);
}

/// A claim that another worker of this process took over stays renewed when
/// the first worker stops, or only now registers its lapsed claim, and a late
/// recovery of the same lost command does not end it.
#[rstest::rstest]
#[case::the_first_worker_stops(false)]
#[case::the_first_worker_starts_late(true)]
#[tokio::test]
async fn a_taken_over_claim_outlives_its_first_worker_and_a_late_recovery(
	#[future] database: DatabaseFixture,
	#[case] late: bool,
) {
	let db = database.await;
	let rig = Rig::new(&db, None).await;
	let (_, layer) = running_layer(&rig).await;
	let id = save_copy(&rig, layer, &archive(b"takeover"), true).await;
	request(&rig, layer, id).await;
	let expire_in = async |rig: &Rig, seconds: i32| {
		sqlx::query(
			"UPDATE execution_task_layer_commands SET claim_expires_at = clock_timestamp() + make_interval(secs => $1) WHERE checkpoint_id = $2",
		)
		.bind(f64::from(seconds))
		.bind(id)
		.execute(rig.store.pool.fixture_driver())
		.await
		.unwrap();
	};
	let old = claim_due(&rig, FAST).await.expect("the command is due");
	let old_heartbeat = (!late).then(|| claim::Heartbeat::start(&old));
	expire_in(&rig, -1).await;
	let new = claim_due(&rig, FAST)
		.await
		.expect("the lapsed claim is due");
	let new_heartbeat = claim::Heartbeat::start(&new);
	drop(old_heartbeat);
	let late_heartbeat = late.then(|| claim::Heartbeat::start(&old));

	// The second of two maintenance passes that both saw the command gone.
	let now = lifecycle::clock(Utc::now());
	rig.step(
		layer,
		Event::MaterializationRequeued { checkpoint: id },
		now,
	)
	.await;
	assert_eq!(claim_of(&rig, id).await.unwrap().0, Some(new.token));

	expire_in(&rig, 5).await;
	test_root(async |outside| claim::renew(outside, &rig.store, FAST).await)
		.await
		.unwrap();
	let (token, expires) = claim_of(&rig, id).await.unwrap();
	assert_eq!(token, Some(new.token));
	assert!(
		expires.unwrap() > Utc::now() + chrono::Duration::seconds(15),
		"the heartbeat still extends the live claim"
	);
	assert!(!new_heartbeat.lost().load(Ordering::Acquire));
	if let Some(late) = late_heartbeat {
		assert!(
			late.lost().load(Ordering::Acquire),
			"the lapsed claim is told that it is lost"
		);
	}
}

/// Neither a full disk nor a database that refuses a connection says anything
/// about the archive, so neither spends its attempts.
#[rstest::rstest]
#[case::disk(crate::Error::Io(std::io::ErrorKind::StorageFull.into()), true)]
#[case::pool(crate::Error::Database(sqlx::Error::PoolTimedOut), false)]
fn a_shortage_is_never_an_archive_failure(#[case] error: crate::Error, #[case] blocked: bool) {
	let failure = Failure::classify(error, MaterializationErrorKind::Archive);
	assert_eq!(
		matches!(failure, Failure::Blocked(_)),
		blocked,
		"{failure:?}"
	);
	assert_eq!(matches!(failure, Failure::Busy(_)), !blocked, "{failure:?}");
}

/// A stored archive that stops delivering spends an attempt, so a store that
/// never delivers it ends the tree instead of keeping its consumers waiting. A
/// Runner that takes its resources back spends none.
#[rstest::rstest]
#[case::stored_archive(crate::Error::Io(std::io::ErrorKind::TimedOut.into()), true)]
#[case::runner_release(crate::Error::Unavailable("the Runner went away".into()), false)]
fn a_stalled_stored_archive_spends_an_attempt(#[case] error: crate::Error, #[case] counted: bool) {
	let failure = Failure::classify(error, MaterializationErrorKind::Archive);
	assert_eq!(
		matches!(
			failure,
			Failure::Failed(MaterializationErrorKind::Transient, _)
		),
		counted,
		"{failure:?}"
	);
	assert_eq!(matches!(failure, Failure::Busy(_)), !counted, "{failure:?}");
}

/// Where a gated read waits.
#[derive(Default)]
struct Gate {
	entered: Notify,
	release: Notify,
}

impl Gate {
	async fn pass(&self) {
		self.entered.notify_one();
		self.release.notified().await;
	}
}

/// A blob store whose reads of one digest wait at the gate.
struct GatedArchive {
	inner: Arc<dyn BlobStore>,
	gated: Digest,
	gate: Arc<Gate>,
}

#[async_trait::async_trait]
impl BlobStore for GatedArchive {
	async fn put_if_absent(
		&self,
		tenant: &str,
		digest: Digest,
		size: u64,
		input: aidash_application::ports::blob_store::BlobReader,
	) -> aidash_application::Result<aidash_application::ports::blob_store::PutResult> {
		self.inner.put_if_absent(tenant, digest, size, input).await
	}
	async fn get(
		&self,
		tenant: &str,
		digest: Digest,
		range: Option<std::ops::Range<u64>>,
	) -> aidash_application::Result<Option<aidash_application::ports::blob_store::BlobReader>> {
		if digest == self.gated {
			self.gate.pass().await;
		}
		self.inner.get(tenant, digest, range).await
	}
	async fn exists(&self, tenant: &str, digest: Digest) -> aidash_application::Result<bool> {
		self.inner.exists(tenant, digest).await
	}
	async fn delete(&self, tenant: &str, digest: Digest) -> aidash_application::Result<()> {
		self.inner.delete(tenant, digest).await
	}
	async fn delete_tenant(&self, tenant: &str) -> aidash_application::Result<()> {
		self.inner.delete_tenant(tenant).await
	}
	async fn put_if_absent_at(
		&self,
		io: aidash_application::ports::blob_store::OutsideIo<'_>,
		tenant: &str,
		digest: Digest,
		size: u64,
		generation: aidash_application::ports::blob_store::StorageGeneration,
		input: aidash_application::ports::blob_store::BlobReader,
	) -> aidash_application::Result<aidash_application::ports::blob_store::PutResult> {
		self.inner
			.put_if_absent_at(io, tenant, digest, size, generation, input)
			.await
	}
	async fn get_at(
		&self,
		io: aidash_application::ports::blob_store::OutsideIo<'_>,
		tenant: &str,
		digest: Digest,
		generation: aidash_application::ports::blob_store::StorageGeneration,
		range: Option<std::ops::Range<u64>>,
	) -> aidash_application::Result<Option<aidash_application::ports::blob_store::BlobReader>> {
		if digest == self.gated {
			self.gate.pass().await;
		}
		self.inner
			.get_at(io, tenant, digest, generation, range)
			.await
	}
	async fn exists_at(
		&self,
		io: aidash_application::ports::blob_store::OutsideIo<'_>,
		tenant: &str,
		digest: Digest,
		generation: aidash_application::ports::blob_store::StorageGeneration,
	) -> aidash_application::Result<bool> {
		self.inner.exists_at(io, tenant, digest, generation).await
	}
	async fn delete_at(
		&self,
		io: aidash_application::ports::blob_store::OutsideIo<'_>,
		tenant: &str,
		digest: Digest,
		generation: aidash_application::ports::blob_store::StorageGeneration,
	) -> aidash_application::Result<()> {
		self.inner.delete_at(io, tenant, digest, generation).await
	}
	async fn stage_stream_at(
		&self,
		io: aidash_application::ports::blob_store::OutsideIo<'_>,
		tenant: &str,
		input: aidash_application::ports::blob_store::BlobReader,
	) -> aidash_application::Result<aidash_application::ports::blob_store::StagedBlob> {
		self.inner.stage_stream_at(io, tenant, input).await
	}
	async fn publish_staged_at(
		&self,
		io: aidash_application::ports::blob_store::OutsideIo<'_>,
		staged: aidash_application::ports::blob_store::StagedBlob,
		generation: aidash_application::ports::blob_store::StorageGeneration,
	) -> aidash_application::Result<aidash_application::ports::blob_store::PutResult> {
		self.inner.publish_staged_at(io, staged, generation).await
	}
	async fn abort_staged_at(
		&self,
		io: aidash_application::ports::blob_store::OutsideIo<'_>,
		staged: aidash_application::ports::blob_store::StagedBlob,
	) -> aidash_application::Result<()> {
		self.inner.abort_staged_at(io, staged).await
	}
}

async fn claim_of(rig: &Rig, id: Uuid) -> Option<(Option<Uuid>, Option<DateTime<Utc>>)> {
	materialize_commands(rig)
		.await
		.into_iter()
		.find(|row| row.checkpoint_id == Some(id))
		.map(|row| (row.claim_token, row.claim_expires_at))
}

/// Regression 6: a derivation that outlasts several leases keeps its claim
/// through the heartbeat and no other worker takes it, while the Layer
/// outbox runs, another tree publishes, the Layer releases and the Space
/// lock stays free; afterwards the held tree publishes too.
#[rstest::rstest]
#[tokio::test]
async fn a_long_materialization_keeps_its_claim_without_holding_the_layer(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let mut rig = Rig::new(&db, None).await;
	let (_, layer, placed) = placed_layer(&rig).await;
	let slow = archive(b"slow");
	let held = save_copy(&rig, layer, &slow, true).await;
	let other = save_copy(&rig, layer, &archive(b"other"), true).await;
	request(&rig, layer, held).await;
	drop_lifecycle_commands(&rig).await;
	let gate = Arc::new(Gate::default());
	let inner = rig.store.capabilities.blob_store().await.unwrap();
	rig.store.capabilities =
		rig.store
			.capabilities
			.clone()
			.with_blob_store(Arc::new(GatedArchive {
				inner,
				gated: sha(&slow),
				gate: gate.clone(),
			}));
	let lease = Duration::from_millis(600);
	let timing = Timing {
		lease,
		heartbeat: Duration::from_millis(100),
		..FAST
	};

	let (stop, stopping) = watch::channel(false);
	let heartbeat = {
		let store = rig.store.clone();
		let stopping = stopping.clone();
		tokio::spawn(async move {
			test_root(async |outside| heartbeat_with(outside, &store, stopping, timing).await).await
		})
	};
	let worker = {
		let store = rig.store.clone();
		let stopping = stopping.clone();
		tokio::spawn(async move {
			test_root(async |outside| once(outside, &store, timing, &stopping).await).await
		})
	};
	timeout(PROMPT, gate.entered.notified())
		.await
		.expect("the worker reads the archive");
	let (token, _) = claim_of(&rig, held).await.expect("the command is queued");
	let token = token.expect("the worker holds the claim");

	// Past twice the lease the claim is still the worker's and still live.
	tokio::time::sleep(lease * 2).await;
	let (now_token, expires) = claim_of(&rig, held).await.expect("the command is queued");
	assert_eq!(now_token, Some(token));
	assert!(
		expires.unwrap() > Utc::now(),
		"the heartbeat renewed the claim"
	);
	assert!(
		claim_due(&rig, timing).await.is_none(),
		"no other worker can take a renewed claim"
	);
	assert!(matches!(tree(&rig, held).await, read::TreeStatus::Pending));

	// The Layer outbox runs without waiting and leaves the command alone.
	timeout(
		PROMPT,
		test_root(async |outside| outbox::run(outside, &rig.store).await),
	)
	.await
	.expect("the Layer outbox is not blocked")
	.unwrap();
	timeout(
		PROMPT,
		test_root(async |outside| outbox::run_layer_now(outside, &rig.store, layer).await),
	)
	.await
	.expect("the Layer's own commands are not blocked")
	.unwrap();
	assert_eq!(claim_of(&rig, held).await.unwrap().0, Some(token));

	// Another tree of the same Space publishes meanwhile.
	request(&rig, layer, other).await;
	let (_other_stop, other_stopping) = watch::channel(false);
	assert!(
		timeout(
			PROMPT,
			test_root(async |outside| once(outside, &rig.store, timing, &other_stopping).await)
		)
		.await
		.expect("another tree is not blocked")
		.unwrap()
	);
	ready(&rig, other).await;

	// The Layer releases meanwhile, and the Space lock is free.
	timeout(PROMPT, release_layer(&rig, layer, &placed))
		.await
		.expect("the Layer's release is not blocked");
	timeout(PROMPT, async {
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
		locks::space(&mut *tx, "acme", rig.space).await.unwrap();
		tx.commit().await.unwrap();
	})
	.await
	.expect("the Space lock is free");
	assert!(matches!(tree(&rig, held).await, read::TreeStatus::Pending));

	gate.release.notify_one();
	assert!(
		timeout(PROMPT, worker).await.unwrap().unwrap().unwrap(),
		"the worker ran the command"
	);
	stop.send(true).unwrap();
	timeout(PROMPT, heartbeat).await.unwrap().unwrap().unwrap();
	ready(&rig, held).await;
	assert!(materialize_commands(&rig).await.is_empty());
}

/// A full Tenant pauses the tree as `QuotaBlocked` without counting a
/// failure; maintenance asks again after `quota_retry`, and it publishes
/// once the storage allows.
#[rstest::rstest]
#[tokio::test]
async fn a_full_tenant_pauses_the_tree_until_maintenance_asks_again(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = Rig::new(&db, None).await;
	let (_, layer) = running_layer(&rig).await;
	let id = save_copy(&rig, layer, &archive(b"quota"), true).await;
	request(&rig, layer, id).await;
	set_retained_limit(&rig, Some(1)).await;

	drain(&rig).await;

	match tree(&rig, id).await {
		read::TreeStatus::QuotaBlocked => {}
		other => panic!("expected a quota pause, got {other:?}"),
	}
	let paused = checkpoint(&rig, layer, id).await;
	assert_eq!(
		paused.materialization_error_kind.as_deref(),
		Some(MaterializationErrorKind::Quota.as_str())
	);
	assert_eq!(paused.materialization_attempts, 0);
	assert!(materialize_commands(&rig).await.is_empty());
	// A paused tree's half-built versions are not pending; collect them.
	crate::database::test_root(async |outside| {
		maintain(
			outside,
			&rig.store,
			Timing {
				quota_retry: Duration::from_secs(3600),
				..FAST
			},
		)
		.await
	})
	.await
	.unwrap();
	assert!(
		matches!(tree(&rig, id).await, read::TreeStatus::QuotaBlocked),
		"maintenance waits for quota_retry"
	);
	assert!(
		versions(&rig)
			.await
			.iter()
			.all(|row| row.constructing_for.is_none())
	);

	set_retained_limit(&rig, None).await;
	crate::database::test_root(async |outside| maintain(outside, &rig.store, FAST).await)
		.await
		.unwrap();
	assert!(matches!(tree(&rig, id).await, read::TreeStatus::Pending));
	assert_eq!(materialize_commands(&rig).await.len(), 1);

	drain(&rig).await;

	ready(&rig, id).await;
	assert_eq!(
		checkpoint(&rig, layer, id).await.materialization_attempts,
		0
	);
}

/// The collector keeps a published tree's outputs, its capture inputs and
/// the patch version its provenance names, the ancestor and patch version a
/// streaming snapshot pinned, and a version a pending tree is constructing;
/// it removes a construction whose tree stopped.
#[rstest::rstest]
#[tokio::test]
async fn collection_keeps_what_trees_name_and_drops_abandoned_construction(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = Rig::new(&db, None).await;
	let (_, layer) = running_layer(&rig).await;
	let published_id = save_copy(&rig, layer, &archive(b"kept"), true).await;
	request(&rig, layer, published_id).await;
	drain(&rig).await;
	let published = ready(&rig, published_id).await;

	let pending = save_copy(&rig, layer, &archive(b"pending"), true).await;
	request(&rig, layer, pending).await;
	let patch = loose_version(&rig, &[("patch.diff", b"patch")]).await;
	sqlx::query(
		"UPDATE execution_layer_checkpoints SET input_patch_provenance = jsonb_build_object('patch_version_id', $1::text) WHERE id = $2",
	)
	.bind(patch.id.to_string())
	.bind(published_id)
	.execute(rig.store.pool.fixture_driver())
	.await
	.unwrap();
	let constructing = loose_version(&rig, &[("in-progress", b"in progress")]).await;
	sqlx::query("UPDATE execution_space_base_versions SET constructing_for = $1 WHERE id = $2")
		.bind(pending)
		.bind(constructing.id)
		.execute(rig.store.pool.fixture_driver())
		.await
		.unwrap();
	let unreferenced = loose_version(&rig, &[("stray", b"stray")]).await;
	// A snapshot still streaming pins the ancestor and patch version its
	// provenance will name.
	let ancestor = loose_version(&rig, &[("ancestor", b"ancestor")]).await;
	let streaming_patch = loose_version(&rig, &[("streaming.diff", b"streaming")]).await;
	sqlx::query(
		"INSERT INTO execution_layer_captures (id, tenant, scratch_space_id, layer_id, stint_id, pod_id, pod_generation, task_generation, kind, space_ancestor_id, patch_version_id, captured_at) VALUES (gen_random_uuid(), 'acme', $1, $2, $2, gen_random_uuid(), 1, 1, 'inputs', $3, $4, now())",
	)
	.bind(rig.space)
	.bind(layer)
	.bind(ancestor.id)
	.bind(streaming_patch.id)
	.execute(rig.store.pool.fixture_driver())
	.await
	.unwrap();

	collect(&rig).await;

	for kept in [
		published.upper_manifest.id,
		published.effective_work.id,
		published.inherited_layout.id,
		patch.id,
		constructing.id,
		ancestor.id,
		streaming_patch.id,
	] {
		assert!(version_exists(&rig, kept).await, "{kept} is kept");
	}
	assert!(!version_exists(&rig, unreferenced.id).await);

	// The pending tree fails for good: its construction is abandoned and
	// maintenance collects it.
	let now = lifecycle::clock(Utc::now());
	rig.step(
		layer,
		Event::MaterializationFailed {
			checkpoint: pending,
			kind: MaterializationErrorKind::Format,
			detail: "test".into(),
		},
		now,
	)
	.await;
	crate::database::test_root(async |outside| maintain(outside, &rig.store, FAST).await)
		.await
		.unwrap();
	assert!(!version_exists(&rig, constructing.id).await);
	assert!(version_exists(&rig, published.effective_work.id).await);
	assert!(version_exists(&rig, patch.id).await);
}

/// A capacity wait pinned to a checkpoint makes progress while the copy is
/// captured or its tree is pending, and stops once the tree settles.
#[rstest::rstest]
#[tokio::test]
async fn a_checkpoint_wait_progresses_only_while_its_tree_is_pending(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = Rig::new(&db, None).await;
	let (task, layer) = running_layer(&rig).await;
	let id = save_copy(&rig, layer, &archive(b"wait"), true).await;
	let waiter = rig.task().await;
	let progressing = async |rig: &Rig| {
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
		let progressing = waits::checkpoint_progressing(&mut tx, waiter)
			.await
			.unwrap();
		tx.commit().await.unwrap();
		progressing
	};
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	waits::record_checkpoint(&mut tx, "acme", waiter, Some(id))
		.await
		.unwrap();
	tx.commit().await.unwrap();
	assert!(!progressing(&rig).await, "a saved tree nobody asked for");

	request(&rig, layer, id).await;
	assert!(progressing(&rig).await, "the tree is pending");
	// The waiter's Run backs off before it tries its placement again.
	let run = rig.leased(waiter).await.run;
	sqlx::query(
		"WITH released AS (DELETE FROM run_leases WHERE run_id = $1)
		 UPDATE task_executions SET lease_owner = NULL,
		 pending = pending || jsonb_build_object('recovery', jsonb_build_object('retry',
		 jsonb_build_object('count', 0, 'at', clock_timestamp() + interval '30 seconds')))
		 WHERE id = $1",
	)
	.bind(run)
	.execute(rig.store.pool.fixture_driver())
	.await
	.unwrap();

	let due = async |rig: &Rig| {
		sqlx::query_scalar::<_, bool>(
			"SELECT (pending #>> '{recovery,retry,at}')::timestamptz <= clock_timestamp() FROM task_executions WHERE id = $1",
		)
		.bind(run)
		.fetch_one(rig.store.pool.fixture_driver())
		.await
		.unwrap()
	};

	// An attempt that finishes after another worker took its claim over says
	// nothing to the waiter: the successor's tree is still pending.
	let (old, built) = mid_flight(&rig, FAST).await;
	sqlx::query(
		"UPDATE execution_task_layer_commands SET claim_expires_at = clock_timestamp() - interval '1 second' WHERE checkpoint_id = $1",
	)
	.bind(id)
	.execute(rig.store.pool.fixture_driver())
	.await
	.unwrap();
	let new = claim_due(&rig, FAST)
		.await
		.expect("the lapsed claim is due");
	test_root(async |outside| conclude(outside, &rig.store, &old, Ok(built), FAST).await)
		.await
		.unwrap();
	assert!(progressing(&rig).await, "the successor still builds it");
	assert!(!due(&rig).await, "the waiter keeps its backoff");
	assert_eq!(claim_of(&rig, id).await.unwrap().0, Some(new.token));
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	claim::release(&mut *tx, &new, Duration::ZERO)
		.await
		.unwrap();
	tx.commit().await.unwrap();

	drain(&rig).await;
	assert!(!progressing(&rig).await, "the tree is ready");
	assert!(due(&rig).await, "the ready tree ends the waiter's backoff");
	assert_ne!(task, waiter);
}

/// A snapshot's input pin holds the Space ancestor and patch version its
/// capture provenance will name, so a rebase while it streams cannot collect
/// them; a pin from a read the Layer has since moved past is refused.
#[rstest::rstest]
#[tokio::test]
async fn a_snapshot_pins_the_ancestor_and_patch_its_provenance_names(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = Rig::new(&db, None).await;
	let (_, layer, placed) = placed_layer(&rig).await;
	let ancestor = loose_version(&rig, &[("ancestor", b"ancestor")]).await;
	let patch = loose_version(&rig, &[("patch.diff", b"patch")]).await;
	sqlx::query(
		"UPDATE execution_task_layers SET space_ancestor_id = $1, patch_version_id = $2 WHERE id = $3",
	)
	.bind(ancestor.id)
	.bind(patch.id)
	.bind(layer)
	.execute(rig.store.pool.fixture_driver())
	.await
	.unwrap();
	let seen = rig.rows(layer).await.layer;
	let capture = lifecycle::Capture::of(&seen, placed.fence.task_generation);

	test_root(async |outside| {
		preservation::pin_inputs(outside, &rig.store, &seen, placed.fence).await
	})
	.await
	.unwrap();

	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	let pins = crate::apps::execution::models::task_pods::LayerCapture::objects()
		.filter(crate::apps::execution::models::task_pods::LayerCapture::field_layer_id().eq(layer))
		.all_with_executor(&mut *tx)
		.await
		.unwrap();
	tx.commit().await.unwrap();
	let pin = pins
		.iter()
		.find(|row| row.kind == "inputs")
		.expect("the inputs are pinned");
	assert_eq!(pin.base_version_id, Some(seen.base_version_id));
	assert_eq!(pin.space_ancestor_id, Some(ancestor.id));
	assert_eq!(pin.patch_version_id, Some(patch.id));

	// A rebase moves the Layer off both while the snapshot streams.
	sqlx::query(
		"UPDATE execution_task_layers SET space_ancestor_id = NULL, patch_version_id = NULL WHERE id = $1",
	)
	.bind(layer)
	.execute(rig.store.pool.fixture_driver())
	.await
	.unwrap();
	collect(&rig).await;
	assert!(version_exists(&rig, ancestor.id).await);
	assert!(version_exists(&rig, patch.id).await);

	// The stale read no longer names what the Layer does.
	let refused = test_root(async |outside| {
		preservation::pin_inputs(outside, &rig.store, &seen, placed.fence).await
	})
	.await
	.expect_err("a moved Layer is not pinned from a stale read");
	assert!(matches!(refused, crate::Error::Conflict(_)), "{refused:?}");

	// The finished copy is recorded against the versions it was taken from,
	// not the ones the Layer moved to.
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	let rows = lifecycle::load(&mut tx, layer).await.unwrap().unwrap();
	preservation::captured(
		&mut tx,
		&rows,
		CheckpointKey::Copy(Uuid::new_v4()),
		&sha(b"copy").to_string(),
		&capture,
	)
	.await
	.unwrap();
	let verified = crate::apps::execution::models::task_pods::LayerCapture::objects()
		.filter(crate::apps::execution::models::task_pods::LayerCapture::field_layer_id().eq(layer))
		.all_with_executor(&mut *tx)
		.await
		.unwrap()
		.into_iter()
		.find(|row| row.kind == "verified")
		.expect("the copy is recorded");
	tx.commit().await.unwrap();
	assert_eq!(verified.space_ancestor_id, Some(ancestor.id));
	assert_eq!(verified.patch_version_id, Some(patch.id));
}

mod consumers;
mod inheritance;
mod resume;
