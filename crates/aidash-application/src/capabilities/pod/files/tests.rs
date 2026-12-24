use super::*;
use crate::capabilities::pod::tests::{Runtime, context};
use crate::ports::capabilities::execution_pod::{FileSearchResult, SearchPosition};
use aidash_domain::capabilities::files::ScratchScope;
use std::sync::Arc;

fn scratch_read(path: &str, offset: Option<u64>, max_bytes: Option<usize>) -> ScratchRead {
	ScratchRead {
		representation: None,
		expected_digest: None,
		path: path.into(),
		offset,
		max_bytes,
		page: None,
		task: None,
	}
}

async fn snapshot_file(context: &PodContext, path: &str) -> Result<ManifestFile> {
	crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| super::snapshot_file(outside, context, path).await,
	))
	.await
}
async fn read(context: &PodContext, input: ScratchRead, read_bytes: usize) -> Result<Value> {
	crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| super::read(outside, context, input, read_bytes).await,
	))
	.await
}
async fn search(
	context: &PodContext,
	input: ScratchSearch,
	limits: crate::ports::capabilities::files::Limits,
) -> Result<Value> {
	crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| super::search(outside, context, input, limits).await,
	))
	.await
}
async fn write(
	context: &PodContext,
	run_id: &str,
	path: &str,
	bytes: &[u8],
	mode: Option<u32>,
) -> Result<Written> {
	crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| super::write(outside, context, run_id, path, bytes, mode).await,
	))
	.await
}
async fn patch(
	context: &PodContext,
	run_id: &str,
	patch: String,
	dispatch: PatchDispatch,
) -> Result<PatchOutcome> {
	crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| super::patch(outside, context, run_id, patch, dispatch).await,
	))
	.await
}

fn applied(outcome: PatchOutcome) -> Value {
	match outcome {
		PatchOutcome::Applied(value) => value,
		PatchOutcome::Unsettled(end) => panic!("the patch was not answered: {end:?}"),
	}
}

async fn manifest_page(
	context: &PodContext,
	request: &FileManifestRequest,
) -> Result<FileManifestResult> {
	crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| super::manifest_page(outside, context, request).await,
	))
	.await
}

#[tokio::test]
async fn a_snapshot_rejects_empty_and_nonempty_directories_as_invalid() {
	let runtime = Arc::new(Runtime {
		empty_directories: ["empty".into()].into(),
		..Runtime::default()
	});
	runtime.file("reports/report.txt", b"report");
	runtime.directories.lock().unwrap().insert("empty".into());
	let context = context(runtime);
	for path in ["empty", "reports"] {
		let result = snapshot_file(&context, path).await;
		assert!(
			matches!(&result, Err(Error::Invalid(message)) if *message == format!("{path} is not a regular Scratch Space file")),
			"{path}: {result:?}"
		);
	}
}

#[tokio::test]
async fn a_read_stops_before_a_cut_character_and_continues_from_there() {
	let runtime = Arc::new(Runtime::default());
	runtime.file("notes/é.txt", "abé".as_bytes());
	let context = context(runtime.clone());
	let first = read(&context, scratch_read("notes/é.txt", None, Some(3)), 16)
		.await
		.unwrap();
	assert_eq!(first["content"], "ab");
	assert_eq!(first["next_offset"], 2);
	assert_eq!(first["truncated"], true);
	let rest = read(&context, scratch_read("notes/é.txt", Some(3), None), 16)
		.await
		.unwrap();
	assert_eq!(rest["content"], "é");
	assert_eq!(rest["input_correction"]["used"], 2);
	assert_eq!(rest["truncated"], false);
	assert!(rest["next_offset"].is_null());
}

#[tokio::test]
async fn a_read_larger_than_the_runs_most_returns_its_most_and_where_to_continue() {
	// #1168 decision 9: the Run's window decides the most; asking for more is
	// not refused, and the result says where the rest starts.
	let runtime = Arc::new(Runtime::default());
	runtime.file("book.txt", &[b'x'; 40]);
	let context = context(runtime.clone());
	let page = read(&context, scratch_read("book.txt", None, Some(1 << 20)), 16)
		.await
		.unwrap();
	assert_eq!(page["content"].as_str().unwrap().len(), 16);
	assert_eq!(page["next_offset"], 16);
	assert_eq!(page["truncated"], true);
}

#[tokio::test]
async fn a_read_outside_the_scratch_space_is_refused_before_the_runner() {
	let runtime = Arc::new(Runtime::default());
	let context = context(runtime.clone());
	for path in ["../etc/passwd", "/etc/passwd", "a//b"] {
		assert!(matches!(
			read(&context, scratch_read(path, None, None), 16).await,
			Err(Error::Invalid(_)) | Err(Error::Domain(_))
		));
	}
	assert!(runtime.calls().is_empty());
}

#[tokio::test]
async fn a_stopped_pod_is_started_once_and_the_read_repeated() {
	let runtime = Arc::new(Runtime::default());
	runtime.file("a.txt", b"hello");
	*runtime.unavailable.lock().unwrap() = 1;
	let context = context(runtime.clone());
	let result = read(&context, scratch_read("a.txt", None, None), 16)
		.await
		.unwrap();
	assert_eq!(result["content"], "hello");
	assert_eq!(runtime.calls(), ["file_read", "ensure", "file_read"]);
}

#[tokio::test]
async fn a_manifest_refused_again_after_ensure_ends_the_call() {
	let runtime = Arc::new(Runtime::default());
	let pod = context(runtime.clone());
	for (refusal, fault) in [
		(&runtime.stale, PodFault::TaskPodPlacementChanged),
		(&runtime.unavailable, PodFault::TaskPodStopped),
	] {
		*refusal.lock().unwrap() = 2;
		let result = snapshot_file(&pod, "catalog.txt").await;
		assert!(
			matches!(&result, Err(error) if error.pod_fault() == Some(&fault)),
			"{result:?}"
		);
	}
	assert_eq!(
		runtime.calls(),
		["file_manifest", "ensure", "file_manifest"].repeat(2)
	);
}

#[tokio::test]
async fn a_refused_manifest_page_keeps_its_cursor_and_selectors() {
	let runtime = Arc::new(Runtime::default());
	let pod = context(runtime.clone());
	let page = FileManifestRequest {
		scratch_space_id: pod.scratch_space_id().into(),
		root: ".".into(),
		ignore_files: vec![".gitignore".into()],
		include: vec!["*.txt".into()],
		exclude: vec![],
		max_files: Some(1),
		after: Some("a.txt".into()),
		missing_ok: true,
	};
	runtime.file("a.txt", b"first");
	runtime.file("b.txt", b"next");
	*runtime.stale.lock().unwrap() = 1;
	let result = manifest_page(&pod, &page).await.unwrap();
	assert_eq!(result.files[0].path, "b.txt");
	assert_eq!(
		runtime.manifests.lock().unwrap().as_slice(),
		std::slice::from_ref(&page)
	);
}

#[tokio::test]
async fn a_manifest_waits_for_a_real_pod_admission_outage() {
	use crate::ports::capabilities::execution_pod::PodOutage;
	let runtime = Arc::new(Runtime::default());
	let pod = context(runtime.clone());
	*runtime.unavailable.lock().unwrap() = 1;
	*runtime.ensure_error.lock().unwrap() = Some(ExecutionPodError::Remote {
		code: ExecutionPodErrorCode::PodUnavailable,
		message: "Pod startup is pending".into(),
		call: None,
	});
	let result = snapshot_file(&pod, "catalog.txt").await;
	assert!(matches!(result, Err(Error::Port(source)) if source.is::<PodOutage>()));
	assert_eq!(runtime.calls(), ["file_manifest", "ensure"]);
}

fn limits(search_bytes: usize) -> crate::ports::capabilities::files::Limits {
	crate::ports::capabilities::files::Limits {
		read_bytes: 16 << 10,
		search_bytes,
		search_seconds: 5,
	}
}

fn line_search(limit: Option<usize>, cursor: Option<String>) -> ScratchSearch {
	ScratchSearch {
		query: "fn main".into(),
		mode: SearchMode::Literal,
		scope: ScratchScope::Scratch,
		path: Some("src".into()),
		glob: Some("*.rs".into()),
		cursor,
		limit,
		task: None,
	}
}

#[rstest::rstest]
#[case::literal(SearchMode::Literal)]
#[case::regex(SearchMode::Regex)]
#[tokio::test]
async fn a_line_search_refused_again_after_ensure_ends_the_call(#[case] mode: SearchMode) {
	let runtime = Arc::new(Runtime::default());
	*runtime.unavailable.lock().unwrap() = 2;
	let pod = context(runtime.clone());
	let mut input = line_search(None, None);
	input.mode = mode;

	let result = search(&pod, input, limits(32_768)).await;
	assert!(
		matches!(&result, Err(error) if error.pod_fault() == Some(&PodFault::TaskPodStopped)),
		"{result:?}"
	);
	assert_eq!(runtime.calls(), ["file_search", "ensure", "file_search"]);
}

#[tokio::test]
async fn a_line_search_runs_one_slice_and_keeps_the_runners_matches() {
	let runtime = Arc::new(Runtime::default());
	*runtime.search.lock().unwrap() = Some(FileSearchResult {
		matches: vec![crate::ports::capabilities::execution_pod::FileMatch {
			path: "src/main.rs".into(),
			line: 3,
			text: "fn main() {}".into(),
			truncated: true,
		}],
		truncated: false,
		next: Some(SearchPosition {
			path: "src/main.rs".into(),
			line: 9,
		}),
	});
	let context = context(runtime.clone());
	// A page holds at most the Runner's page of matches.
	let result = search(
		&context,
		line_search(Some(SEARCH_RESULTS + 1), None),
		limits(32_768),
	)
	.await
	.unwrap();
	assert_eq!(result["input_correction"]["used"], SEARCH_RESULTS);
	let request = runtime.searches.lock().unwrap()[0].clone();
	assert_eq!(request.max_results as usize, SEARCH_RESULTS);
	assert_eq!(request.seconds, 5);
	assert_eq!(request.after, None);
	// Strict model outputs send an omitted cursor as "": the first page.
	search(
		&context,
		line_search(Some(SEARCH_RESULTS + 1), Some(String::new())),
		limits(32_768),
	)
	.await
	.unwrap();
	assert_eq!(runtime.searches.lock().unwrap()[1].after, None);
	runtime.searches.lock().unwrap().remove(1);
	assert!(!request.regex);
	assert_eq!(request.path.as_deref(), Some("src"));
	assert_eq!(result["matches"][0]["path"], "src/main.rs");
	assert_eq!(result["matches"][0]["location"]["line"], 3);
	assert_eq!(result["matches"][0]["truncated"], true);
	// The slice ended, so the result says where the next one continues.
	assert_eq!(result["truncated"], true);
	let cursor = result["next_cursor"].as_str().unwrap().to_owned();

	search(
		&context,
		line_search(Some(10), Some(cursor.clone())),
		limits(32_768),
	)
	.await
	.unwrap();
	let resumed = runtime.searches.lock().unwrap()[1].clone();
	assert_eq!(
		resumed.after,
		Some(SearchPosition {
			path: "src/main.rs".into(),
			line: 9
		})
	);
	// A cursor belongs to its query.
	let mut other = line_search(Some(10), Some(cursor));
	other.query = "fn other".into();
	assert!(matches!(
		search(&context, other, limits(32_768)).await,
		Err(error) if error.pod_fault() == Some(&PodFault::StaleCursor)
	));
}

#[tokio::test]
async fn line_matches_stop_at_the_page_bytes_and_continue_from_the_first_left_out() {
	let runtime = Arc::new(Runtime::default());
	*runtime.search.lock().unwrap() = Some(FileSearchResult {
		matches: (1..=50)
			.map(
				|line| crate::ports::capabilities::execution_pod::FileMatch {
					path: "big.txt".into(),
					line,
					text: "x".repeat(2000),
					truncated: false,
				},
			)
			.collect(),
		truncated: false,
		next: None,
	});
	let context = context(runtime.clone());
	let mut input = line_search(None, None);
	input.query = "x".into();
	let result = search(&context, input.clone(), limits(32_768))
		.await
		.unwrap();
	let matches = result["matches"].as_array().unwrap();
	assert!(!matches.is_empty() && matches.len() < 50);
	assert!(result["matches"].to_string().len() <= 32_768);
	assert_eq!(result["truncated"], true);
	let first_left = matches.len() as u64 + 1;
	input.cursor = result["next_cursor"].as_str().map(str::to_owned);
	search(&context, input, limits(32_768)).await.unwrap();
	assert_eq!(
		runtime.searches.lock().unwrap()[1].after,
		Some(SearchPosition {
			path: "big.txt".into(),
			line: first_left - 1
		})
	);
}

#[tokio::test]
async fn a_path_search_lists_matching_paths_from_the_manifest() {
	let runtime = Arc::new(Runtime::default());
	runtime.file("src/main.rs", b"x");
	runtime.file("src/lib.rs", b"y");
	runtime.file("README.md", b"z");
	let context = context(runtime.clone());
	let result = search(
		&context,
		ScratchSearch {
			query: String::new(),
			mode: SearchMode::Path,
			scope: ScratchScope::Scratch,
			path: None,
			glob: Some("src/*.rs".into()),
			cursor: None,
			limit: Some(1),
			task: None,
		},
		limits(32_768),
	)
	.await
	.unwrap();
	assert_eq!(result["matches"].as_array().unwrap().len(), 1);
	assert_eq!(result["truncated"], true);
	assert_eq!(
		runtime.manifests.lock().unwrap()[0].ignore_files,
		[".gitignore"]
	);
	// The cursor continues after the last path listed (#1168).
	let first = result["matches"][0]["path"].as_str().unwrap().to_owned();
	let rest = search(
		&context,
		ScratchSearch {
			query: String::new(),
			mode: SearchMode::Path,
			scope: ScratchScope::Scratch,
			path: None,
			glob: Some("src/*.rs".into()),
			cursor: result["next_cursor"].as_str().map(str::to_owned),
			limit: Some(1),
			task: None,
		},
		limits(32_768),
	)
	.await
	.unwrap();
	assert_eq!(
		runtime.manifests.lock().unwrap()[1].after,
		Some(first.clone())
	);
	let second = rest["matches"][0]["path"].as_str().unwrap();
	assert_ne!(second, first);
	assert!(second.starts_with("src/"));
	assert!(rest["next_cursor"].is_null(), "{rest}");
}

#[tokio::test]
async fn a_large_write_arrives_in_bounded_chunks_and_appears_only_at_the_end() {
	let runtime = Arc::new(Runtime::default());
	let context = context(runtime.clone());
	let bytes = vec![7_u8; CHUNK_BYTES + 5];
	let written = write(&context, "run", "out/data.bin", &bytes, None)
		.await
		.unwrap();
	assert!(matches!(written, Written::Whole(size) if size == bytes.len() as u64));
	let writes = runtime.writes.lock().unwrap().clone();
	assert_eq!(writes.len(), 2);
	assert_eq!((writes[0].offset, writes[0].final_chunk), (0, false));
	assert_eq!(
		(writes[1].offset, writes[1].final_chunk),
		(CHUNK_BYTES as u64, true)
	);
	assert_eq!(writes[1].run_id, "run");
}

#[tokio::test]
async fn an_empty_file_is_written_with_one_final_chunk() {
	let runtime = Arc::new(Runtime::default());
	let context = context(runtime.clone());
	write(&context, "run", "empty.txt", b"", None)
		.await
		.unwrap();
	let writes = runtime.writes.lock().unwrap().clone();
	assert_eq!(writes.len(), 1);
	assert!(writes[0].final_chunk);
}

/// A write the Runner stopped midway is not an error, which would say that nothing ran.
#[rstest::rstest]
#[case::helper_stopped("file_helper_failed", PodEnd::WriteHelperFailed { words: "words".into() })]
#[case::disk_full("scratch_disk_full", PodEnd::WriteDiskFull { words: "words".into() })]
#[tokio::test]
async fn a_write_the_runner_stopped_midway_is_not_answered_as_nothing_ran(
	#[case] code: &'static str,
	#[case] expected: PodEnd,
) {
	let runtime = Arc::new(Runtime::default());
	*runtime.write_refusal.lock().unwrap() = Some(code);
	let context = context(runtime.clone());
	let written = write(&context, "run", "out/data.bin", b"data", None).await;
	assert!(
		matches!(&written, Ok(Written::Unfinished(end)) if *end == expected),
		"{written:?}"
	);
	assert_eq!(runtime.calls(), ["file_write"]);
}

/// A refusal that follows a finished write cannot say that nothing ran (#2199).
#[test]
fn a_refusal_after_a_whole_write_is_answered_as_uncertain() {
	let receipt = after_write(Error::Conflict("IDEMPOTENCY_CONFLICT".into()), "key").unwrap();
	assert_eq!(receipt["status"], "uncertain", "{receipt}");
	// An error the harness records as `rejected`, though no repository refused it.
	let receipt = after_write(Error::Refused("quota".into()), "key").unwrap();
	assert_eq!(receipt["status"], "uncertain", "{receipt}");

	let lost = after_write(Error::Internal("the database is gone".into()), "key");
	assert!(matches!(lost, Err(Error::Internal(_))), "{lost:?}");
}

/// The first send of a claim on a known volume, with no storage hold.
fn first_dispatch() -> PatchDispatch {
	PatchDispatch {
		claim: uuid::Uuid::nil(),
		volume: VolumeIdentity {
			claim_uid: "volume-1".into(),
			clears: 0,
		},
		sent_before: false,
		held: None,
	}
}

#[tokio::test]
async fn a_patch_reaches_the_runner_with_the_run() {
	let runtime = Arc::new(Runtime::default());
	let context = context(runtime.clone());
	let result = patch(
		&context,
		"run",
		"*** Begin Patch\n*** Add File: a.txt\n+hello\n*** End Patch".into(),
		first_dispatch(),
	)
	.await
	.unwrap();
	assert_eq!(applied(result)["changed"], json!(["a.txt"]));
	assert_eq!(runtime.patches.lock().unwrap()[0].run_id, "run");
}

#[tokio::test]
async fn a_patch_whose_helper_failed_on_a_running_pod_is_never_repeated() {
	// The helper may have applied the patch before its exec dropped; a repeat could apply a
	// hunk that still matches a second time.
	let runtime = Arc::new(Runtime::default());
	*runtime.helper_failed.lock().unwrap() = true;
	let context = context(runtime.clone());
	let result = patch(
		&context,
		"run",
		"*** Begin Patch\n*** Add File: a.txt\n+hello\n*** End Patch".into(),
		first_dispatch(),
	)
	.await;
	assert!(
		matches!(
			result,
			Ok(PatchOutcome::Unsettled(PodEnd::PatchHelperFailed { .. }))
		),
		"a helper that failed midway leaves the outcome unknown"
	);
	assert_eq!(runtime.calls(), ["file_patch"]);
}

#[tokio::test]
async fn a_patch_to_a_replaced_pod_starts_the_new_placement_and_is_applied_once() {
	// #1376: the idle stop retired the Pod and the server placed a new generation. The
	// Runner adopts it only through an ensure, so the patch must not spin on the refusal.
	let runtime = Arc::new(Runtime::default());
	*runtime.stale.lock().unwrap() = 1;
	let context = context(runtime.clone());
	let result = patch(
		&context,
		"run",
		"*** Begin Patch\n*** Add File: a.txt\n+hello\n*** End Patch".into(),
		first_dispatch(),
	)
	.await
	.unwrap();
	assert_eq!(applied(result)["changed"], json!(["a.txt"]));
	assert_eq!(runtime.calls(), ["file_patch", "ensure", "file_patch"]);
	assert_eq!(runtime.patches.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_placement_still_stale_after_one_ensure_ends_the_call_for_the_agent() {
	let runtime = Arc::new(Runtime::default());
	*runtime.stale.lock().unwrap() = 2;
	let context = context(runtime.clone());
	let result = patch(
		&context,
		"run",
		"*** Begin Patch\n*** Add File: a.txt\n+hello\n*** End Patch".into(),
		first_dispatch(),
	)
	.await;
	// A refusal reaches the Agent as a tool answer; an outage would make the Run
	// retry the same stale placement without end.
	assert!(
		matches!(&result, Err(error) if error.pod_fault() == Some(&PodFault::TaskPodPlacementChanged)),
		"the stale placement is the Agent's answer"
	);
	assert_eq!(runtime.calls(), ["file_patch", "ensure", "file_patch"]);
	assert!(runtime.patches.lock().unwrap().is_empty());
}

/// The volume went with the Pod, so the ensure before the second send is refused in place
/// of the send. The answer is the one the send would have given (#2199).
#[rstest::rstest]
#[case::never_sent(false)]
#[case::sent_before(true)]
#[tokio::test]
async fn a_volume_lost_before_the_second_send_is_answered_like_one_lost_at_the_send(
	#[case] sent_before: bool,
) {
	let runtime = Arc::new(Runtime::default());
	*runtime.stale.lock().unwrap() = 1;
	*runtime.ensure_error.lock().unwrap() = Some(ExecutionPodError::Remote {
		code: ExecutionPodErrorCode::LayerGone,
		message: "Task Layer volume no longer exists".into(),
		call: None,
	});
	let context = context(runtime.clone());
	let result = patch(
		&context,
		"run",
		"*** Begin Patch\n*** Add File: a.txt\n+hello\n*** End Patch".into(),
		PatchDispatch {
			sent_before,
			..first_dispatch()
		},
	)
	.await;
	if sent_before {
		assert!(
			matches!(
				result,
				Ok(PatchOutcome::Unsettled(PodEnd::VolumeChangedAfterPatch))
			),
			"the outcome of the first dispatch is unknown"
		);
	} else {
		assert!(
			matches!(&result, Err(error) if error.pod_fault() == Some(&PodFault::VolumeChangedBeforePatch)),
			"nothing was sent, and the volume is gone"
		);
	}
	assert_eq!(runtime.calls(), ["file_patch", "ensure"]);
}

/// An earlier dispatch may have applied the patch, so this dispatch's refusal cannot say
/// that nothing ran (#2188).
#[tokio::test]
async fn a_refused_repeat_of_a_sent_patch_is_not_answered_as_nothing_ran() {
	let runtime = Arc::new(Runtime::default());
	*runtime.stale.lock().unwrap() = 2;
	let context = context(runtime.clone());
	let result = patch(
		&context,
		"run",
		"*** Begin Patch\n*** Add File: a.txt\n+hello\n*** End Patch".into(),
		PatchDispatch {
			sent_before: true,
			..first_dispatch()
		},
	)
	.await;
	assert!(
		matches!(
			result,
			Ok(PatchOutcome::Unsettled(PodEnd::ResultWithheld { .. }))
		),
		"the outcome of the first dispatch is unknown"
	);
}

#[tokio::test]
async fn a_patch_naming_a_path_outside_the_scratch_space_is_refused_before_the_runner() {
	let runtime = Arc::new(Runtime::default());
	let context = context(runtime.clone());
	for text in [
		"*** Begin Patch\n*** Add File: ok.txt\n+a\n*** Add File: ../escape.txt\n+b\n*** End Patch",
		"*** Begin Patch\n*** Delete File: /etc/passwd\n*** End Patch",
		"*** Begin Patch\n*** Update File: a//b\n@@\n-x\n+y\n*** End Patch",
	] {
		assert!(
			patch(&context, "run", text.into(), first_dispatch())
				.await
				.is_err(),
			"{text}"
		);
	}
	assert!(runtime.calls().is_empty());
}
