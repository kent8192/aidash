use super::*;
use crate::ports::{
	blob_store::{
		BlobReader, BlobStore, OutsideIo, PutResult, StagedBlob, StorageGeneration,
		memory::MemoryBlobStore,
	},
	capabilities::execution_pod::{
		FileManifestRequest, FileReadRequest, FileSearchRequest, SearchPosition,
	},
};
use aidash_domain::capabilities::faults::{PodFault, RunnerAnswer};
use sha2::{Digest as _, Sha256};

async fn tree(files: &[(&str, &str)]) -> StoredTree {
	let files: Vec<_> = files
		.iter()
		.map(|(path, text)| (*path, text.as_bytes()))
		.collect();
	let (blobs, stored) = store(&files).await;
	StoredTree::new(blobs, "tenant", stored)
}

async fn store(files: &[(&str, &[u8])]) -> (Arc<MemoryBlobStore>, BTreeMap<String, StoredFile>) {
	let blobs = Arc::new(MemoryBlobStore::default());
	let mut stored = BTreeMap::new();
	for (path, text) in files {
		let digest = Digest::from_bytes(Sha256::digest(text).into());
		blobs
			.put_if_absent(
				"tenant",
				digest,
				text.len() as u64,
				Box::pin(std::io::Cursor::new(text.to_vec())),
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
	(blobs, stored)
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

#[rstest::rstest]
#[case::default_offset(None)]
#[case::explicit_offset(Some(0))]
#[tokio::test]
async fn a_missing_stored_file_gives_the_agent_the_runner_answer(#[case] offset: Option<u64>) {
	let tree = tree(&[]).await;
	let request = FileReadRequest {
		scratch_space_id: "space".into(),
		path: "missing.txt".into(),
		offset,
		limit: 65_536,
	};

	let error = tree.file_read(&request).await.unwrap_err();
	let refusal = crate::capabilities::pod::tool_error(error);
	assert!(matches!(
		refusal.pod_fault(),
		Some(PodFault::Runner {
			answer: RunnerAnswer::FileNotFound,
			..
		})
	));
}

#[tokio::test]
async fn invalid_paths_and_missing_blob_data_are_distinct_from_an_absent_file() {
	let (_, stored) = store(&[("dir/file.txt", b"content")]).await;
	let tree = StoredTree::new(Arc::new(MemoryBlobStore::default()), "tenant", stored);
	for (path, expected) in [
		("dir", ExecutionPodErrorCode::InvalidPath),
		("dir/file.txt/child", ExecutionPodErrorCode::InvalidPath),
		("dir/../file.txt", ExecutionPodErrorCode::InvalidPath),
		("dir/file.txt", ExecutionPodErrorCode::InvalidRequest),
	] {
		let result = tree
			.file_read(&FileReadRequest {
				scratch_space_id: "space".into(),
				path: path.into(),
				offset: None,
				limit: 65_536,
			})
			.await;
		let Err(ExecutionPodError::Remote { code, .. }) = result else {
			panic!("expected a file refusal for {path}");
		};
		assert_eq!(code, expected, "{path}");
	}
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
async fn a_search_checks_the_root_before_filtering_matches() {
	let empty = tree(&[]).await;
	let mut request = lines("needle", 5);
	assert!(
		empty
			.file_search(&request)
			.await
			.unwrap()
			.matches
			.is_empty()
	);

	let tree = tree(&[("docs/a.txt", "needle")]).await;
	request.path = Some("doc".into());
	assert!(matches!(
		tree.file_search(&request).await,
		Err(ExecutionPodError::Remote {
			code: ExecutionPodErrorCode::FileNotFound,
			..
		})
	));
	request.path = Some("docs".into());
	request.glob = Some("*.rs".into());
	assert!(tree.file_search(&request).await.unwrap().matches.is_empty());

	request.regex = true;
	request.pattern = "(".into();
	assert!(matches!(
		tree.file_search(&request).await,
		Err(ExecutionPodError::Remote {
			code: ExecutionPodErrorCode::InvalidRequest,
			..
		})
	));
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
	let mut request = FileManifestRequest {
		root: "nowhere".into(),
		..every_file()
	};
	let missing = tree.file_manifest(&request).await;
	request.missing_ok = true;
	let optional = tree.file_manifest(&request).await.unwrap();
	// Assert
	assert_eq!(listed.files.len(), 1);
	assert_eq!(listed.files[0].path, "backend/a.rs");
	assert!(listed.truncated);
	assert!(matches!(
		missing,
		Err(ExecutionPodError::Remote {
			code: ExecutionPodErrorCode::FileNotFound,
			..
		})
	));
	assert!(optional.files.is_empty());
	assert!(!optional.truncated);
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

fn every_file() -> FileManifestRequest {
	FileManifestRequest {
		scratch_space_id: "space".into(),
		root: ".".into(),
		ignore_files: vec![".gitignore".into()],
		include: vec![],
		exclude: vec![],
		max_files: None,
		after: None,
		missing_ok: false,
	}
}

#[tokio::test]
async fn a_listing_takes_a_bounded_number_of_ignore_rules() {
	let allowed = "x\n".repeat(IGNORE_RULES / 2);
	let two = [
		("a/.gitignore", allowed.as_str()),
		("a/x", ""),
		("b/.gitignore", allowed.as_str()),
		("b/y", ""),
	];
	let page = tree(&two).await.file_manifest(&every_file()).await.unwrap();
	assert_eq!(
		page.files
			.iter()
			.map(|f| f.path.as_str())
			.collect::<Vec<_>>(),
		["a/.gitignore", "b/.gitignore", "b/y"]
	);

	let mut three = two.to_vec();
	three.push(("c/.gitignore", "x\n"));
	let error = tree(&three)
		.await
		.file_manifest(&every_file())
		.await
		.unwrap_err();
	assert!(error.to_string().contains("10000 rules"), "{error}");
}

#[tokio::test(start_paused = true)]
async fn a_listing_ends_at_the_time_of_a_file_operation() {
	let paths: Vec<_> = (0..40).map(|n| format!("d{n}/.gitignore")).collect();
	let files: Vec<_> = paths
		.iter()
		.map(|path| (path.as_str(), b"x".as_slice()))
		.collect();
	let (blobs, stored) = store(&files).await;
	let slow = Slow(blobs, Duration::from_secs(1));
	let tree = StoredTree::new(Arc::new(slow), "tenant", stored);
	let error = tree.file_manifest(&every_file()).await.unwrap_err();
	assert!(matches!(
		error,
		ExecutionPodError::Remote {
			code: ExecutionPodErrorCode::FileTimeLimit,
			..
		}
	));
}

fn lines(pattern: &str, seconds: u64) -> FileSearchRequest {
	FileSearchRequest {
		scratch_space_id: "space".into(),
		pattern: pattern.into(),
		path: None,
		glob: None,
		regex: false,
		max_results: 3,
		after: None,
		seconds,
	}
}

/// A match counts only in a file that is text to its end, also when the rest
/// is one line too long to search and characters lie across two reads.
#[rstest::rstest]
#[case::text(&[], true)]
#[case::invalid(&[0xff], false)]
#[case::cut_character(&[0xe3, 0x81], false)]
#[case::binary(&[0], false)]
#[tokio::test]
async fn a_match_before_an_overlong_line_needs_the_whole_file_to_be_text(
	#[case] end: &[u8],
	#[case] found: bool,
) {
	let mut content = b"target\n".to_vec();
	content.extend("\u{3042}".repeat(500_000).as_bytes());
	content.extend(end);
	let (blobs, stored) = store(&[("a.log", &content)]).await;
	let tree = StoredTree::new(blobs, "tenant", stored);
	for _ in 0..2 {
		let page = tree.file_search(&lines("target", 60)).await.unwrap();
		assert_eq!(page.matches.len(), usize::from(found));
		assert_eq!(page.truncated, found, "the overlong line was not searched");
		assert!(page.next.is_none());
	}
}

/// How long the slow store takes for each 64 KiB.
const READ: std::time::Duration = std::time::Duration::from_millis(50);

struct Slow(Arc<MemoryBlobStore>, std::time::Duration);

struct SlowReader {
	inner: BlobReader,
	wait: std::pin::Pin<Box<tokio::time::Sleep>>,
	each: std::time::Duration,
}

impl tokio::io::AsyncRead for SlowReader {
	fn poll_read(
		mut self: std::pin::Pin<&mut Self>,
		cx: &mut std::task::Context<'_>,
		out: &mut tokio::io::ReadBuf<'_>,
	) -> std::task::Poll<std::io::Result<()>> {
		std::task::ready!(self.wait.as_mut().poll(cx));
		let next = tokio::time::Instant::now() + self.each;
		self.wait.as_mut().reset(next);
		self.inner.as_mut().poll_read(cx, out)
	}
}

#[async_trait::async_trait]
impl BlobStore for Slow {
	async fn put_if_absent(
		&self,
		_: &str,
		_: Digest,
		_: u64,
		_: BlobReader,
	) -> crate::Result<PutResult> {
		unreachable!("a stored tree is only read")
	}
	async fn get(
		&self,
		tenant: &str,
		digest: Digest,
		range: Option<std::ops::Range<u64>>,
	) -> crate::Result<Option<BlobReader>> {
		let inner = self.0.get(tenant, digest, range).await?;
		Ok(inner.map(|inner| -> BlobReader {
			Box::pin(SlowReader {
				inner,
				wait: Box::pin(tokio::time::sleep(self.1)),
				each: self.1,
			})
		}))
	}
	async fn exists(&self, _: &str, _: Digest) -> crate::Result<bool> {
		unreachable!("a stored tree is only read")
	}
	async fn delete(&self, _: &str, _: Digest) -> crate::Result<()> {
		unreachable!("a stored tree is only read")
	}
	async fn delete_tenant(&self, _: &str) -> crate::Result<()> {
		unreachable!("a stored tree is only read")
	}
	async fn put_if_absent_at(
		&self,
		_: OutsideIo<'_>,
		_: &str,
		_: Digest,
		_: u64,
		_: StorageGeneration,
		_: BlobReader,
	) -> crate::Result<PutResult> {
		unreachable!("a stored tree is only read")
	}
	async fn get_at(
		&self,
		_: OutsideIo<'_>,
		_: &str,
		_: Digest,
		_: StorageGeneration,
		_: Option<std::ops::Range<u64>>,
	) -> crate::Result<Option<BlobReader>> {
		unreachable!("a stored tree reads by digest")
	}
	async fn exists_at(
		&self,
		_: OutsideIo<'_>,
		_: &str,
		_: Digest,
		_: StorageGeneration,
	) -> crate::Result<bool> {
		unreachable!("a stored tree is only read")
	}
	async fn delete_at(
		&self,
		_: OutsideIo<'_>,
		_: &str,
		_: Digest,
		_: StorageGeneration,
	) -> crate::Result<()> {
		unreachable!("a stored tree is only read")
	}
	async fn stage_stream_at(
		&self,
		_: OutsideIo<'_>,
		_: &str,
		_: BlobReader,
	) -> crate::Result<StagedBlob> {
		unreachable!("a stored tree is only read")
	}
	async fn publish_staged_at(
		&self,
		_: OutsideIo<'_>,
		_: StagedBlob,
		_: StorageGeneration,
	) -> crate::Result<PutResult> {
		unreachable!("a stored tree is only read")
	}
	async fn abort_staged_at(&self, _: OutsideIo<'_>, _: StagedBlob) -> crate::Result<()> {
		unreachable!("a stored tree is only read")
	}
}

/// Checking and searching a log the store streams slowly takes many pages.
/// Each ends within its time, and together they give every match once.
#[tokio::test(start_paused = true)]
async fn a_slow_stored_stream_is_searched_page_by_page_within_the_time() {
	// About 3 MiB, one line in 4,000 matching, with an overlong line inside.
	let filler = format!("{}\n", "x".repeat(99));
	let mut content = String::new();
	let mut expected = Vec::new();
	for number in 1..=20_000_u64 {
		if number == 9_000 {
			content.push_str(&"y".repeat(1_100_000));
			content.push('\n');
		} else if number.is_multiple_of(4_000) {
			content.push_str("slow-stream-target\n");
			expected.push(("logs/a.log".to_owned(), number));
		} else {
			content.push_str(&filler);
		}
	}
	expected.push(("logs/b.log".to_owned(), 1));
	let (blobs, stored) = store(&[
		("logs/a.log", content.as_bytes()),
		("logs/b.log", b"slow-stream-target"),
	])
	.await;
	let mut request = lines("slow-stream-target", 1);
	let mut found = Vec::new();
	let mut pages = 0;
	loop {
		pages += 1;
		assert!(pages < 200, "the search makes progress");
		// Every page is a request of its own over a new tree.
		let tree = StoredTree::new(
			Arc::new(Slow(blobs.clone(), READ)),
			"tenant",
			stored.clone(),
		);
		let started = tokio::time::Instant::now();
		let page = tree.file_search(&request).await.unwrap();
		assert!(
			started.elapsed() <= std::time::Duration::from_millis(1_100),
			"page {pages} took {:?}",
			started.elapsed()
		);
		found.extend(
			page.matches
				.into_iter()
				.map(|found| (found.path, found.line)),
		);
		let Some(next) = page.next else {
			break;
		};
		assert!(page.truncated);
		request.after = Some(next);
	}
	assert!(pages > 5, "the file does not fit one page");
	assert_eq!(found, expected);
}

/// A store that answers nothing within the time is an error, not a page that
/// ends where it began.
#[tokio::test(start_paused = true)]
async fn a_page_that_read_nothing_is_an_error() {
	let (blobs, stored) = store(&[("a.txt", b"target")]).await;
	let tree = StoredTree::new(Arc::new(Slow(blobs, READ * 200)), "tenant", stored);
	assert!(tree.file_search(&lines("target", 1)).await.is_err());
}
