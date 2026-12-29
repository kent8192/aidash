use super::*;
use crate::{ports::blob_store::memory::MemoryBlobStore, test_support::participants};
use aidash_domain::{
	NoteContent,
	identity::Principal,
	memory::{SourceItem, SourceKind, lookup::Lookup},
};

#[tokio::test]
async fn replacement_writer_fences_old_chunks_and_file_withdrawal_hides_all_dependent_notes() {
	OutsideTx::test_root(async |outside| {
		let start = DateTime::UNIX_EPOCH;
		let (mut state, _) = participants(1, start);
		let owner = state.workspace.owner_identity_id;
		let upload = state
			.create_upload(
				owner,
				NewUpload {
					file_name: "book.md".into(),
					media_type: "text/markdown".into(),
					total_bytes: 3,
					expires_at: start + Duration::hours(1),
				},
				start,
			)
			.unwrap();
		let store = Arc::new(MemoryBlobStore::default());
		let lease = Duration::minutes(1);
		let stale = state.begin_patch(owner, upload, 0, lease, start).unwrap();
		assert!(state.begin_patch(owner, upload, 0, lease, start).is_err());
		let now = start + lease;
		let live = state.begin_patch(owner, upload, 0, lease, now).unwrap();
		let old = stale
			.store(outside, store.clone(), Box::pin(&b"ab"[..]))
			.await
			.unwrap();
		assert!(state.finish_patch(&old, now).is_err());
		let first = live
			.store(outside, store.clone(), Box::pin(&b"ab"[..]))
			.await
			.unwrap();
		assert_eq!(state.finish_patch(&first, now).unwrap(), 2);
		old.discard(outside, store.as_ref()).await.unwrap();
		assert!(state.begin_patch(owner, upload, 0, lease, now).is_err());
		let last = state
			.begin_patch(owner, upload, 2, lease, now)
			.unwrap()
			.store(outside, store.clone(), Box::pin(&b"c"[..]))
			.await
			.unwrap();
		assert_eq!(state.finish_patch(&last, now).unwrap(), 3);
		let unused = state.reap_uploads(now);
		assert_eq!(unused.len(), 2);
		assert!(state.reap_uploads(now).is_empty());
		for part in unused {
			store
				.delete_generation(outside, state.workspace.id, part.digest, part.generation)
				.await
				.unwrap();
		}
		let status = state.upload_status(owner, upload).unwrap();
		let (whole, _) = status.completed.as_ref().unwrap();
		assert_eq!(status.storage_key(), whole.storage_key());
		assert!(
			store
				.verify_generation(
					outside,
					state.workspace.id,
					whole.digest,
					whole.generation,
					3
				)
				.await
				.unwrap()
		);
		let path = "ocr/books/book.md";
		let original = state.publish_file(owner, upload, path, None, now).unwrap();
		assert_eq!(
			original.content.sha256,
			"ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
		);
		let latest = state
			.publish_file(owner, upload, path, Some(1), now)
			.unwrap();
		assert_eq!(latest.version, 2);
		assert!(
			state
				.publish_file(owner, upload, path, Some(1), now)
				.is_err()
		);
		let actor = Principal::Person(owner);
		for source in [Some(1), Some(2), None] {
			let item = source.map(|version| SourceItem {
				kind: SourceKind::WorkspaceFile,
				id: original.id.get(),
				version,
			});
			state
				.create_note(
					actor,
					NoteContent {
						title: "Book".into(),
						body: "Page".into(),
						tags: Default::default(),
					},
					item,
					now,
				)
				.unwrap();
		}
		let cached = state.memory_lookup(actor, &Lookup::default(), now).unwrap();
		assert_eq!(cached.notes.len(), 3);
		state.delete_file(owner, original.id, now).unwrap();
		for version in [1, 2] {
			assert!(state.file_version(owner, original.id, version).is_err());
		}
		assert_eq!(
			state
				.recheck_lookup(actor, cached, now)
				.unwrap()
				.notes
				.len(),
			1
		);
		assert_eq!(
			state
				.memory_lookup(actor, &Lookup::default(), now)
				.unwrap()
				.notes
				.len(),
			1
		);
	})
	.await;
}
