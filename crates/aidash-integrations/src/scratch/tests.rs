use super::*;
use aidash_application::{
	ports::blob_store::{StorageGeneration, memory::MemoryBlobStore},
	test_support::{MemoryRepository, participants},
};
use aidash_domain::{CheckpointPolicy, RecoveryReport, capabilities::Digest, task::Leave};
use std::collections::HashSet;

const QUOTA: u64 = 1 << 30;

fn pod(
	repository: &Arc<MemoryRepository>,
	blobs: &Arc<MemoryBlobStore>,
	emptydir: &tempfile::TempDir,
) -> RunScratch<MemoryRepository> {
	RunScratch::new(repository.clone(), emptydir.path(), blobs.clone(), QUOTA)
}

fn ledger(repository: &MemoryRepository, space: ScratchSpace) -> CheckpointLedger {
	repository.snapshot().tasks[&space.task_id]
		.scratch_ledger(space.run_id)
		.unwrap()
}

fn blob_key(archive: &StoredArchive) -> (Digest, StorageGeneration) {
	(
		archive.sha256.parse().unwrap(),
		StorageGeneration::from_column(archive.generation).unwrap(),
	)
}

async fn commit_with(
	outside: &mut OutsideTx,
	storage: &RunScratch<MemoryRepository>,
	auth: RunAuthority,
	steps: u64,
	purpose: CheckpointPurpose,
) -> CheckpointRecord {
	let record = storage
		.checkpoint(outside, auth, steps, purpose)
		.await
		.unwrap();
	let committed = record.clone();
	storage
		.repository
		.transact(outside, auth.workspace_id, move |state, now| {
			state.commit_checkpoint(auth, record, now)
		})
		.await
		.unwrap();
	committed
}

async fn commit(
	outside: &mut OutsideTx,
	storage: &RunScratch<MemoryRepository>,
	auth: RunAuthority,
	steps: u64,
) -> CheckpointRecord {
	commit_with(outside, storage, auth, steps, CheckpointPurpose::Step).await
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

/// What the harness does with a new lease whose volume is gone.
async fn recover(
	outside: &mut OutsideTx,
	storage: &RunScratch<MemoryRepository>,
	auth: RunAuthority,
	last_step: u64,
) -> (Option<CheckpointRecord>, Option<RecoveryReport>) {
	assert!(!storage.is_mounted(outside, auth).await.unwrap());
	let space = storage.access(outside, auth).await.unwrap().space;
	let current = ledger(&storage.repository, space);
	let mut intact = None;
	for record in current.records() {
		if storage.verify(outside, auth, record).await.unwrap() {
			intact = Some(record.clone());
			break;
		}
	}
	let id = intact.as_ref().map(|record| record.id);
	let report = storage
		.repository
		.transact(outside, auth.workspace_id, move |state, now| {
			state.recover_scratch(auth, id, last_step, now)
		})
		.await
		.unwrap();
	storage.mount(outside, auth, intact.as_ref()).await.unwrap();
	(intact, report)
}

fn tree_digest(root: &Path) -> String {
	let options = Options::work(QUOTA).without([DATA_DIR, PLUGINS_DIR].map(PathBuf::from));
	archive::write(root, &options, io::sink()).unwrap().sha256
}

#[tokio::test]
async fn recovery_follows_only_verified_commits_of_the_same_run_and_rechecks_on_mount() {
	let root = tempfile::tempdir().unwrap();
	let (state, leases) = participants(2, Utc::now());
	let (auth, peer) = (leases[0], leases[1]);
	let repository = Arc::new(MemoryRepository::new(state));
	let blobs = Arc::new(MemoryBlobStore::default());
	let store = RunScratch::new(
		repository.clone(),
		root.path(),
		blobs.clone(),
		CheckpointPolicy::MIN_QUOTA_BYTES,
	);
	OutsideTx::with_owner(OutsideTx::with_root(
		|_| {},
		async |outside| {
			assert!(!store.is_mounted(outside, auth).await.unwrap());
			store.mount(outside, auth, None).await.unwrap();
			let space = store.access(outside, auth).await.unwrap().space;
			let live = store.volume(outside, auth).await.unwrap();
			fs::write(live.join("work"), "original").unwrap();
			fs::create_dir_all(live.join(".aidash/plugin-data")).unwrap();
			fs::write(live.join(".aidash/plugin-data/private"), "excluded").unwrap();
			fs::create_dir_all(live.join("env")).unwrap();
			fs::create_dir_all(live.join("project/env")).unwrap();
			fs::create_dir_all(live.join(".git")).unwrap();
			fs::write(live.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
			fs::write(live.join(".archiveignore"), "*.tmp\n").unwrap();
			fs::write(live.join("project/file.tmp"), "scratch").unwrap();
			#[cfg(unix)]
			std::os::unix::fs::symlink("work", live.join("alias")).unwrap();

			let original = commit(outside, &store, auth, 1).await;
			assert!(live.join("project/file.tmp").exists());
			assert_eq!(original.excluded, ["env/", "project/file.tmp"]);

			// Invalid rules fail with a typed error naming the line.
			fs::write(live.join(".archiveignore"), "*.tmp\n[bad\n").unwrap();
			assert!(matches!(
				store
					.checkpoint(outside, auth, 2, CheckpointPurpose::Step)
					.await,
				Err(SaveError::Refused(SaveFailureKind::InvalidRules {
					line: Some(2)
				}))
			));
			fs::write(live.join(".archiveignore"), "*.tmp\n").unwrap();

			// Exceeding the quota fails without leaving a pending archive behind.
			fs::write(live.join("work"), "newer").unwrap();
			let large = live.join("large");
			File::create(&large)
				.unwrap()
				.set_len(CheckpointPolicy::MIN_QUOTA_BYTES + 1)
				.unwrap();
			assert!(matches!(
				store
					.checkpoint(outside, auth, 2, CheckpointPurpose::Step)
					.await,
				Err(SaveError::Refused(SaveFailureKind::QuotaExceeded { .. }))
			));
			let archives = store.directory(space).join("archives");
			assert_eq!(fs::read_dir(&archives).unwrap().count(), 1);
			fs::remove_file(large).unwrap();

			let newer = commit(outside, &store, auth, 2).await;
			// The Worker died before committing a third copy.
			fs::write(live.join("work"), "uncommitted").unwrap();
			let uncommitted = store
				.checkpoint(outside, auth, 3, CheckpointPurpose::Step)
				.await
				.unwrap();
			assert!(store.mount(outside, peer, Some(&original)).await.is_err());
			assert!(store.purge(outside, space).await.is_err());

			// Corrupt both the cached and stored bytes of `newer`.
			let run_dir = store.directory(space);
			fs::remove_dir_all(&live).unwrap();
			fs::remove_file(run_dir.join("current")).unwrap();
			fs::write(cached(&run_dir, &newer.archive), b"corrupt").unwrap();
			let (digest, generation) = blob_key(&newer.archive);
			blobs.corrupt_for_test(space.workspace_id, digest, generation, b"corrupt".to_vec());

			assert!(!store.is_mounted(outside, auth).await.unwrap());
			assert!(!store.verify(outside, auth, &newer).await.unwrap());
			assert!(store.verify(outside, auth, &original).await.unwrap());
			let report = store
				.repository
				.transact(outside, auth.workspace_id, move |state, now| {
					state.recover_scratch(auth, Some(original.id), 3, now)
				})
				.await
				.unwrap()
				.unwrap();
			assert!(report.fallback_used && report.has_gap());
			assert!(
				ledger(&repository, space)
					.records()
					.iter()
					.all(|record| record.id != uncommitted.id)
			);

			// Corrupt the cached copy after verification: mount rechecks while unpacking.
			let cached_original = cached(&run_dir, &original.archive);
			let intact_bytes = fs::read(&cached_original).unwrap();
			fs::write(&cached_original, b"changed after verification").unwrap();
			assert!(store.mount(outside, auth, Some(&original)).await.is_err());
			fs::write(&cached_original, intact_bytes).unwrap();

			store.mount(outside, auth, Some(&original)).await.unwrap();
			let live = store.volume(outside, auth).await.unwrap();
			assert_eq!(fs::read_to_string(live.join("work")).unwrap(), "original");
			assert!(!live.join(".aidash/plugin-data").exists());
			assert!(!live.join("env").exists());
			assert!(live.join("project/env").is_dir());
			assert!(!live.join("project/file.tmp").exists());
			assert!(live.join(".archiveignore").exists());
			assert_eq!(
				fs::read_to_string(live.join(".git/HEAD")).unwrap(),
				"ref: refs/heads/main\n"
			);
			#[cfg(unix)]
			assert_eq!(
				fs::read_link(live.join("alias")).unwrap(),
				Path::new("work")
			);

			store.mount(outside, peer, None).await.unwrap();
			let peer_volume = store.volume(outside, peer).await.unwrap();
			assert!(!peer_volume.join("work").exists());

			let all_objects: Vec<_> = ledger(&repository, space).objects().map(blob_key).collect();
			store
				.repository
				.transact(outside, auth.workspace_id, move |state, now| {
					state.leave(auth, Leave::Retire, now)
				})
				.await
				.unwrap();
			store.purge(outside, space).await.unwrap();
			store.purge(outside, space).await.unwrap();
			assert!(!run_dir.exists());
			assert!(peer_volume.exists());
			assert!(ledger(&repository, space).is_empty());
			for (digest, generation) in all_objects {
				assert!(
					!blobs
						.generations(space.workspace_id, digest)
						.contains(&generation)
				);
			}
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
	let repository = Arc::new(MemoryRepository::new(state));
	let blobs = Arc::new(MemoryBlobStore::default());
	let store = pod(&repository, &blobs, &root);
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
			assert!(
				store
					.checkpoint(outside, first, 1, CheckpointPurpose::Step)
					.await
					.is_err()
			);
			assert!(store.volume(outside, first).await.is_err());
			assert!(!store.is_mounted(outside, next).await.unwrap());
			store.mount(outside, next, None).await.unwrap();
			assert!(store.is_mounted(outside, next).await.unwrap());
			let recovered = store.volume(outside, next).await.unwrap();
			assert_ne!(live, recovered);
			assert!(!live.exists());
			assert!(!recovered.join("work").exists());
		},
	))
	.await;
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
		fs::write(live.join(".archiveignore"), "!/env/\n*.log\n").unwrap();
		fs::write(live.join("trace.log"), "discard").unwrap();
		fs::create_dir_all(live.join("notes/empty")).unwrap();
		fs::write(live.join("notes/日本 語.bin"), [0, 159, 146, 150, 0]).unwrap();
		fs::write(live.join("run.sh"), "#!/bin/sh\n").unwrap();
		#[cfg(unix)]
		{
			use std::os::unix::fs::PermissionsExt;
			fs::set_permissions(live.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
			std::os::unix::fs::symlink("notes/empty", live.join("notes-link")).unwrap();
		}
		let committed = commit(outside, &pod_a, first, 2).await;
		// Neither of these reached a commit.
		fs::write(live.join("draft"), "third version").unwrap();
		pod_a
			.checkpoint(outside, first, 3, CheckpointPurpose::Step)
			.await
			.unwrap();

		let second = next_lease(outside, &repository, first).await;
		pod_a_emptydir.close().unwrap();
		let (restored_record, report) = recover(outside, &pod_b, second, 2).await;
		assert_eq!(restored_record.as_ref(), Some(&committed));
		assert!(!report.unwrap().has_gap());
		let restored = pod_b.volume(outside, second).await.unwrap();
		assert_eq!(tree_digest(&restored), committed.sha256);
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
		#[cfg(unix)]
		{
			use std::os::unix::fs::PermissionsExt;
			assert_eq!(
				fs::metadata(restored.join("run.sh"))
					.unwrap()
					.permissions()
					.mode() & 0o777,
				0o755
			);
			assert_eq!(
				fs::read_link(restored.join("notes-link")).unwrap(),
				Path::new("notes/empty")
			);
		}

		// A Pod may also be asked to mount without having verified first.
		let third = next_lease(outside, &repository, second).await;
		let pod_c_emptydir = tempfile::tempdir().unwrap();
		let pod_c = pod(&repository, &blobs, &pod_c_emptydir);
		pod_c.mount(outside, third, Some(&committed)).await.unwrap();
		let mounted = pod_c.volume(outside, third).await.unwrap();
		assert_eq!(tree_digest(&mounted), committed.sha256);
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
		let (restored, _) = recover(outside, &pod_a, second, 1).await;
		assert_eq!(restored, Some(on_a));
		let live = pod_a.volume(outside, second).await.unwrap();
		assert_eq!(fs::read_to_string(live.join("work")).unwrap(), "saved on A");
		fs::write(live.join("work"), "saved on A again").unwrap();
		commit(outside, &pod_a, second, 2).await;

		let third = next_lease(outside, &repository, second).await;
		recover(outside, &pod_b, third, 2).await;
		let live = pod_b.volume(outside, third).await.unwrap();
		fs::write(live.join("work"), "saved on B").unwrap();
		let on_b = commit(outside, &pod_b, third, 3).await;

		let fourth = next_lease(outside, &repository, third).await;
		let (restored, _) = recover(outside, &pod_a, fourth, 3).await;
		assert_eq!(restored, Some(on_b));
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
		pod_a.mount(outside, first, None).await.unwrap();
		let live = pod_a.volume(outside, first).await.unwrap();
		fs::write(live.join("work"), "older").unwrap();
		let older = commit(outside, &pod_a, first, 1).await;
		let unchanged = commit(outside, &pod_a, first, 2).await;
		assert_eq!(unchanged.archive, older.archive);
		fs::write(live.join("work"), "periodic-1").unwrap();
		let periodic_one =
			commit_with(outside, &pod_a, first, 2, CheckpointPurpose::Periodic).await;
		fs::write(live.join("work"), "periodic-2").unwrap();
		let periodic_two =
			commit_with(outside, &pod_a, first, 2, CheckpointPurpose::Periodic).await;

		let current = ledger(&repository, space);
		// Periodic checkpoints replace each other without evicting the last whole step.
		assert_eq!(
			current
				.records()
				.iter()
				.map(|record| record.id)
				.collect::<Vec<_>>(),
			[periodic_two.id, unchanged.id]
		);
		let (digest, generation) = blob_key(&periodic_two.archive);
		blobs.corrupt_for_test(space.workspace_id, digest, generation, b"torn".to_vec());

		let second = next_lease(outside, &repository, first).await;
		let (restored, report) = recover(outside, &pod_b, second, 2).await;
		assert_eq!(restored, Some(unchanged.clone()));
		assert!(report.unwrap().fallback_used);
		let live = pod_b.volume(outside, second).await.unwrap();
		assert_eq!(fs::read_to_string(live.join("work")).unwrap(), "older");

		let all_objects: HashSet<_> = [
			blob_key(&older.archive),
			blob_key(&periodic_one.archive),
			blob_key(&periodic_two.archive),
		]
		.into_iter()
		.collect();
		assert!(pod_b.purge(outside, space).await.is_err());
		repository
			.transact(outside, space.workspace_id, move |state, now| {
				state.leave(second, Leave::Retire, now)
			})
			.await
			.unwrap();
		pod_b.purge(outside, space).await.unwrap();
		pod_b.purge(outside, space).await.unwrap();
		for (digest, generation) in all_objects {
			assert!(
				!blobs
					.generations(space.workspace_id, digest)
					.contains(&generation)
			);
		}
		assert!(ledger(&repository, space).is_empty());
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
		pod_a.mount(outside, first, None).await.unwrap();
		let live = pod_a.volume(outside, first).await.unwrap();
		let mut seen = HashSet::new();
		let mut newest = None;
		for step in 1..=30 {
			// Two of three steps change no file.
			fs::write(live.join("work"), format!("version {}", step / 3)).unwrap();
			let saved = commit(outside, &pod_a, first, step).await;
			seen.insert(blob_key(&saved.archive));
			newest = Some(saved);
		}
		let newest = newest.unwrap();
		let current = ledger(&repository, space);
		assert_eq!(current.records().len(), 2);
		assert!(current.loose().len() <= 1);
		let archives = pod_a.directory(space).join("archives");
		// Two kept checkpoints plus the just-replaced one until the next save cleans up.
		assert!(fs::read_dir(&archives).unwrap().count() <= 3);
		let kept: HashSet<_> = current.objects().map(blob_key).collect();
		for (digest, generation) in seen {
			assert_eq!(
				blobs
					.generations(space.workspace_id, digest)
					.contains(&generation),
				kept.contains(&(digest, generation))
			);
		}

		// Another Pod still gets the last step, and the distinct one before it if damaged.
		let second = next_lease(outside, &repository, first).await;
		assert!(pod_b.verify(outside, second, &newest).await.unwrap());
		emptydir_b.close().unwrap();
		let (digest, generation) = blob_key(&newest.archive);
		blobs.corrupt_for_test(space.workspace_id, digest, generation, b"torn".to_vec());
		let emptydir_c = tempfile::tempdir().unwrap();
		let pod_c = pod(&repository, &blobs, &emptydir_c);
		let (older, report) = recover(outside, &pod_c, second, 30).await;
		let older = older.unwrap();
		assert!(report.unwrap().fallback_used);
		assert_eq!(older.through_step, 29);
		assert_ne!(older.sha256, newest.sha256);
	})
	.await;
}

/// Regression: a Worker died after a patch reached the disk and before its receipt was saved. The
/// next lease on the same disk patched the patched file again.
#[tokio::test]
async fn a_tool_write_without_its_checkpoint_is_rolled_back_on_the_same_disk() {
	let disk = tempfile::tempdir().unwrap();
	let (state, leases) = participants(1, Utc::now());
	let repository = Arc::new(MemoryRepository::new(state));
	let blobs = Arc::new(MemoryBlobStore::default());
	let store = pod(&repository, &blobs, &disk);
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
		let (restored, _) = recover(outside, &store, second, 1).await;
		assert_eq!(restored, Some(committed));
		let live = store.volume(outside, second).await.unwrap();
		patch(&live);
		assert_eq!(fs::read_to_string(live.join("work")).unwrap(), "foo-bar");
	})
	.await;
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
		let uncommitted = on_a
			.checkpoint(outside, first, 2, CheckpointPurpose::Step)
			.await
			.unwrap();

		let second = next_lease(outside, &repository, first).await;
		let (restored, _) = recover(outside, &on_b, second, 1).await;
		assert_eq!(restored.as_ref(), Some(&before));
		let live = on_b.volume(outside, second).await.unwrap();
		fs::write(live.join("work"), "step 2").unwrap();
		let committed = commit(outside, &on_b, second, 2).await;

		let (digest, generation) = blob_key(&committed.archive);
		blobs.corrupt_for_test(space.workspace_id, digest, generation, b"broken".to_vec());
		let third = next_lease(outside, &repository, second).await;
		let (restored, report) = recover(outside, &on_a, third, 2).await;
		assert_eq!(restored, Some(before));
		assert!(report.unwrap().fallback_used);
		let live = on_a.volume(outside, third).await.unwrap();
		assert_eq!(fs::read_to_string(live.join("work")).unwrap(), "step 1");
		let run = &repository.snapshot().tasks[&space.task_id].runs[&space.run_id];
		assert!(run.scratch_gap_detected);

		// The next committed checkpoint cleans up the loose uncommitted and damaged uploads.
		fs::write(live.join("work"), "step 2 again").unwrap();
		let again = commit(outside, &on_a, third, 2).await;
		let (uncommitted_digest, uncommitted_gen) = blob_key(&uncommitted.archive);
		assert!(
			!blobs
				.generations(space.workspace_id, uncommitted_digest)
				.contains(&uncommitted_gen)
		);
		let fourth = next_lease(outside, &repository, third).await;
		let (restored, _) = recover(outside, &on_b, fourth, 2).await;
		assert_eq!(restored.as_ref().map(|record| record.id), Some(again.id));
	})
	.await;
}

#[tokio::test]
async fn a_lowered_quota_still_rejects_an_unchanged_tree() {
	let disk = tempfile::tempdir().unwrap();
	let (state, leases) = participants(1, Utc::now());
	let repository = Arc::new(MemoryRepository::new(state));
	let blobs = Arc::new(MemoryBlobStore::default());
	let generous = RunScratch::new(repository.clone(), disk.path(), blobs.clone(), 4096);
	let tighter = RunScratch::new(repository.clone(), disk.path(), blobs.clone(), 512);
	OutsideTx::test_root(async |outside| {
		let auth = leases[0];
		generous.mount(outside, auth, None).await.unwrap();
		let live = generous.volume(outside, auth).await.unwrap();
		fs::write(live.join("work"), vec![b'x'; 1024]).unwrap();
		commit(outside, &generous, auth, 1).await;
		assert!(matches!(
			tighter
				.checkpoint(outside, auth, 2, CheckpointPurpose::Step)
				.await,
			Err(SaveError::Refused(SaveFailureKind::QuotaExceeded {
				bytes: 1024,
				limit: 512,
				..
			}))
		));
	})
	.await;
}

#[tokio::test]
async fn insufficient_free_space_fails_as_storage_without_creating_a_pending_file() {
	let disk = tempfile::tempdir().unwrap();
	let (state, leases) = participants(1, Utc::now());
	let repository = Arc::new(MemoryRepository::new(state));
	let blobs = Arc::new(MemoryBlobStore::default());
	let store = RunScratch::new(repository.clone(), disk.path(), blobs.clone(), u64::MAX / 2);
	OutsideTx::test_root(async |outside| {
		let auth = leases[0];
		let space = store.access(outside, auth).await.unwrap().space;
		store.mount(outside, auth, None).await.unwrap();
		let live = store.volume(outside, auth).await.unwrap();
		fs::write(live.join("work"), "small").unwrap();
		let err = store
			.checkpoint(outside, auth, 1, CheckpointPurpose::Step)
			.await
			.unwrap_err();
		assert_eq!(err.kind(), SaveFailureKind::Storage);
		assert!(err.is_transient());
		assert_eq!(
			fs::read_dir(store.directory(space).join("archives"))
				.unwrap()
				.count(),
			0
		);
	})
	.await;
}

/// A BlobStore wrapper that can inject delete failures or run a hook when PUT completes.
struct HookedBlobs {
	inner: Arc<MemoryBlobStore>,
	fail_deletes: AtomicBool,
	on_put: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

#[async_trait]
impl BlobStore for HookedBlobs {
	async fn put_if_absent(
		&self,
		ws: aidash_domain::WorkspaceId,
		digest: Digest,
		size: u64,
		input: aidash_application::ports::blob_store::BlobReader,
	) -> Result<aidash_application::ports::blob_store::PutResult> {
		self.inner.put_if_absent(ws, digest, size, input).await
	}
	async fn get(
		&self,
		ws: aidash_domain::WorkspaceId,
		digest: Digest,
		range: Option<std::ops::Range<u64>>,
	) -> Result<Option<aidash_application::ports::blob_store::BlobReader>> {
		self.inner.get(ws, digest, range).await
	}
	async fn exists(&self, ws: aidash_domain::WorkspaceId, digest: Digest) -> Result<bool> {
		self.inner.exists(ws, digest).await
	}
	async fn delete(&self, ws: aidash_domain::WorkspaceId, digest: Digest) -> Result<()> {
		self.inner.delete(ws, digest).await
	}
	async fn delete_workspace(&self, ws: aidash_domain::WorkspaceId) -> Result<()> {
		self.inner.delete_workspace(ws).await
	}
	async fn put_if_absent_at(
		&self,
		io: aidash_application::ports::blob_store::OutsideIo<'_>,
		ws: aidash_domain::WorkspaceId,
		digest: Digest,
		size: u64,
		generation: StorageGeneration,
		input: aidash_application::ports::blob_store::BlobReader,
	) -> Result<aidash_application::ports::blob_store::PutResult> {
		let result = self
			.inner
			.put_if_absent_at(io, ws, digest, size, generation, input)
			.await;
		if let Some(hook) = self.on_put.lock().unwrap().take() {
			hook();
		}
		result
	}
	async fn get_at(
		&self,
		io: aidash_application::ports::blob_store::OutsideIo<'_>,
		ws: aidash_domain::WorkspaceId,
		digest: Digest,
		generation: StorageGeneration,
		range: Option<std::ops::Range<u64>>,
	) -> Result<Option<aidash_application::ports::blob_store::BlobReader>> {
		self.inner.get_at(io, ws, digest, generation, range).await
	}
	async fn exists_at(
		&self,
		io: aidash_application::ports::blob_store::OutsideIo<'_>,
		ws: aidash_domain::WorkspaceId,
		digest: Digest,
		generation: StorageGeneration,
	) -> Result<bool> {
		self.inner.exists_at(io, ws, digest, generation).await
	}
	async fn delete_at(
		&self,
		io: aidash_application::ports::blob_store::OutsideIo<'_>,
		ws: aidash_domain::WorkspaceId,
		digest: Digest,
		generation: StorageGeneration,
	) -> Result<()> {
		if self.fail_deletes.load(Ordering::SeqCst) {
			return Err(Error::Unavailable("delete outage".into()));
		}
		self.inner.delete_at(io, ws, digest, generation).await
	}
	async fn stage_stream_at(
		&self,
		io: aidash_application::ports::blob_store::OutsideIo<'_>,
		ws: aidash_domain::WorkspaceId,
		input: aidash_application::ports::blob_store::BlobReader,
	) -> Result<aidash_application::ports::blob_store::StagedBlob> {
		self.inner.stage_stream_at(io, ws, input).await
	}
	async fn publish_staged_at(
		&self,
		io: aidash_application::ports::blob_store::OutsideIo<'_>,
		staged: aidash_application::ports::blob_store::StagedBlob,
		generation: StorageGeneration,
	) -> Result<aidash_application::ports::blob_store::PutResult> {
		self.inner.publish_staged_at(io, staged, generation).await
	}
	async fn abort_staged_at(
		&self,
		io: aidash_application::ports::blob_store::OutsideIo<'_>,
		staged: aidash_application::ports::blob_store::StagedBlob,
	) -> Result<()> {
		self.inner.abort_staged_at(io, staged).await
	}
}

#[tokio::test]
async fn failed_loose_delete_refuses_new_upload_and_ended_run_cleans_up_in_flight_put() {
	let disk = tempfile::tempdir().unwrap();
	let now = Utc::now();
	let (state, leases) = participants(1, now);
	let repository = Arc::new(MemoryRepository::new(state));
	let inner = Arc::new(MemoryBlobStore::default());
	let hooked = Arc::new(HookedBlobs {
		inner: inner.clone(),
		fail_deletes: AtomicBool::new(false),
		on_put: std::sync::Mutex::new(None),
	});
	let store = RunScratch::new(repository.clone(), disk.path(), hooked.clone(), QUOTA);
	OutsideTx::test_root(async |outside| {
		let auth = leases[0];
		let space = store.access(outside, auth).await.unwrap().space;
		store.mount(outside, auth, None).await.unwrap();
		let live = store.volume(outside, auth).await.unwrap();
		fs::write(live.join("work"), "v1").unwrap();
		commit(outside, &store, auth, 1).await;
		fs::write(live.join("work"), "v2").unwrap();
		commit(outside, &store, auth, 2).await;
		fs::write(live.join("work"), "v3").unwrap();
		commit(outside, &store, auth, 3).await;
		// v1 is now in `loose`. Blocking deletes must stop v4 from uploading and growing loose.
		hooked.fail_deletes.store(true, Ordering::SeqCst);
		fs::write(live.join("work"), "v4").unwrap();
		let loose_before = ledger(&repository, space).loose().to_vec();
		assert_eq!(loose_before.len(), 1);
		let err = store
			.checkpoint(outside, auth, 4, CheckpointPurpose::Step)
			.await
			.unwrap_err();
		assert_eq!(err.kind(), SaveFailureKind::Storage);
		assert_eq!(ledger(&repository, space).loose(), loose_before.as_slice());

		// Re-enable deletes, and simulate the lease expiring while v4's PUT completes
		// (while the ledger still lists v4, as in the purge/forget_scratch window).
		hooked.fail_deletes.store(false, Ordering::SeqCst);
		let repo_for_hook = repository.clone();
		*hooked.on_put.lock().unwrap() = Some(Box::new(move || {
			repo_for_hook.set_time(now + chrono::Duration::hours(2));
		}));
		let refused = store
			.checkpoint(outside, auth, 4, CheckpointPurpose::Step)
			.await;
		assert!(refused.is_err());
		// The late-completing v4 upload was deleted immediately because admission ended.
		let staged = ledger(&repository, space).loose().to_vec();
		assert_eq!(staged.len(), 1);
		let (digest, generation) = blob_key(&staged[0]);
		assert!(
			!inner
				.generations(space.workspace_id, digest)
				.contains(&generation)
		);
	})
	.await;
}
