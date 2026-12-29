//! A Task whose Layer lost its volume goes on with the files it had (#2713):
//! after a Stow, as the successor that took the Stowed Layer over, and after the
//! volume vanished. Its new volume holds what the saved copy recorded before the
//! first command runs, and what it ends with is what it would have ended with on
//! one volume (ADR 0210, ADR 0217, ADR 0255 §2c).
use super::super::super::{
	PlacementWait, boot_patch::BootPatch, fold::Files, hand_over, retire_provisioning, stint,
	tests::patched, view,
};
use super::{
	consumers::{
		advance, assert_clean, child_result, complete_unfolded, current_files, eligible,
		every_kind, files, finished_child, folded, home, seed, seeded, start_stint, stowed,
		stowed_read, stowed_ready, visible, with_runner,
	},
	inheritance::{counted, give_patch, home_only, place, roomy, stopped, stow},
	*,
};
use aidash_domain::{
	agent_result::PodNotice,
	scratch::{fold::FoldResult, lifecycle::CheckpointState},
};
use std::collections::BTreeSet;

/// Place `task`, first building the tree its Layer starts from when nobody did.
async fn placed_again(rig: &Rig, task: Uuid) -> TaskPlacement {
	let settings = roomy(rig);
	if let Ok(placed) = place(&rig.store, rig, task, &settings).await.unwrap() {
		return placed;
	}
	drain(rig).await;
	place(&rig.store, rig, task, &settings)
		.await
		.unwrap()
		.expect("the tree of the saved copy is ready")
}

/// The work files `placed` shows before its Pod writes the patch: those of its
/// base in whose place, or above which, the inherited layout has nothing else.
async fn lowers(rig: &Rig, placed: &TaskPlacement) -> Files {
	let mut files = fold::load_base(
		&rig.store,
		"acme",
		&placed.base_manifest,
		placed.manifest_bytes,
	)
	.await
	.unwrap();
	let Some(inherited) = &placed.inherited else {
		return files;
	};
	let layout = layout_of(rig, inherited.id).await;
	let kind = |path: &str| {
		let member = layout.get(&format!("work/{path}"))?;
		member["kind"].as_str()
	};
	files.retain(|path, _| {
		matches!(kind(path), None | Some("file" | "deleted"))
			&& !path
				.match_indices('/')
				.any(|(end, _)| matches!(kind(&path[..end]), Some("symlink" | "fifo")))
	});
	files
}

/// The work files the first command finds on the volume of `placed`.
async fn mounted(rig: &Rig, placed: &TaskPlacement) -> Files {
	let mut files = lowers(rig, placed).await;
	for (path, content) in patched(&rig.store, placed).await {
		match content {
			Some(content) => files.insert(path, sha(&content)),
			None => files.remove(&path),
		};
	}
	files
}

/// The archive of the volume of `placed` once its Pod wrote the patch: the files,
/// the folders above them, and a whiteout for each file the lowers still show.
async fn volume_of(rig: &Rig, placed: &TaskPlacement) -> Vec<u8> {
	let shown = lowers(rig, placed).await;
	let mut folders = BTreeSet::new();
	let mut written = Vec::new();
	for (path, content) in patched(&rig.store, placed).await {
		if content.is_none() && !shown.contains_key(&path) {
			continue;
		}
		let path = format!("work/{path}");
		folders.extend(
			path.match_indices('/')
				.map(|(end, _)| path[..=end].to_owned()),
		);
		written.push((path, content));
	}
	let mut out = Vec::new();
	for folder in folders {
		member(&mut out, &folder, b'5', b"", "");
	}
	for (path, content) in written {
		match content {
			Some(content) => member(&mut out, &path, b'0', &content, ""),
			None => member(&mut out, &path, b'3', b"", ""),
		}
	}
	finish(out)
}

/// The Pod of `placed` got ready.
async fn start(rig: &Rig, placed: &TaskPlacement) {
	let now = lifecycle::clock(Utc::now());
	rig.step(
		placed.layer_id,
		observed(placed, started("claim-1"), now),
		now,
	)
	.await;
}

/// The Runner made the volume of `placed`, whose Pod did not get ready yet.
async fn acknowledge(rig: &Rig, placed: &TaskPlacement) {
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	let recorded = lifecycle::record_ensured_with_claim(
		&mut tx,
		placed.layer_id,
		placed.fence.pod_generation,
		Some(placed.fence.task_generation),
		Some("claim-1"),
		Utc::now(),
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	assert!(recorded, "the volume is known");
}

/// The placement `placed` of `task` is given up before it got a volume.
async fn give_up(rig: &Rig, task: Uuid, placed: &TaskPlacement) {
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	retire_provisioning(&mut *tx, rig.space, task)
		.await
		.unwrap();
	tx.commit().await.unwrap();
	let (layer, now) = (placed.layer_id, lifecycle::clock(Utc::now()));
	rig.step(layer, stopped(placed, now), now).await;
	let gone = volume_gone(rig, layer, None).await;
	assert_eq!(gone.step.slot.layer.state, LayerState::Stowed);
}

/// The volume of the running `placed` vanished. The Runner still finds `copy`,
/// when the Layer has one, and the Pod ends.
async fn vanish(rig: &Rig, placed: &TaskPlacement, copy: Option<Uuid>) {
	let (layer, now) = (placed.layer_id, lifecycle::clock(Utc::now()));
	volume_gone(rig, layer, Some("claim-1")).await;
	if let Some(copy) = copy {
		let checkpoint = CheckpointKey::Copy(copy);
		let present = true;
		rig.step(
			layer,
			Event::CopyChecked {
				checkpoint,
				present,
			},
			now,
		)
		.await;
	}
	let ended = rig.step(layer, stopped(placed, now), now).await;
	assert_eq!(ended.step.slot.layer.state, LayerState::Stowed);
}

async fn volume_gone(rig: &Rig, layer: Uuid, claim: Option<&str>) -> lifecycle::Applied {
	let generation = rig.slot(layer).await.layer.task_generation;
	let claim_uid = claim.map(str::to_owned);
	let kind = ObservationKind::VolumeGone { claim_uid };
	let now = lifecycle::clock(Utc::now());
	rig.step(layer, layer_report(layer, generation, kind), now)
		.await
}

async fn boot_patch(rig: &Rig, layer: Uuid) -> BootPatch {
	BootPatch::of(&rig.rows(layer).await.layer)
		.unwrap()
		.expect("the Layer has a patch")
}

/// An executable file.
fn script(out: &mut Vec<u8>, path: &str, data: &[u8]) {
	let header = out.len();
	member(out, path, b'0', data, "");
	let header = &mut out[header..header + 512];
	header[100..108].copy_from_slice(b"0000755\0");
	header[148..156].fill(b' ');
	let sum: u32 = header.iter().map(|byte| u32::from(*byte)).sum();
	header[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
}

/// A volume whose Task put a folder in the place of a file of [`seeded`] and a
/// link in the place of a folder, and made a file.
fn rearranged(rig: &Rig) -> Vec<u8> {
	let dir = format!("work/{}", home(rig));
	let mut out = Vec::new();
	pax(&mut out, &[("AIDASH.xattr.trusted.overlay.opaque", "eQ==")]);
	member(&mut out, &format!("{dir}/kept.txt/"), b'5', b"", "");
	member(&mut out, &format!("{dir}/kept.txt/in.txt"), b'0', b"in", "");
	member(&mut out, &format!("{dir}/fresh"), b'2', b"", "elsewhere");
	member(&mut out, &format!("{dir}/new.txt"), b'0', b"new", "");
	finish(out)
}

/// A Layer placed again after a Stow gets all its copy recorded: the Task's own
/// work files as the patch its Pod writes, and in the layout under the volume
/// everything else, with what the Pod needs to write those files as they were:
/// their modes, their links and what was deleted. Placement waits for the
/// copy's tree.
#[rstest::rstest]
#[tokio::test]
async fn a_stowed_layer_gets_everything_its_copy_recorded(#[future] database: DatabaseFixture) {
	let db = database.await;
	let rig = Rig::new(&db, None).await;
	let dir = home(&rig);
	let run = b"#!/bin/sh\n";
	let mut bytes = Vec::new();
	script(&mut bytes, &format!("work/{dir}/run.sh"), run);
	bytes.extend(every_kind(&rig));
	let (task, layer, saved) = stowed(&rig, &bytes, true).await;
	let (store, blobs) = counted(&rig).await;
	let settings = roomy(&rig);

	let waiting = place(&store, &rig, task, &settings).await.unwrap();
	assert!(
		matches!(waiting, Err(PlacementWait::Checkpoint(Some(copy))) if copy == saved),
		"{waiting:?}"
	);
	drain(&rig).await;
	let placed = place(&store, &rig, task, &settings).await.unwrap().unwrap();

	assert_clean(&rig, &blobs, &bytes).await;
	assert_eq!(placed.layer_id, layer);
	let mut expected = visible(&rig);
	expected.insert(format!("{dir}/run.sh"), sha(run));
	assert_eq!(mounted(&rig, &placed).await, expected);
	let own = BTreeMap::from([
		(format!("{dir}/a.txt"), Some(b"alpha".to_vec())),
		(format!("{dir}/fresh/new.txt"), Some(b"new".to_vec())),
		(format!("{dir}/fresh/old.txt"), None),
		(format!("{dir}/gone"), None),
		(format!("{dir}/link"), Some(b"alpha".to_vec())),
		(format!("{dir}/run.sh"), Some(run.to_vec())),
		("outside.txt".to_owned(), Some(b"outside".to_vec())),
	]);
	assert_eq!(
		patched(&rig.store, &placed).await,
		own,
		"a file the Task left alone stays the base's"
	);
	let inherited = placed.inherited.as_ref().unwrap();
	assert_eq!(
		inherited.digest,
		ready(&rig, saved).await.inherited_layout.digest
	);
	let layout = layout_of(&rig, inherited.id).await;
	assert_eq!(layout[&format!("work/{dir}/run.sh")]["mode"], 0o755);
	assert_eq!(
		layout[&format!("work/{dir}/link")]["hardlink"],
		format!("work/{dir}/a.txt")
	);
	assert_eq!(layout[&format!("work/{dir}/gone")]["kind"], "deleted");
	assert_eq!(layout["etc/app.conf"]["digest"], sha(b"conf").to_string());
	assert_eq!(layout["etc/removed"]["kind"], "deleted");

	let patch = boot_patch(&rig, layer).await;
	assert_eq!(placed.patch.as_ref(), Some(&patch.patch));
	assert_eq!((patch.installed, patch.resumes), (false, Some(saved)));
	start(&rig, &placed).await;
	assert!(boot_patch(&rig, layer).await.installed);
}

/// A Layer whose copy can never be read is not placed. Its Task would go on
/// without its files, and its Fold would publish that.
#[rstest::rstest]
#[tokio::test]
async fn a_stowed_layer_whose_copy_cannot_be_read_is_not_placed(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = Rig::new(&db, None).await;
	let (task, layer, placed) = placed_layer(&rig).await;
	// A copy without capture inputs cannot be derived.
	let copy = stow(&rig, layer, &placed, &archive(b"legacy"), false).await;
	request(&rig, layer, copy).await;
	drain(&rig).await;
	assert!(matches!(
		tree(&rig, copy).await,
		read::TreeStatus::Failed(_)
	));

	match place(&rig.store, &rig, task, &roomy(&rig)).await {
		Err(crate::Error::Conflict(message)) => {
			assert!(message.contains("CHECKPOINT_TREE_FAILED"), "{message}");
			assert!(message.contains(&copy.to_string()), "{message}");
		}
		Err(other) => panic!("expected an explicit failure, got {other:?}"),
		Ok(_) => panic!("expected an explicit failure, but the Task was placed or waits"),
	}
	assert_eq!(rig.slot(layer).await.layer.state, LayerState::Stowed);
	assert_eq!(
		checkpoint(&rig, layer, copy).await.state,
		CheckpointState::Saved.as_str()
	);
}

/// However often a Task is Stowed, and whether or not a Pod ran in between, it
/// finds the same files, reads show the same ones, and its Fold publishes what
/// that of a Task that kept its volume does.
#[rstest::rstest]
#[case::never(0, true)]
#[case::once(1, true)]
#[case::twice(2, true)]
#[case::once_and_no_pod_ran_since(1, false)]
#[case::twice_and_no_pod_ran_since(2, false)]
#[tokio::test]
async fn a_stowed_task_ends_as_one_that_kept_its_volume(
	#[future] database: DatabaseFixture,
	#[case] stows: usize,
	#[case] pod_runs: bool,
) {
	let db = database.await;
	let rig = Rig::new(&db, None).await;
	let dir = home(&rig);
	let shown = files([
		(format!("{dir}/gone"), b"gone"),
		(format!("{dir}/kept.txt/in.txt"), b"in"),
		(format!("{dir}/new.txt"), b"new"),
	]);
	seed(&rig).await;
	let (task, layer, mut placed) = placed_layer(&rig).await;
	let mut volume = rearranged(&rig);
	for _ in 0..stows {
		let copy = stow(&rig, layer, &placed, &volume, true).await;
		request(&rig, layer, copy).await;
		drain(&rig).await;
		assert_eq!(stowed_read(&rig.store, &rig, task).await.0, shown);
		placed = placed_again(&rig, task).await;
		assert_eq!(mounted(&rig, &placed).await, shown);
		volume = if pod_runs {
			start(&rig, &placed).await;
			volume_of(&rig, &placed).await
		} else {
			acknowledge(&rig, &placed).await;
			home_only()
		};
	}

	let message = complete_unfolded(&rig, task).await;
	upload_copy(&rig, layer, message, &volume, true).await;
	drain(&rig).await;

	assert_eq!(
		folded(&rig, task, message).await,
		Some(FoldResult::Conflict(format!(
			"{dir}/fresh (unsupported_file_type)"
		)))
	);
	let mut published = shown.clone();
	published.insert(format!("{dir}/fresh/old.txt"), sha(b"old"));
	assert_eq!(current_files(&rig).await, published);
	let row = rig.rows(layer).await.layer;
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	let tree = view::saved_tree(&mut tx, &row).await.unwrap().unwrap();
	tx.commit().await.unwrap();
	let paths = seeded(&rig).keys().chain(shown.keys()).cloned().collect();
	assert_eq!(
		tree.digests(&rig.store, &paths).await.unwrap(),
		Some(shown),
		"the ended Task's files are its own, not the published ones"
	);
}

/// What a child and another Task publish while a Task is Stowed reaches it with
/// its next Stint, over its own files. It does so too when an earlier placement
/// was given up before the Task got a Pod.
#[rstest::rstest]
#[case::stowed(false)]
#[case::stowed_again_before_a_pod_ran(true)]
#[tokio::test]
async fn what_arrives_while_a_task_is_stowed_joins_its_files(
	#[future] database: DatabaseFixture,
	#[case] given_up: bool,
) {
	let db = database.await;
	let rig = Rig::new(&db, None).await;
	let (task, _, _) = stowed_ready(&rig, &every_kind(&rig)).await;
	if given_up {
		let placed = placed_again(&rig, task).await;
		give_up(&rig, task, &placed).await;
	}
	finished_child(&rig, task, "shared/child.txt", b"child").await;
	let mut next = seeded(&rig);
	next.insert("shared/new.txt".into(), sha(b"other"));
	advance(&rig, next, &[b"other"]).await;

	assert_eq!(start_stint(&rig.store, task).await, Vec::<PodNotice>::new());
	let placed = placed_again(&rig, task).await;

	let mut expected = visible(&rig);
	expected.insert("shared/child.txt".into(), sha(b"child"));
	expected.insert("shared/new.txt".into(), sha(b"other"));
	assert_eq!(mounted(&rig, &placed).await, expected);
}

/// A child starts from what its Stowed parent held, also when no Pod wrote those
/// files back to the volume the parent's newest copy was taken of.
#[rstest::rstest]
#[tokio::test]
async fn a_child_inherits_what_no_pod_wrote_back_yet(#[future] database: DatabaseFixture) {
	let db = database.await;
	let rig = Rig::new(&db, None).await;
	let (task, layer, _) = stowed(&rig, &every_kind(&rig), true).await;
	let placed = placed_again(&rig, task).await;
	acknowledge(&rig, &placed).await;
	stow(&rig, layer, &placed, &home_only(), true).await;

	let child = rig.child(task).await;
	let placed = placed_again(&rig, child).await;

	assert_ne!(placed.layer_id, layer);
	assert_eq!(mounted(&rig, &placed).await, visible(&rig));
}

/// The Task that takes a Stowed Layer over goes on with its files.
#[rstest::rstest]
#[tokio::test]
async fn a_successor_goes_on_with_the_files_of_the_layer_it_takes_over(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = Rig::new(&db, None).await;
	let (task, layer, _) = stowed(&rig, &every_kind(&rig), true).await;
	let successor = rig.task().await;
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	assert!(hand_over(&mut tx, task, successor).await.unwrap());
	tx.commit().await.unwrap();

	let placed = placed_again(&rig, successor).await;

	assert_eq!(placed.layer_id, layer);
	assert_eq!(mounted(&rig, &placed).await, visible(&rig));
}

/// A volume that vanished comes back with its newest copy and the patch the
/// Layer got after that copy was taken. Without a copy the patch alone is left,
/// and the next Pod writes it again.
#[rstest::rstest]
#[case::with_a_copy(true)]
#[case::before_any_copy(false)]
#[tokio::test]
async fn a_vanished_volume_comes_back_with_all_that_was_kept(
	#[future] database: DatabaseFixture,
	#[case] saved: bool,
) {
	let db = database.await;
	let rig = Rig::new(&db, None).await;
	seed(&rig).await;
	let (task, layer, placed) = placed_layer(&rig).await;
	let copy = if saved {
		Some(save_copy(&rig, layer, &every_kind(&rig), true).await)
	} else {
		None
	};
	let file = give_patch(&rig, layer).await;
	rig.step(layer, Event::Tick, lifecycle::clock(Utc::now()))
		.await;
	assert!(boot_patch(&rig, layer).await.installed);
	vanish(&rig, &placed, copy).await;

	let placed = placed_again(&rig, task).await;

	let mut expected = if saved { visible(&rig) } else { seeded(&rig) };
	expected.insert("patched.txt".into(), file);
	assert_eq!(mounted(&rig, &placed).await, expected);
	assert!(!boot_patch(&rig, layer).await.installed);
}

/// A patch no Pod wrote yet when the Task was Stowed is not in the Stow copy. The
/// next Pod writes it over what that copy gives back.
#[rstest::rstest]
#[tokio::test]
async fn a_patch_no_pod_wrote_outlasts_a_stow(#[future] database: DatabaseFixture) {
	let db = database.await;
	let rig = Rig::new(&db, None).await;
	seed(&rig).await;
	let task = rig.task().await;
	let (layer, placed) = rig.place(task).await;
	let now = lifecycle::clock(Utc::now());
	rig.step(layer, stopped(&placed, now), now).await;
	let file = give_patch(&rig, layer).await;
	let placed = placed_again(&rig, task).await;
	acknowledge(&rig, &placed).await;
	stow(&rig, layer, &placed, &home_only(), true).await;

	let placed = placed_again(&rig, task).await;

	let mut expected = seeded(&rig);
	expected.insert("patched.txt".into(), file);
	assert_eq!(mounted(&rig, &placed).await, expected);
}

/// A Pod that ended before it got ready took its volume with it, whether or not
/// the server knew that volume (ADR 0278). The next one still holds what the copy
/// recorded, with what a child changed meanwhile. So does everything that starts
/// from that copy later: a file the child deleted does not come back.
#[rstest::rstest]
#[case::its_volume_was_never_known(false, LayerState::Active)]
#[case::its_volume_was_known(true, LayerState::Stowed)]
#[tokio::test]
async fn a_pod_that_ended_before_it_got_ready_costs_no_files(
	#[future] database: DatabaseFixture,
	#[case] known: bool,
	#[case] left: LayerState,
) {
	let db = database.await;
	let rig = Rig::new(&db, None).await;
	let (task, layer, _) = stowed(&rig, &every_kind(&rig), true).await;
	let placed = placed_again(&rig, task).await;
	let now = lifecycle::clock(Utc::now());
	if known {
		acknowledge(&rig, &placed).await;
	}
	let ended = rig.step(layer, stopped(&placed, now), now).await;
	if known {
		let checkpoint = ended.step.slot.newest_saved().unwrap().key;
		let present = true;
		rig.step(
			layer,
			Event::CopyChecked {
				checkpoint,
				present,
			},
			now,
		)
		.await;
	}
	assert_eq!(rig.slot(layer).await.layer.state, left);
	let before = visible(&rig);
	let started_from =
		fixtures::store_version(&rig.store, "acme", rig.space, before.clone(), false).await;
	let mut result = before;
	result.remove(&format!("{}/a.txt", home(&rig)));
	child_result(&rig, task, &started_from, result.clone()).await;

	assert_eq!(start_stint(&rig.store, task).await, Vec::<PodNotice>::new());
	let placed = placed_again(&rig, task).await;

	assert_eq!(mounted(&rig, &placed).await, result);
	let child = rig.child(task).await;
	let inherited = placed_again(&rig, child).await;
	assert_eq!(mounted(&rig, &inherited).await, result);
	give_up(&rig, task, &placed).await;
	assert_eq!(stowed_read(&rig.store, &rig, task).await.0, result);
	let placed = placed_again(&rig, task).await;
	assert_eq!(mounted(&rig, &placed).await, result);
}

/// A Task that was Stowed again while its Pod wrote back the files of its first
/// Stow copy, [`every_kind`]: of the two names of one file it had written one.
async fn half_resumed(rig: &Rig) -> Uuid {
	let (task, layer, _) = stowed(rig, &every_kind(rig), true).await;
	let placed = placed_again(rig, task).await;
	acknowledge(rig, &placed).await;
	let link = format!("work/{}/link", home(rig));
	let mut half = Vec::new();
	member(&mut half, &link, b'0', b"alpha", "");
	stow(rig, layer, &placed, &finish(half), true).await;
	task
}

/// What half a resume left on a volume does not say which names were one file.
/// The Task and a child still get them as links to one file.
#[rstest::rstest]
#[tokio::test]
async fn half_a_resume_keeps_the_links_of_the_copy(#[future] database: DatabaseFixture) {
	let db = database.await;
	let rig = Rig::new(&db, None).await;
	let dir = home(&rig);
	let task = half_resumed(&rig).await;
	let child = rig.child(task).await;

	for task in [task, child] {
		let placed = placed_again(&rig, task).await;

		assert_eq!(mounted(&rig, &placed).await, visible(&rig));
		let layout = layout_of(&rig, placed.inherited.as_ref().unwrap().id).await;
		assert_eq!(
			layout[&format!("work/{dir}/link")]["hardlink"],
			format!("work/{dir}/a.txt")
		);
	}
}

/// A Stint and the Fold read a Layer that holds half a resume from the same copy.
/// The patch of the Stint names only what a child changed, so over another copy
/// the Fold would leave out what the Task did.
#[rstest::rstest]
#[tokio::test]
async fn a_task_that_ends_after_half_a_resume_publishes_its_files(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = Rig::new(&db, None).await;
	let task = half_resumed(&rig).await;
	finished_child(&rig, task, "shared/child.txt", b"child").await;
	assert_eq!(start_stint(&rig.store, task).await, Vec::<PodNotice>::new());

	complete_unfolded(&rig, task).await;
	drain(&rig).await;

	let mut published = eligible(&rig);
	published.insert("shared/child.txt".into(), sha(b"child"));
	assert_eq!(current_files(&rig).await, published);
}

/// A Stint mounts the Layer at once for files that only its patch has. A patch
/// that gives a copy back waits for the first command: a read of that copy shows
/// the same files.
#[rstest::rstest]
#[tokio::test]
async fn only_a_patch_with_files_of_others_is_mounted_at_once(#[future] database: DatabaseFixture) {
	let db = database.await;
	let rig = Rig::new(&db, None).await;
	let (task, layer, _) = stowed(&rig, &every_kind(&rig), true).await;
	let store = with_runner(&rig);
	let mounts = async || {
		test_root(async |outside| {
			stint::needs_mount(outside, &store, "acme", rig.space, task, false).await
		})
		.await
		.unwrap()
	};
	let placed = placed_again(&rig, task).await;
	give_up(&rig, task, &placed).await;

	assert!(!mounts().await);
	give_patch(&rig, layer).await;
	assert!(mounts().await);
}
