use super::*;
use aidash_application::test_support::{MemoryRepository, participants};
use aidash_domain::task::Leave;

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
			let run = state
				.task_mut(auth.task_id)?
				.runs
				.get_mut(&auth.run_id)
				.unwrap();
			Ok(run.checkpoint_scratch(&auth, archive.id, steps, &archive.sha256, now)?)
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
			let original = commit(outside, &store, auth, 1).await;
			fs::write(live.join("work"), "newer").unwrap();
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
					let run = state
						.task_mut(auth.task_id)?
						.runs
						.get_mut(&auth.run_id)
						.unwrap();
					Ok(run.restore_scratch(
						&auth,
						3,
						copies.iter().map(|(c, d)| (c, d.as_str())),
						now,
					)?)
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
async fn takeover_preserves_live_work_but_fences_the_old_mount_and_worker() {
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
			fs::write(live.join("work"), "survived").unwrap();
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
			assert!(matches!(
				store.inspect(outside, next).await.unwrap(),
				Volume::Present
			));
			let recovered = store.volume(outside, next).await.unwrap();
			assert_ne!(live, recovered);
			assert!(!live.exists());
			assert_eq!(
				fs::read_to_string(recovered.join("work")).unwrap(),
				"survived"
			);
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
