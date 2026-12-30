use super::super::tests::machines::Rig;
use super::{StoredTree, fold, sized};
use crate::apps::execution::test_database::{DatabaseFixture, database};
use crate::database::fixture::PoolFixture as _;
use aidash_application::ports::capabilities::execution_pod::{
	ExecutionPodError, ExecutionPodErrorCode, FileManifestRequest, FileReadRequest,
	FileSearchRequest,
};
use aidash_domain::{capabilities::Digest, scratch::space_base::SpaceBaseManifest};
use sha2::{Digest as _, Sha256};

#[rstest::rstest]
#[tokio::test]
async fn stored_manifest_keeps_files_missing_from_the_catalogue(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = Rig::new(&db, None).await;
	let blobs = rig.store.capabilities.blob_store().await.unwrap();
	// Keep both the manifest and the bytes, but omit the core_blobs row.
	let bytes = b"needle".to_vec();
	let digest = Digest::from_bytes(Sha256::digest(&bytes).into());
	blobs
		.put_if_absent(
			"acme",
			digest,
			bytes.len() as u64,
			Box::pin(std::io::Cursor::new(bytes)),
		)
		.await
		.unwrap();
	let manifest = SpaceBaseManifest::new([("docs/a.txt".to_owned(), digest)].into()).unwrap();
	let (version, size) =
		aidash_application::scratch::space_base::put_manifest(blobs.as_ref(), "acme", &manifest)
			.await
			.unwrap();
	let files = fold::load_base(&rig.store, "acme", &version.to_string(), size)
		.await
		.unwrap();
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	let entries = sized(&mut *tx, "acme", files).await.unwrap();
	tx.commit().await.unwrap();
	let tree = StoredTree::from_catalogue(blobs, "acme", entries);

	for (root, present) in [("docs", true), ("absent", false)] {
		let check = |error: ExecutionPodError| {
			if present {
				assert!(
					matches!(
						error,
						ExecutionPodError::Transport(aidash_application::Error::Unavailable(_))
					),
					"{error:?}"
				);
			} else {
				assert!(
					matches!(
						error,
						ExecutionPodError::Remote {
							code: ExecutionPodErrorCode::FileNotFound,
							..
						}
					),
					"{error:?}"
				);
			}
		};
		check(
			tree.file_read(&FileReadRequest {
				scratch_space_id: rig.space.to_string(),
				path: format!("{root}/a.txt"),
				offset: None,
				limit: 64,
			})
			.await
			.unwrap_err(),
		);
		check(
			tree.file_search(&FileSearchRequest {
				scratch_space_id: rig.space.to_string(),
				path: Some(root.into()),
				pattern: "needle".into(),
				glob: None,
				regex: false,
				max_results: 1,
				after: None,
				seconds: 5,
			})
			.await
			.unwrap_err(),
		);
		for missing_ok in [false, true] {
			let listed = tree
				.file_manifest(&FileManifestRequest {
					scratch_space_id: rig.space.to_string(),
					root: root.into(),
					missing_ok,
					ignore_files: vec![],
					exclude: vec![],
					include: vec![],
					max_files: None,
					after: None,
				})
				.await;
			if missing_ok && !present {
				assert!(listed.unwrap().files.is_empty());
			} else {
				check(listed.unwrap_err());
			}
		}
	}
}
