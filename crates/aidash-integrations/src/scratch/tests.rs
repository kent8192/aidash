use super::*;
use aidash_application::{
	ports::blob_store::{FencedBlobs, memory::MemoryBlobStore},
	test_support::{MemoryRepository, participants},
};
use aidash_domain::task::Leave;
use std::collections::HashMap;

async fn commit(
	outside: &mut OutsideTx,
	storage: &RunScratch<MemoryRepository>,
	auth: RunAuthority,
	steps: u64,
) -> ScratchCheckpoint {
	let archive = storage.checkpoint(outside, auth, steps).await.unwrap();
	storage
		.repository
		.transact(outside, auth.workspace_id, move |state, now| {
			state.commit_scratch(auth, archive.id, steps, &archive.sha256, now)
		})
		.await
		.unwrap()
}

#[tokio::test]
async fn recovery_follows_only_verified_commits_of_the_same_run_and_rechecks_on_mount() {
	let root = tempfile::tempdir().unwrap();
	let (state, leases) = participants(2, Utc::now());
	let (auth, peer) = (leases[0], leases[1]);
	let store = RunScratch::new(Arc::new(MemoryRepository::new(state)), root.path());
	OutsideTx::with_owner(OutsideTx::with_root(
		|_| {},
		async |outside| {
			assert!(
				matches!(store.inspect(outside, auth).await.unwrap(), Volume::Lost(copies) if copies.is_empty())
			);
			store.mount(outside, auth, None).await.unwrap();
			let live = store.volume(outside, auth).await.unwrap();
			fs::write(live.join("work"), "original").unwrap();
			fs::create_dir_all(live.join(".aidash/plugin-data")).unwrap();
			fs::write(live.join(".aidash/plugin-data/private"), "excluded").unwrap();
			fs::create_dir_all(live.join("env")).unwrap();
			fs::create_dir_all(live.join("project/env")).unwrap();
			fs::write(live.join(".archiveignore"), "*.tmp").unwrap();
			fs::write(live.join("project/file.tmp"), "scratch").unwrap();
			let original = commit(outside, &store, auth, 1).await;
			assert!(live.join("project/file.tmp").exists());
			fs::write(live.join("work"), "newer").unwrap();
			let large = live.join("large");
			File::create(&large)
				.unwrap()
				.set_len(aidash_runner_protocol::job::WORK_BYTES + 1)
				.unwrap();
			assert!(store.checkpoint(outside, auth, 2).await.is_err());
			let archives = store.directory(original.space).join("archives");
			assert_eq!(fs::read_dir(archives).unwrap().count(), 1);
			fs::remove_file(large).unwrap();
			let newer = commit(outside, &store, auth, 2).await;
			// The Worker died before committing a third copy.
			let uncommitted = store.checkpoint(outside, auth, 3).await.unwrap();
			assert!(store.mount(outside, peer, Some(&original)).await.is_err());
			assert!(store.purge(outside, original.space).await.is_err());
			let root = store.directory(original.space);
			fs::remove_dir_all(live).unwrap();
			fs::write(archive(&root, newer.id).join("work"), "corrupt").unwrap();
			let Volume::Lost(copies) = store.inspect(outside, auth).await.unwrap() else {
				panic!("loss undetected")
			};
			assert_eq!(copies.len(), 2);
			assert!(copies.iter().all(|(c, _)| c.id != uncommitted.id));
			let selected = store
				.repository
				.transact(outside, auth.workspace_id, move |state, now| {
					let copies = copies.iter().map(|(c, d)| (c, d.as_str()));
					state.restore_scratch(auth, 3, copies, now)
				})
				.await
				.unwrap();
			assert_eq!(selected, Some(original.id));
			let work = archive(&root, original.id).join("work");
			fs::write(&work, "changed after inspection").unwrap();
			assert!(store.mount(outside, auth, Some(&original)).await.is_err());
			fs::write(work, "original").unwrap();
			store.mount(outside, auth, Some(&original)).await.unwrap();
			let live = store.volume(outside, auth).await.unwrap();
			assert_eq!(fs::read_to_string(live.join("work")).unwrap(), "original");
			assert!(!live.join(".aidash/plugin-data").exists());
			assert!(!live.join("env").exists());
			assert!(live.join("project/env").is_dir());
			assert!(!live.join("project/file.tmp").exists());
			assert!(live.join(".archiveignore").exists());
			store.mount(outside, peer, None).await.unwrap();
			let peer_volume = store.volume(outside, peer).await.unwrap();
			assert!(!peer_volume.join("work").exists());
			store
				.repository
				.transact(outside, auth.workspace_id, move |state, now| {
					state.leave(auth, Leave::Retire, now)
				})
				.await
				.unwrap();
			store.purge(outside, original.space).await.unwrap();
			store.purge(outside, original.space).await.unwrap();
			assert!(!root.exists());
			assert!(peer_volume.exists());
			assert!(store.mount(outside, auth, None).await.is_err());
		},
	))
	.await;
}

#[tokio::test]
async fn takeover_discards_uncommitted_work_and_fences_the_old_mount_and_worker() {
	let root = tempfile::tempdir().unwrap();
	let now = Utc::now();
	let (state, leases) = participants(1, now);
	let first = leases[0];
	let store = RunScratch::new(Arc::new(MemoryRepository::new(state)), root.path());
	OutsideTx::with_owner(OutsideTx::with_root(
		|_| {},
		async |outside| {
			store.mount(outside, first, None).await.unwrap();
			let live = store.volume(outside, first).await.unwrap();
			fs::write(live.join("work"), "never saved").unwrap();
			store.repository.set_time(now + chrono::Duration::hours(2));
			let next = store
				.repository
				.transact(outside, first.workspace_id, move |state, now| {
					state.acquire(
						first.task_id,
						first.run_id,
						"replacement",
						chrono::Duration::hours(1),
						now,
					)
				})
				.await
				.unwrap();
			assert!(store.checkpoint(outside, first, 1).await.is_err());
			assert!(store.volume(outside, first).await.is_err());
			assert!(lost(outside, &store, next).await.is_empty());
			store.mount(outside, next, None).await.unwrap();
			assert!(matches!(
				store.inspect(outside, next).await.unwrap(),
				Volume::Present
			));
			let recovered = store.volume(outside, next).await.unwrap();
			assert_ne!(live, recovered);
			assert!(!live.exists());
			assert!(!recovered.join("work").exists());
		},
	))
	.await;
}

#[cfg(unix)]
#[test]
fn archive_does_not_follow_links_to_another_run() {
	let root = tempfile::tempdir().unwrap();
	let live = root.path().join("volume");
	fs::create_dir(&live).unwrap();
	let private = root.path().join("private");
	fs::write(&private, b"other Run").unwrap();
	std::os::unix::fs::symlink(&private, live.join("alias")).unwrap();
	assert!(tree::measure(&live, None).is_err());
	fs::remove_file(live.join("alias")).unwrap();
	fs::hard_link(private, live.join("alias")).unwrap();
	assert!(tree::measure(&live, None).is_err());
}

fn pod(
	repository: &Arc<MemoryRepository>,
	blobs: &Arc<MemoryBlobStore>,
	emptydir: &tempfile::TempDir,
) -> RunScratch<MemoryRepository> {
	RunScratch::new(repository.clone(), emptydir.path()).with_blob_store(blobs.clone())
}

/// The Run yields its Slot, and a Worker takes the next lease.
async fn next_lease(
	outside: &mut OutsideTx,
	repository: &MemoryRepository,
	auth: RunAuthority,
) -> RunAuthority {
	repository
		.transact(outside, auth.workspace_id, move |state, now| {
			state.leave(auth, Leave::Yield, now)?;
			state.acquire(
				auth.task_id,
				auth.run_id,
				"next",
				chrono::Duration::hours(1),
				now,
			)
		})
		.await
		.unwrap()
}

async fn lost(
	outside: &mut OutsideTx,
	storage: &RunScratch<MemoryRepository>,
	auth: RunAuthority,
) -> Vec<(ScratchCheckpoint, String)> {
	match storage.inspect(outside, auth).await.unwrap() {
		Volume::Lost(copies) => copies,
		Volume::Present => panic!("a volume of an earlier lease was taken for the latest"),
	}
}

#[tokio::test]
async fn a_fresh_stateless_worker_pod_restores_committed_checkpoint_from_blob_store_after_pod_local_emptydir_loss()
 {
	let pod_a_emptydir = tempfile::tempdir().unwrap();
	let pod_b_emptydir = tempfile::tempdir().unwrap();
	let (state, leases) = participants(1, Utc::now());
	let repository = Arc::new(MemoryRepository::new(state));
	let blobs = Arc::new(MemoryBlobStore::default());
	let pod_a = pod(&repository, &blobs, &pod_a_emptydir);
	let pod_b = pod(&repository, &blobs, &pod_b_emptydir);
	OutsideTx::test_root(async |outside| {
		let first = leases[0];
		pod_a.mount(outside, first, None).await.unwrap();
		let live = pod_a.volume(outside, first).await.unwrap();
		fs::write(live.join("draft"), "first version").unwrap();
		commit(outside, &pod_a, first, 1).await;
		fs::write(live.join("draft"), "second version").unwrap();
		fs::create_dir(live.join("env")).unwrap();
		fs::write(live.join(".archiveignore"), "!/env/\n*.log").unwrap();
		fs::write(live.join("trace.log"), "discard").unwrap();
		fs::create_dir_all(live.join("notes/empty")).unwrap();
		fs::write(live.join("notes/日本 語.bin"), [0, 159, 146, 150, 0]).unwrap();
		fs::write(live.join("run.sh"), "#!/bin/sh\n").unwrap();
		#[cfg(unix)]
		{
			use std::os::unix::fs::PermissionsExt;
			fs::set_permissions(live.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
		}
		let committed = commit(outside, &pod_a, first, 2).await;
		// Neither of these reached a commit.
		fs::write(live.join("draft"), "third version").unwrap();
		pod_a.checkpoint(outside, first, 3).await.unwrap();

		let second = next_lease(outside, &repository, first).await;
		pod_a_emptydir.close().unwrap();
		let copies = lost(outside, &pod_b, second).await;
		assert_eq!(copies[0], (committed.clone(), committed.sha256.clone()));
		pod_b
			.mount(outside, second, Some(&copies[0].0))
			.await
			.unwrap();
		let restored = pod_b.volume(outside, second).await.unwrap();
		assert_eq!(tree::measure(&restored, None).unwrap(), committed.sha256);
		assert_eq!(
			fs::read_to_string(restored.join("draft")).unwrap(),
			"second version"
		);
		assert!(restored.join("env").is_dir());
		assert!(!restored.join("trace.log").exists());
		assert!(restored.join("notes/empty").is_dir());
		assert_eq!(
			fs::read(restored.join("notes/日本 語.bin")).unwrap(),
			[0, 159, 146, 150, 0]
		);

		// A Pod may also be asked to mount without having inspected anything.
		let third = next_lease(outside, &repository, second).await;
		let pod_c_emptydir = tempfile::tempdir().unwrap();
		let pod_c = pod(&repository, &blobs, &pod_c_emptydir);
		pod_c.mount(outside, third, Some(&committed)).await.unwrap();
		let mounted = pod_c.volume(outside, third).await.unwrap();
		assert_eq!(tree::measure(&mounted, None).unwrap(), committed.sha256);
	})
	.await;
}

#[tokio::test]
async fn an_older_volume_on_a_returning_pod_does_not_hide_work_done_on_another() {
	let (emptydir_a, emptydir_b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
	let (state, leases) = participants(1, Utc::now());
	let repository = Arc::new(MemoryRepository::new(state));
	let blobs = Arc::new(MemoryBlobStore::default());
	let pod_a = pod(&repository, &blobs, &emptydir_a);
	let pod_b = pod(&repository, &blobs, &emptydir_b);
	OutsideTx::test_root(async |outside| {
		let first = leases[0];
		pod_a.mount(outside, first, None).await.unwrap();
		let live = pod_a.volume(outside, first).await.unwrap();
		fs::write(live.join("work"), "saved on A").unwrap();
		let on_a = commit(outside, &pod_a, first, 1).await;

		// The same Pod takes the very next lease.
		let second = next_lease(outside, &repository, first).await;
		assert_eq!(lost(outside, &pod_a, second).await[0].0, on_a);
		pod_a.mount(outside, second, Some(&on_a)).await.unwrap();
		let live = pod_a.volume(outside, second).await.unwrap();
		assert_eq!(fs::read_to_string(live.join("work")).unwrap(), "saved on A");
		fs::write(live.join("work"), "saved on A again").unwrap();
		commit(outside, &pod_a, second, 2).await;

		let third = next_lease(outside, &repository, second).await;
		let copies = lost(outside, &pod_b, third).await;
		pod_b
			.mount(outside, third, Some(&copies[0].0))
			.await
			.unwrap();
		let live = pod_b.volume(outside, third).await.unwrap();
		fs::write(live.join("work"), "saved on B").unwrap();
		let on_b = commit(outside, &pod_b, third, 3).await;

		let fourth = next_lease(outside, &repository, third).await;
		let copies = lost(outside, &pod_a, fourth).await;
		assert_eq!(copies[0], (on_b.clone(), on_b.sha256.clone()));
		pod_a
			.mount(outside, fourth, Some(&copies[0].0))
			.await
			.unwrap();
		let live = pod_a.volume(outside, fourth).await.unwrap();
		assert_eq!(fs::read_to_string(live.join("work")).unwrap(), "saved on B");
	})
	.await;
}

#[tokio::test]
async fn a_damaged_upload_falls_back_to_the_checkpoint_before_it_and_a_purge_deletes_every_object()
{
	let (emptydir_a, emptydir_b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
	let (state, leases) = participants(1, Utc::now());
	let repository = Arc::new(MemoryRepository::new(state));
	let blobs = Arc::new(MemoryBlobStore::default());
	let pod_a = pod(&repository, &blobs, &emptydir_a);
	let pod_b = pod(&repository, &blobs, &emptydir_b);
	OutsideTx::test_root(async |outside| {
		let first = leases[0];
		let space = pod_a.access(outside, first).await.unwrap().space;
		let objects = || {
			let stored = blobs::catalogue(&repository.snapshot(), space).unwrap();
			stored
				.into_iter()
				.map(|(id, stored)| (id, stored.keys().unwrap()))
				.collect::<HashMap<_, _>>()
		};
		pod_a.mount(outside, first, None).await.unwrap();
		let live = pod_a.volume(outside, first).await.unwrap();
		fs::write(live.join("work"), "older").unwrap();
		let older = commit(outside, &pod_a, first, 1).await;
		let unchanged = commit(outside, &pod_a, first, 2).await;
		fs::write(live.join("work"), "newer").unwrap();
		let newer = commit(outside, &pod_a, first, 3).await;

		let stored = objects();
		assert_eq!(stored.len(), 3);
		let [_, archive_of_older] = stored[&older.id];
		assert_eq!(stored[&unchanged.id][1], archive_of_older);
		let [_, (digest, generation)] = stored[&newer.id];
		blobs.corrupt_for_test(space.workspace_id, digest, generation, b"torn".to_vec());
		let second = next_lease(outside, &repository, first).await;
		let copies = lost(outside, &pod_b, second).await;
		assert_eq!(copies[0], (unchanged.clone(), unchanged.sha256.clone()));

		assert!(pod_b.purge(outside, space).await.is_err());
		repository
			.transact(outside, space.workspace_id, move |state, now| {
				state.leave(second, Leave::Retire, now)
			})
			.await
			.unwrap();
		for (digest, generation) in stored.values().flatten() {
			assert_eq!(
				blobs.generations(space.workspace_id, *digest),
				[*generation]
			);
		}
		pod_b.purge(outside, space).await.unwrap();
		pod_b.purge(outside, space).await.unwrap();
		for (digest, _) in stored.values().flatten() {
			assert_eq!(blobs.generations(space.workspace_id, *digest), []);
		}
		assert!(objects().is_empty());
	})
	.await;
}

/// Regression: a Run that saves with each step filled its Worker's disk, the blob store and its own
/// row with one copy per step.
#[tokio::test]
async fn a_run_that_saves_each_step_keeps_only_the_checkpoints_it_can_still_use() {
	let (emptydir_a, emptydir_b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
	let (state, leases) = participants(1, Utc::now());
	let repository = Arc::new(MemoryRepository::new(state));
	let blobs = Arc::new(MemoryBlobStore::default());
	let pod_a = pod(&repository, &blobs, &emptydir_a);
	let pod_b = pod(&repository, &blobs, &emptydir_b);
	OutsideTx::test_root(async |outside| {
		let first = leases[0];
		let space = pod_a.access(outside, first).await.unwrap().space;
		let stored = || blobs::catalogue(&repository.snapshot(), space).unwrap();
		pod_a.mount(outside, first, None).await.unwrap();
		let live = pod_a.volume(outside, first).await.unwrap();
		let (mut newest, mut objects) = (None, HashMap::new());
		for step in 1..=30 {
			// Two of three steps change no file.
			fs::write(live.join("work"), format!("version {}", step / 3)).unwrap();
			newest = Some(commit(outside, &pod_a, first, step).await);
			for (id, stored) in stored() {
				objects.insert(id, stored.keys().unwrap());
			}
		}
		let newest = newest.unwrap();
		let left = stored();
		assert!(left.len() <= 3, "{} checkpoints", left.len());
		let root = pod_a.directory(space);
		for directory in ["archives", "manifests"] {
			assert!(fs::read_dir(root.join(directory)).unwrap().count() <= 3);
		}
		let used: HashMap<_, _> = left
			.values()
			.flat_map(|stored| stored.keys().unwrap())
			.collect();
		for (digest, generation) in objects.into_values().flatten() {
			let expected = used.get(&digest).filter(|kept| **kept == generation);
			assert_eq!(
				blobs
					.generations(space.workspace_id, digest)
					.contains(&generation),
				expected.is_some()
			);
		}

		// Another Pod still gets the last step, and one before it if that is damaged.
		let [_, (digest, generation)] = left[&newest.id].keys().unwrap();
		let second = next_lease(outside, &repository, first).await;
		assert_eq!(lost(outside, &pod_b, second).await[0].0, newest);
		emptydir_b.close().unwrap();
		blobs.corrupt_for_test(space.workspace_id, digest, generation, b"torn".to_vec());
		let emptydir_c = tempfile::tempdir().unwrap();
		let pod_c = pod(&repository, &blobs, &emptydir_c);
		let copies = lost(outside, &pod_c, second).await;
		let (older, measured) = &copies[0];
		assert_eq!((older.through_step, &older.sha256), (29, measured));
		assert_ne!(older.sha256, newest.sha256);
	})
	.await;
}

#[test]
fn an_archive_cannot_write_outside_its_directory() {
	let root = tempfile::tempdir().unwrap();
	let inside = root.path().join("inside");
	fs::create_dir(&inside).unwrap();
	for path in ["../escaped", "/tmp/escaped", "a/../../escaped", ""] {
		let mut packed = (path.len() as u64).to_be_bytes().to_vec();
		packed.extend(path.as_bytes());
		packed.extend([b"f".as_slice(), &[0; 4], &[0; 8]].concat());
		assert!(tree::unpack(&mut &packed[..], &inside).is_err(), "{path:?}");
	}
	assert_eq!(fs::read_dir(&inside).unwrap().count(), 0);
	assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
}

/// What the harness does with the copies that a new lease finds.
async fn recover(
	outside: &mut OutsideTx,
	storage: &RunScratch<MemoryRepository>,
	auth: RunAuthority,
	last_step: u64,
) -> Option<ScratchCheckpoint> {
	let copies = lost(outside, storage, auth).await;
	let found = copies.clone();
	let selected = storage
		.repository
		.transact(outside, auth.workspace_id, move |state, now| {
			let copies = copies.iter().map(|(copy, digest)| (copy, digest.as_str()));
			state.restore_scratch(auth, last_step, copies, now)
		})
		.await
		.unwrap();
	let copy = found
		.into_iter()
		.map(|(copy, _)| copy)
		.find(|copy| Some(copy.id) == selected);
	storage.mount(outside, auth, copy.as_ref()).await.unwrap();
	copy
}

/// Regression: a Worker died after a patch reached the disk and before its receipt was saved. The
/// next lease on the same disk patched the patched file again.
#[tokio::test]
async fn a_tool_write_without_its_checkpoint_is_rolled_back_on_the_same_disk() {
	for is_shared in [false, true] {
		let disk = tempfile::tempdir().unwrap();
		let (state, leases) = participants(1, Utc::now());
		let repository = Arc::new(MemoryRepository::new(state));
		let blobs = Arc::new(MemoryBlobStore::default());
		let store = if is_shared {
			pod(&repository, &blobs, &disk)
		} else {
			RunScratch::new(repository.clone(), disk.path())
		};
		OutsideTx::test_root(async |outside| {
			let patch = |live: &Path| {
				let text = fs::read_to_string(live.join("work")).unwrap();
				fs::write(live.join("work"), text.replace("foo", "foo-bar")).unwrap();
			};
			let first = leases[0];
			store.mount(outside, first, None).await.unwrap();
			let live = store.volume(outside, first).await.unwrap();
			fs::write(live.join("work"), "foo").unwrap();
			let committed = commit(outside, &store, first, 1).await;
			patch(&live);

			let second = next_lease(outside, &repository, first).await;
			assert_eq!(recover(outside, &store, second, 1).await, Some(committed));
			let live = store.volume(outside, second).await.unwrap();
			patch(&live);
			assert_eq!(fs::read_to_string(live.join("work")).unwrap(), "foo-bar");
		})
		.await;
	}
}

/// Regression: without the manifest of the newest checkpoint nothing led to the one before it, and
/// the next checkpoint then deleted that.
#[tokio::test]
async fn a_checkpoint_without_its_manifest_falls_back_to_the_intact_one_before_it() {
	for (is_shared, is_missing) in [(false, false), (false, true), (true, false), (true, true)] {
		let (disk, fresh) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
		let (state, leases) = participants(1, Utc::now());
		let repository = Arc::new(MemoryRepository::new(state));
		let blobs = Arc::new(MemoryBlobStore::default());
		let local = RunScratch::new(repository.clone(), disk.path());
		let pod_a = pod(&repository, &blobs, &disk);
		let pod_b = pod(&repository, &blobs, &fresh);
		let (before, after) = if is_shared {
			(&pod_a, &pod_b)
		} else {
			(&local, &local)
		};
		OutsideTx::test_root(async |outside| {
			let first = leases[0];
			let space = before.access(outside, first).await.unwrap().space;
			before.mount(outside, first, None).await.unwrap();
			let live = before.volume(outside, first).await.unwrap();
			fs::write(live.join("work"), "older").unwrap();
			let older = commit(outside, before, first, 1).await;
			fs::write(live.join("work"), "newer").unwrap();
			let newer = commit(outside, before, first, 2).await;
			// The Worker died before it could commit this one.
			fs::write(live.join("work"), "torn").unwrap();
			before.checkpoint(outside, first, 3).await.unwrap();

			let path = manifest_path(&before.directory(space), newer.id);
			if is_shared {
				let stored = blobs::catalogue(&repository.snapshot(), space).unwrap();
				let [(digest, generation), _] = stored[&newer.id].keys().unwrap();
				let place = space.workspace_id;
				if is_missing {
					blobs
						.delete_generation(outside, place, digest, generation)
						.await
						.unwrap();
				} else {
					blobs.corrupt_for_test(place, digest, generation, b"{".to_vec());
				}
			} else if is_missing {
				fs::remove_file(path).unwrap();
			} else {
				fs::write(path, "{").unwrap();
			}

			let second = next_lease(outside, &repository, first).await;
			let restored = recover(outside, after, second, 2).await;
			assert_eq!(restored, Some(older.clone()), "{is_shared} {is_missing}");
			let live = after.volume(outside, second).await.unwrap();
			assert_eq!(fs::read_to_string(live.join("work")).unwrap(), "older");

			// The next checkpoint keeps what it falls back to.
			fs::write(live.join("work"), "newest").unwrap();
			let newest = commit(outside, after, second, 3).await;
			let work = archive(&after.directory(space), newest.id).join("work");
			fs::write(work, "corrupt").unwrap();
			let third = next_lease(outside, &repository, second).await;
			let copies = lost(outside, after, third).await;
			assert!(copies.contains(&(older.clone(), older.sha256.clone())));
		})
		.await;
	}
}

/// Regression: a Worker died before it could commit its copy of a step that another Worker then took
/// in another way. Once the committed copy was damaged, the first disk gave its own copy for it.
#[tokio::test]
async fn a_copy_that_was_never_committed_is_not_restored_in_place_of_a_damaged_one() {
	let (disk_a, disk_b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
	let (state, leases) = participants(1, Utc::now());
	let repository = Arc::new(MemoryRepository::new(state));
	let blobs = Arc::new(MemoryBlobStore::default());
	let on_a = pod(&repository, &blobs, &disk_a);
	let on_b = pod(&repository, &blobs, &disk_b);
	OutsideTx::test_root(async |outside| {
		let first = leases[0];
		let space = on_a.access(outside, first).await.unwrap().space;
		on_a.mount(outside, first, None).await.unwrap();
		let live = on_a.volume(outside, first).await.unwrap();
		fs::write(live.join("work"), "step 1").unwrap();
		let before = commit(outside, &on_a, first, 1).await;
		fs::write(live.join("work"), "step 2, never committed").unwrap();
		let uncommitted = on_a.checkpoint(outside, first, 2).await.unwrap();

		let second = next_lease(outside, &repository, first).await;
		let restored = recover(outside, &on_b, second, 1).await;
		assert_eq!(restored.as_ref(), Some(&before));
		let live = on_b.volume(outside, second).await.unwrap();
		fs::write(live.join("work"), "step 2").unwrap();
		let committed = commit(outside, &on_b, second, 2).await;

		let stored = blobs::catalogue(&repository.snapshot(), space).unwrap();
		let [(digest, generation), _] = stored[&committed.id].keys().unwrap();
		blobs.corrupt_for_test(space.workspace_id, digest, generation, b"{".to_vec());
		let root = on_a.directory(space);
		fs::write(manifest_path(&root, committed.id), "{").unwrap();
		assert!(manifest(&root, uncommitted.id).is_ok(), "it is still there");

		let third = next_lease(outside, &repository, second).await;
		assert_eq!(recover(outside, &on_a, third, 2).await, Some(before));
		let live = on_a.volume(outside, third).await.unwrap();
		assert_eq!(fs::read_to_string(live.join("work")).unwrap(), "step 1");
		let run = &repository.snapshot().tasks[&space.task_id].runs[&space.run_id];
		assert!(run.scratch_gap_detected);

		// The way back from here is a committed one again.
		fs::write(live.join("work"), "step 2 again").unwrap();
		let again = commit(outside, &on_a, third, 2).await;
		let kept = lost_ids(outside, &on_b, &repository, third).await;
		assert_eq!(kept.first(), Some(&again.id));
		assert!(!kept.contains(&uncommitted.id) && !kept.contains(&committed.id));
	})
	.await;
}

/// What the next lease finds on the disk of `storage`.
async fn lost_ids(
	outside: &mut OutsideTx,
	storage: &RunScratch<MemoryRepository>,
	repository: &MemoryRepository,
	auth: RunAuthority,
) -> Vec<Uuid> {
	let next = next_lease(outside, repository, auth).await;
	let copies = lost(outside, storage, next).await;
	copies.into_iter().map(|(copy, _)| copy.id).collect()
}
