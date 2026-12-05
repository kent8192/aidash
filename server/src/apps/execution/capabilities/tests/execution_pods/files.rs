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

#[rstest::rstest]
#[tokio::test]
async fn star_spokes_return_exact_files_to_the_hub(#[future] pod: Pod) {
	let p = pod.await;
	let _capabilities = CapabilityWorker::start(&p);
	let address =
		aidash_domain::nodes::NodeAddress::derived(p.f.config.deployment.as_str(), "acme");
	let mut policy = serde_json::from_value(p.policy.clone()).unwrap();
	aidash_application::registry::system::install_subjects(&mut policy, &address);
	common::replace_policy(&p.f.store, "acme", json!(policy)).await;
	let participants = ["hub", "first", "second"].map(|id| {
		json!({
			"id":id,"agent":"research@1.1.0","role":id,"why":"Independent artifact production"
		})
	});
	let doc = json!({
		"participants": participants,
		"shape":{"star":{"hub":"hub","spokes":["first","second"]},"why":"Integrate both files"},
		"threads":[
			{"id":"first-file","participants":["hub","first"],"writers":["hub","first"],"ask":[["hub","first"]],"pass":[],"why":"Receive the first file"},
			{"id":"second-file","participants":["hub","second"],"writers":["hub","second"],"ask":[["hub","second"]],"pass":[],"why":"Receive the second file"}
		],
		"entry_points":["hub"],"exit_points":["hub"],"why_entry_exit":"The hub integrates both files."
	});
	let (status, opened) = p
		.post(
			"/api/threads",
			json!({
				"request":"Collect both files.",
				"node":address.node,
				"task_model":{"model":{"id":"model","version":"1.0.0"}}
			}),
		)
		.await;
	assert_eq!(status, 200, "{opened}");
	let root: Uuid = serde_json::from_value(opened["id"].clone()).unwrap();
	p.runner.script([
		call("agent_discover", json!({})),
		call(
			"goal_propose",
			json!({"goal":"Collect both original files."}),
		),
		call("topology_apply", json!({"document":doc.to_string()})),
		call(
			"work_handoff",
			json!({"instruction":"Ask each spoke for its file."}),
		),
	]);
	let harness = aidash_server::harness::Harness {
		federation: p.f.clone(),
	};
	let advance = |test: fn(&[aidash_server::domain::Run]) -> bool| {
		let harness = &harness;
		let store = &p.f.store;
		async move {
			let deadline = tokio::time::Instant::now() + Duration::from_secs(90);
			loop {
				let runs = store.runs(&TEST_FIXTURE).await.unwrap();
				if test(&runs) {
					return;
				}
				assert!(
					tokio::time::Instant::now() < deadline,
					"Conducted Runs stalled: {:?}",
					runs.iter()
						.map(|run| {
							let tool = run.context.events().rev().find_map(|event| match event {
								aidash_domain::context::ContextEvent::Tool { call, result } => {
									Some((&call.name, result))
								}
								_ => None,
							});
							(&run.agent_id, run.phase(), &run.error, tool)
						})
						.collect::<Vec<_>>()
				);
				if !harness.worker_once().await.unwrap() {
					tokio::time::sleep(Duration::from_millis(30)).await;
				}
			}
		}
	};
	advance(|runs| {
		runs.iter()
			.any(|run| run.recovery.team_wait && run.agent_id == aidash_domain::tool::conductor::ID)
	})
	.await;
	let (hub_run, hub_thread): (Uuid, Uuid) = sqlx::query_as(
		"SELECT r.id, t.thread_id FROM tasks t JOIN task_executions r ON r.task_id = t.id WHERE t.title = 'hub'",
	)
	.fetch_one(p.f.store.pool.fixture_driver())
	.await
	.unwrap();
	for (seat, filename, bytes) in [
		("first", "first.bin", b"first\0\xff".as_slice()),
		("second", "second.bin", b"second\0\xfe".as_slice()),
	] {
		p.runner
			.lock()
			.files
			.insert(filename.into(), bytes.to_vec());
		let ask = call(
			"ask",
			json!({"to":seat,"thread":format!("{seat}-file"),"content":"Return your original file."}),
		);
		let shell = (seat == "first").then(|| {
			call(
				"shell",
				json!({
					"idempotency_key":Uuid::new_v4(),
					"command":"echo compatible read provenance",
					"expected_revision":1,
					"timeout_seconds":30
				}),
			)
		});
		let response = call(
			"work_return",
			json!({"content":format!("Here is {filename}."),"files":[filename]}),
		);
		p.runner
			.script(std::iter::once(ask).chain(shell).chain([response]));
		let deadline = tokio::time::Instant::now() + Duration::from_secs(90);
		let (attachment, sha256, thread): (Uuid, String, String) = loop {
			let found = sqlx::query_as(
				"SELECT a.id, a.sha256, t.title FROM channel_attachments a JOIN run_inputs i ON i.message_id = a.message_id JOIN threads t ON t.id = a.thread_id WHERE i.run_id = $1 AND a.filename = $2",
			)
			.bind(hub_run)
			.bind(filename)
			.fetch_optional(p.f.store.pool.fixture_driver())
			.await
			.unwrap();
			if let Some(found) = found {
				break found;
			}
			assert!(
				tokio::time::Instant::now() < deadline,
				"The hub did not receive {filename}."
			);
			if !harness.worker_once().await.unwrap() {
				tokio::time::sleep(Duration::from_millis(30)).await;
			}
		};
		assert_eq!(thread, format!("{seat}-file"));
		assert_eq!(sha256, aidash_server::capabilities::objects::digest(bytes));
		let path = format!("threads/{hub_thread}/{filename}");
		p.runner.script([call(
			"attachment_copy",
			json!({
				"id":attachment,"idempotency_key":Uuid::new_v4(),"path":path
			}),
		)]);
		while !p.runner.lock().files.contains_key(&path) {
			assert!(
				tokio::time::Instant::now() < deadline,
				"The hub did not import {filename}."
			);
			if !harness.worker_once().await.unwrap() {
				tokio::time::sleep(Duration::from_millis(30)).await;
			}
		}
		assert_eq!(p.runner.lock().files[&path], bytes);
	}
	let commands = p.runner.bodies("/v2/commands/submit");
	let [command] = commands.as_slice() else {
		panic!("Expected one Shell submission from the compatible Participant: {commands:?}");
	};
	assert_eq!(command["code"], "echo compatible read provenance");
	let result = p
		.operation_until(&command["operation_id"], "completed")
		.await;
	assert_eq!(result["exit_code"], 0, "{result}");
	let runs = p.f.store.runs(&TEST_FIXTURE).await.unwrap();
	let root = runs
		.iter()
		.find(|run| run.thread_id == root)
		.expect("root Conductor");
	assert!(!root.phase().is_terminal());
	let archives: Vec<Value> = sqlx::query_scalar(
		"SELECT plan FROM drive_jobs WHERE plan->'exchange'->>'root' = $1 ORDER BY created_at",
	)
	.bind(root.task_id.to_string())
	.fetch_all(p.f.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(archives.len(), 2, "{archives:?}");
	let client = p.app.client();
	let deadline = tokio::time::Instant::now() + Duration::from_secs(90);
	for (archive, bytes) in archives
		.iter()
		.zip([b"first\0\xff".as_slice(), b"second\0\xfe".as_slice()])
	{
		assert_eq!(
			archive["destination"],
			format!("private/alice/tasks/{}/exchanges", root.task_id)
		);
		assert_eq!(
			archive["changes"][0]["digest"],
			aidash_server::capabilities::objects::digest(bytes)
		);
		let path = archive["changes"][0]["path"].as_str().unwrap();
		let download = format!("/api/nodes/{}/drive/file?path={path}", address.node);
		loop {
			let response = client
				.request(http::Method::GET, &download)
				.header(http::header::AUTHORIZATION, format!("Bearer {}", p.token))
				.send()
				.await
				.unwrap();
			if response.status_code() == 200 {
				assert_eq!(response.body().as_ref(), bytes);
				break;
			}
			assert_eq!(response.status_code(), 404, "{}", response.text());
			assert!(
				tokio::time::Instant::now() < deadline,
				"Drive file {path} was never published."
			);
			tokio::time::sleep(Duration::from_millis(100)).await;
		}
	}
	p.close().await;
}
