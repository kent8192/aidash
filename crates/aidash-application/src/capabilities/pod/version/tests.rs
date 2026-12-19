use super::*;
use crate::ports::{
	blob_store::{BlobStore, memory::MemoryBlobStore},
	capabilities::execution_pod::{FileManifestRequest, FileReadRequest, FileSearchRequest},
};
use sha2::{Digest as _, Sha256};

async fn tree(files: &[(&str, &str)]) -> StoredTree {
	let blobs = Arc::new(MemoryBlobStore::default());
	let mut stored = BTreeMap::new();
	for (path, text) in files {
		let digest = Digest::from_bytes(Sha256::digest(text.as_bytes()).into());
		blobs
			.put_if_absent(
				"tenant",
				digest,
				text.len() as u64,
				Box::pin(std::io::Cursor::new(text.as_bytes().to_vec())),
			)
			.await
			.unwrap();
		stored.insert(
			(*path).to_owned(),
			StoredFile {
				digest,
				size: text.len() as u64,
			},
		);
	}
	StoredTree::new(blobs, "tenant", stored)
}

#[tokio::test]
async fn reads_a_range_of_a_stored_file() {
	// Arrange
	let tree = tree(&[("backend/main.rs", "fn main() {}\n")]).await;
	// Act
	let chunk = tree
		.file_read(&FileReadRequest {
			scratch_space_id: "space".into(),
			path: "backend/main.rs".into(),
			offset: Some(3),
			limit: 4,
		})
		.await
		.unwrap();
	// Assert
	assert_eq!(STANDARD.decode(chunk.data).unwrap(), b"main");
	assert_eq!(chunk.size, 13);
	assert!(!chunk.eof);
}

#[tokio::test]
async fn searches_lines_under_a_path_and_continues_after_the_last_match() {
	// Arrange
	let tree = tree(&[
		("backend/a.rs", "todo one\nnothing\ntodo two\n"),
		("frontend/b.ts", "todo three\n"),
	])
	.await;
	let mut request = FileSearchRequest {
		scratch_space_id: "space".into(),
		pattern: "todo".into(),
		path: Some("backend".into()),
		glob: None,
		regex: false,
		max_results: 1,
		after: None,
		seconds: 5,
	};
	// Act
	let first = tree.file_search(&request).await.unwrap();
	request.after = first.next.clone();
	let second = tree.file_search(&request).await.unwrap();
	// Assert
	assert_eq!(first.matches[0].line, 1);
	assert!(first.truncated);
	assert_eq!(second.matches.len(), 1);
	assert_eq!(second.matches[0].line, 3);
	assert!(second.next.is_none());
}

#[tokio::test]
async fn lists_paths_under_a_root_and_refuses_writes() {
	// Arrange
	let tree = tree(&[
		("backend/a.rs", "a"),
		("backend/b.rs", "b"),
		("docs/c.md", "c"),
	])
	.await;
	// Act
	let listed = tree
		.file_manifest(&FileManifestRequest {
			scratch_space_id: "space".into(),
			root: "backend".into(),
			ignore_files: vec![],
			include: vec![],
			exclude: vec![],
			max_files: Some(1),
			after: None,
			missing_ok: false,
		})
		.await
		.unwrap();
	let missing = tree
		.file_manifest(&FileManifestRequest {
			scratch_space_id: "space".into(),
			root: "nowhere".into(),
			ignore_files: vec![],
			include: vec![],
			exclude: vec![],
			max_files: None,
			after: None,
			missing_ok: false,
		})
		.await;
	// Assert
	assert_eq!(listed.files.len(), 1);
	assert_eq!(listed.files[0].path, "backend/a.rs");
	assert!(listed.truncated);
	assert!(missing.is_err());
}

#[tokio::test]
async fn stored_search_resumes_in_component_order_and_scans_large_text() {
	let log = "0123456789".repeat(80) + "\n";
	let large = log.repeat(6000) + "foobar\n";
	let tree = tree(&[
		("a/y.c", "foobar"),
		("a.c", &large),
		("b.h", "foobar"),
		("c.rs", "foobar"),
	])
	.await;
	let mut request = FileSearchRequest {
		scratch_space_id: "space".into(),
		pattern: "foo(?=bar)".into(),
		regex: true,
		path: None,
		glob: Some("*.[ch]".into()),
		max_results: 1,
		after: Some(SearchPosition {
			path: "a/y.c".into(),
			line: 1,
		}),
		seconds: 10,
	};
	let page = tree.file_search(&request).await.unwrap();
	assert_eq!(page.matches[0].path, "a.c");
	assert_eq!(page.matches[0].line, 6001);
	request.after = page.next;
	let page = tree.file_search(&request).await.unwrap();
	assert_eq!(page.matches[0].path, "b.h");
	assert!(!page.truncated);
}

#[tokio::test]
async fn manifest_resumes_after_root_files_with_nested_ignore_rules() {
	let tree = tree(&[
		("b.txt", ""),
		("a/.gitignore", "*.tmp\n!keep.tmp\n"),
		("a/keep.tmp", ""),
		("a/drop.tmp", ""),
		("a/file.txt", ""),
		(".gitignore", "generated/\n"),
		("generated/out", ""),
	])
	.await;
	let page = tree
		.file_manifest(&FileManifestRequest {
			scratch_space_id: "space".into(),
			root: ".".into(),
			ignore_files: vec![".gitignore".into()],
			include: vec![],
			exclude: vec![],
			max_files: None,
			after: Some("b.txt".into()),
			missing_ok: false,
		})
		.await
		.unwrap();
	assert_eq!(
		page.files
			.iter()
			.map(|f| f.path.as_str())
			.collect::<Vec<_>>(),
		["a/.gitignore", "a/file.txt", "a/keep.tmp"]
	);
}
