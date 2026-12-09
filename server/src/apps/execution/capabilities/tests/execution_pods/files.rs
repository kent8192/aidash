//! File tools on the Scratch Space go through the Runner's bounded `/v2`
//! file routes (#745): reading and searching answer from the Pod, and
//! `apply_patch` changes the Scratch Space the same way. The `file_save`,
//! `file_remove` and `file_copy` tools were retired with the Working Area
//! (#1176).
use super::*;

fn seed(p: &Pod) {
	let mut runner = p.runner.lock();
	runner
		.files
		.insert("notes/a.txt".into(), b"alpha\nbeta needle\n".to_vec());
	runner
		.files
		.insert("notes/b.txt".into(), b"gamma\n".to_vec());
}

#[rstest::rstest]
#[tokio::test]
async fn scratch_file_tools_read_and_search_through_the_runner(#[future] pod: Pod) {
	// Arrange: the model reads and searches the Scratch Space. The
	// `file_save`, `file_remove` and `file_copy` tools were retired with the
	// Working Area (#1176); commands write the Scratch Space directly.
	let p = pod.await;
	seed(&p);
	let run = p.admit().await;
	let space = p.scratch_space(&run).await;
	p.runner.script([
		call("file_read", json!({"path":"notes/a.txt","max_bytes":8})),
		call(
			"file_search",
			json!({"query":"needle","mode":"literal","scope":"scratch"}),
		),
		call(
			"file_search",
			json!({"query":"notes/","mode":"path","scope":"scratch","glob":"*.txt"}),
		),
	]);

	// Act
	let current = p.drive(run.id).await;

	// Assert: every tool answered from the Pod.
	let results = tool_results(&current);
	let read = result_of(&results, "file_read");
	assert_eq!(read["content"], "alpha\nbe", "{read}");
	assert_eq!(read["next_offset"], 8);
	assert_eq!(read["truncated"], true);
	let searches: Vec<&Value> = results
		.iter()
		.filter(|(name, _)| name == "file_search")
		.map(|(_, result)| result)
		.collect();
	assert_eq!(searches.len(), 2, "{results:?}");
	assert_eq!(
		searches[0]["matches"][0]["path"], "notes/a.txt",
		"{}",
		searches[0]
	);
	assert_eq!(searches[0]["matches"][0]["location"]["line"], 2);
	assert_eq!(searches[0]["matches"][0]["snippet"], "beta needle");
	let paths: Vec<&str> = searches[1]["matches"]
		.as_array()
		.unwrap()
		.iter()
		.map(|item| item["path"].as_str().unwrap())
		.collect();
	assert_eq!(paths, ["notes/a.txt", "notes/b.txt"], "{}", searches[1]);
	// The Runner saw only bounded file routes for this Scratch Space.
	let reads = p.runner.bodies("/v2/files/read");
	assert!(
		reads
			.iter()
			.all(|body| body["scratch_space_id"] == space.to_string())
	);
	// The transport includes three bytes for a UTF-8 boundary; the result above stays at eight.
	assert_eq!(reads[0]["limit"], 11);
	assert_eq!(p.runner.calls("/v2/commands/submit"), 0);
	p.close().await;
}

/// `apply_patch` on a Run with a Pod changes the Scratch Space through the
/// Runner.
#[rstest::rstest]
#[tokio::test]
async fn a_patch_changes_the_scratch_space_through_the_runner(#[future] pod: Pod) {
	let p = pod.await;
	let run = p.admit().await;
	let space = p.scratch_space(&run).await;
	let input = json!({
		"idempotency_key":Uuid::new_v4(),
		"patch":"*** Begin Patch\n*** Add File: added.txt\n+patched line\n*** End Patch",
	});

	let (status, patched) = p
		.post(&format!("/api/executions/{}/patch", run.id), input.clone())
		.await;

	assert_eq!(status, 200, "{patched}");
	assert_eq!(patched["changed"], json!(["added.txt"]));
	assert_eq!(p.runner.lock().files["added.txt"], b"patched line\n");
	let patches = p.runner.bodies("/v2/files/patch");
	assert_eq!(patches[0]["scratch_space_id"], space.to_string());
	assert_eq!(patches[0]["apply"], true);
	// A repeat replays the receipt; nothing is applied twice.
	let (status, replayed) = p
		.post(&format!("/api/executions/{}/patch", run.id), input)
		.await;
	assert_eq!(status, 200, "{replayed}");
	assert_eq!(replayed["changed"], patched["changed"]);
	assert_eq!(
		p.runner
			.bodies("/v2/files/patch")
			.iter()
			.filter(|body| body["apply"] == true)
			.count(),
		1
	);
	p.close().await;
}
