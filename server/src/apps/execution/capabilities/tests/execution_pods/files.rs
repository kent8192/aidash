//! File tools on the Scratch Space go through the Runner's bounded `/v2`
//! file routes (#745): reading and searching answer from the Pod, and
//! `apply_patch` changes the Scratch Space the same way. The `file_save`,
//! `file_remove` and `file_copy` tools were retired with the Working Area
//! (#1176).
use super::*;
use aidash_server::database::fixture::PoolFixture as _;

/// Wait until the server's row for the Pod of `placement` satisfies `done`,
/// given its state and generation. The observation poll moves it (#1731).
async fn wait_for_pod(p: &Pod, placement: &Value, what: &str, done: impl Fn(&str, i64) -> bool) {
	let id: Uuid = placement["pod_id"].as_str().unwrap().parse().unwrap();
	let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
	loop {
		let (state, generation): (String, i64) =
			sqlx::query_as("SELECT state, generation FROM execution_task_pods WHERE id = $1")
				.bind(id)
				.fetch_one(p.f.store.pool.fixture_driver())
				.await
				.unwrap();
		if done(&state, generation) {
			return;
		}
		assert!(
			tokio::time::Instant::now() < deadline,
			"the server never saw the Pod {what}: {state} at generation {generation}"
		);
		tokio::time::sleep(Duration::from_millis(100)).await;
	}
}

/// The server saw the Pod of `placement` run (a Stint starts only then).
async fn wait_until_running(p: &Pod, placement: &Value) {
	let generation = placement["pod_generation"].as_i64().unwrap();
	wait_for_pod(p, placement, "run", |state, current| {
		state == "running" && current == generation
	})
	.await;
}

#[rstest::rstest]
#[tokio::test]
async fn drive_copy_withholds_its_committed_receipt_when_the_step_loses_authority(
	#[future] pod: Pod,
) {
	use aidash_domain::tool::RefusalCheck;
	use aidash_server::authorization::services::execution::Step;
	let p = pod.await;
	let worker = CapabilityWorker::start(&p);
	let node = aidash_domain::nodes::NodeName::derived("acme");
	let bytes = b"Chapter one";
	let upload = common::tus_upload(&p.app, &p.token, "book.txt", "text/plain", bytes).await;
	let (status, body) = p
		.post(
			&format!("/api/nodes/{node}/drive/uploads"),
			json!({"upload_id":upload,"path":"books/book.txt","base_version":"new","index":false}),
		)
		.await;
	assert_eq!(status, 200, "{body}");
	// A copy goes into a Layer that is already placed; placing one ends the step.
	let run = p.place(p.admit().await).await.run;
	let key = Uuid::new_v4();
	let arguments = json!({"drive":{"node":node,"path":"books/book.txt"},"idempotency_key":key});
	let (committed, reached) = tokio::sync::oneshot::channel();
	let (resume, revoked) = tokio::sync::oneshot::channel();
	let copy = {
		let (f, run, input) = (p.f.clone(), run.clone(), arguments.clone());
		tokio::spawn(aidash_server::database::run_owner(
			aidash_server::database::run_root(async move |outside| {
				let step = Step::begin(outside, &f, &run).await.unwrap();
				step.drive_copy(outside, &f.store, input, async move {
					committed.send(()).unwrap();
					revoked.await.unwrap();
				})
				.await
			}),
		))
	};
	if tokio::time::timeout(Duration::from_secs(90), reached)
		.await
		.unwrap()
		.is_err()
	{
		panic!("the copy ended before it was committed: {:?}", copy.await);
	}
	// The step holds the Tenant's authority still while it copies, so a change waits
	// for it. Losing the connection that holds it is how a change can come between.
	let ended: Vec<bool> = sqlx::query_scalar(
		"SELECT pg_terminate_backend(pid) FROM pg_stat_activity
		 WHERE application_name = 'aidash-in-flight-sentinel' AND datname = current_database()",
	)
	.fetch_all(p.f.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(ended, [true]);
	// A different connection must see the durable receipt before revocation.
	let receipt: Value =
		sqlx::query_scalar("SELECT result FROM core_requests WHERE tenant='acme' AND key=$1")
			.bind(key)
			.fetch_one(p.f.store.pool.fixture_driver())
			.await
			.unwrap();
	assert_eq!(receipt["run"], json!(run.id));
	assert_eq!(receipt["result"]["status"], "completed");
	let path = "shared/drive/books/book.txt";
	assert_eq!(p.runner.lock().files[path].as_slice(), bytes);
	let writes = p.runner.calls("/v2/files/write");
	assert!(writes > 0);
	let mut policy = p.policy.clone();
	policy["policies"].as_array_mut().unwrap().push(json!({
		"id":"withdraw-thread-read","effect":"deny","subjects":{"any":true},
		"actions":["thread.read"],"resources":{"kinds":["thread"]}
	}));
	common::replace_policy(&p.f.store, "acme", policy).await;
	resume.send(()).unwrap();
	// RunAuthority leaves STARTED intact, even for a replay-safe tool.
	let error = copy.await.unwrap().unwrap_err();
	assert!(
		matches!(&error, aidash_server::Error::AuthorityRefused(r)
		if r.check == RefusalCheck::RunAuthority),
		"{error:?}"
	);
	let replay = async || {
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			let step = Step::begin(outside, &p.f, &run).await?;
			let result = step
				.drive_copy(
					outside,
					&p.f.store,
					arguments.clone(),
					std::future::ready(()),
				)
				.await;
			step.commit().await?;
			result
		}))
		.await
	};
	assert!(
		replay().await.is_err(),
		"a denied worker saw a cached receipt"
	);
	common::replace_policy(&p.f.store, "acme", p.policy.clone()).await;
	assert_eq!(replay().await.unwrap(), receipt["result"]);
	assert_eq!(p.runner.calls("/v2/files/write"), writes);
	assert_eq!(p.runner.lock().files[path].as_slice(), bytes);
	worker.stop().await;
	p.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn file_read_opens_the_path_returned_by_drive_copy_in_the_same_run(#[future] pod: Pod) {
	let p = pod.await;
	let worker = CapabilityWorker::start(&p);
	let node = aidash_domain::nodes::NodeName::derived("acme");
	let bytes = b"Chapter one";
	let upload = common::tus_upload(&p.app, &p.token, "book.txt", "text/plain", bytes).await;
	let (status, body) = p
		.post(
			&format!("/api/nodes/{node}/drive/uploads"),
			json!({"upload_id":upload,"path":"books/book.txt","base_version":"new","index":false}),
		)
		.await;
	assert_eq!(status, 200, "{body}");
	let run = p.admit().await;
	p.runner.script([call(
		"drive_copy",
		json!({
			"drive":{"node":node,"path":"books/book.txt"},
			"idempotency_key":Uuid::new_v4(),
		}),
	)]);
	let harness = aidash_server::harness::Harness {
		federation: p.f.clone(),
	};
	let copy = participant_tool_result(&p, &harness, &run.agent_id, "drive_copy", 0).await;
	assert_eq!(copy["status"], "completed", "{copy}");
	assert_eq!(copy["path"], "shared/drive/books/book.txt");
	assert_eq!(copy["size"], bytes.len(), "{copy}");

	p.runner.script([call(
		"file_read",
		json!({"path":copy["path"],"representation":"metadata"}),
	)]);
	let current = p.drive(run.id).await;

	let results = tool_results(&current);
	assert_eq!(result_of(&results, "drive_copy")["path"], copy["path"]);
	let read = result_of(&results, "file_read");
	assert_eq!(read["status"], "completed", "{read}");
	assert_eq!(read["metadata"]["scratch_path"], copy["path"], "{read}");
	assert_eq!(read["metadata"]["size"], bytes.len());
	assert_eq!(
		read["metadata"]["digest"],
		aidash_server::capabilities::objects::digest(bytes)
	);
	assert_eq!(read["read"]["source"], "own_task_layer");
	worker.stop().await;
	p.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn task_outcome_attaches_a_file_from_a_cold_pod(#[future] pod: Pod) {
	let p = pod.await;
	// It observes the Task Layer's claim, which every placement waits for.
	let worker = CapabilityWorker::start(&p);
	let run = p.admit().await;
	let bytes = vec![b'x'; 64 * 1024 + 1];
	{
		let mut state = p.runner.lock();
		state.files.insert("catalog.txt".into(), bytes.clone());
		state.read_error = Some(runner::refusal(409, "pod_unavailable"));
	}
	p.runner.script([
		call("task_outcome", json!({"outcome":"done"})),
		json!({"role":"assistant","content":json!({"text":"Catalog attached.","attachments":["catalog.txt"]}).to_string()}),
	]);

	let current = p.drive(run.id).await;
	assert_eq!(
		current.phase(),
		aidash_server::domain::RunPhase::Completed,
		"{:?}",
		current.causes
	);
	assert_eq!(
		result_of(&tool_results(&current), "task_outcome")["outcome"],
		"done"
	);
	let thread = run.thread_id;
	let (status, history) = common::get(
		&p.app,
		&p.token,
		&format!("/api/threads/{thread}/message-history"),
	)
	.await;
	assert_eq!(status, 200, "{history}");
	let attachments: Vec<_> = history["messages"]
		.as_array()
		.unwrap()
		.iter()
		.flat_map(|message| message["attachments"].as_array().unwrap())
		.collect();
	assert_eq!(attachments.len(), 1, "{history}");
	assert_eq!(attachments[0]["filename"], "catalog.txt");
	let id = attachments[0]["id"].as_str().unwrap();
	let download = p
		.app
		.api_http
		.request(
			http::Method::GET,
			&format!("/api/threads/{thread}/attachments/{id}"),
		)
		.header("Authorization", format!("Bearer {}", p.token))
		.send()
		.await
		.unwrap();
	assert_eq!(download.status_code(), 200);
	assert_eq!(download.body().as_ref(), bytes.as_slice());
	let reads = p.runner.bodies("/v2/files/read");
	assert_eq!(reads.len(), 3);
	assert_eq!(reads[0]["offset"], 0);
	assert_eq!(reads[0]["limit"], 64 * 1024);
	assert_eq!(reads[0]["placement"], reads[1]["placement"]);
	assert_eq!(reads[1]["offset"], 0);
	assert_eq!(reads[2]["offset"], 64 * 1024);
	assert_eq!(reads[2]["limit"], 1);
	// The Layer machine creates the claim. The step names it when it asks again after
	// the Pod was unavailable; it asked before that only if the Pod was not up yet.
	let asked = p.runner.bodies("/v2/pods/ensure");
	let by_step = asked
		.iter()
		.filter(|body| body["claim_uid"].is_string())
		.count();
	assert!((1..=2).contains(&by_step), "{asked:?}");
	assert!(asked.last().unwrap()["claim_uid"].is_string(), "{asked:?}");
	worker.stop().await;
	p.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn scratch_file_tools_read_and_search_through_the_runner(#[future] pod: Pod) {
	// A write places the Task Layer that the model reads and searches.
	let p = pod.await;
	let worker = CapabilityWorker::start(&p);
	let run = p.admit().await;
	let (status, patched) = p
		.post(
			&format!("/api/executions/{}/patch", run.id),
			json!({
				"idempotency_key":Uuid::new_v4(),
				"patch":"*** Begin Patch\n*** Add File: notes/a.txt\n+alpha\n+beta needle\n*** Add File: notes/b.txt\n+gamma\n*** End Patch",
			}),
		)
		.await;
	assert_eq!(status, 200, "{patched}");
	assert_eq!(patched["changed"], json!(["notes/a.txt", "notes/b.txt"]));
	let space = p.scratch_space(&run).await;
	let initial = p.runner.bodies("/v2/files/patch").pop().unwrap();
	let placed = &initial["placement"];
	assert_eq!(placed["task_id"], run.task_id.to_string());
	wait_until_running(&p, placed).await;

	// The volume lives as long as its Pod (ADR 0278), so the Run reads its
	// unsaved work from the Pod that wrote it.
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
	let reader = &reads.last().unwrap()["placement"];
	for part in ["layer_id", "pod_id", "pod_generation"] {
		assert_eq!(reader[part], placed[part], "{part}");
	}
	assert_eq!(p.runner.calls("/v2/commands/submit"), 0);
	worker.stop().await;
	p.close().await;
}

/// `apply_patch` on a Run with a Pod changes the Scratch Space through the
/// Runner.
#[rstest::rstest]
#[tokio::test]
async fn a_patch_changes_the_scratch_space_through_the_runner(#[future] pod: Pod) {
	let p = pod.await;
	let worker = CapabilityWorker::start(&p);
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
	assert_eq!(p.runner.lock().applied_patches, 1);
	let apply_count =
		|requests: &[Value]| requests.iter().filter(|body| body["apply"] == true).count();
	assert_eq!(
		apply_count(&p.runner.bodies("/v2/files/patch")),
		apply_count(&patches)
	);
	worker.stop().await;
	p.close().await;
}

/// A patch that never reached the helper has no receipt. On the same volume the
/// retry applies it under the claim the first attempt recorded (#2188).
#[rstest::rstest]
#[tokio::test]
async fn a_patch_that_never_reached_the_helper_is_applied_on_retry(#[future] pod: Pod) {
	let p = pod.await;
	let worker = CapabilityWorker::start(&p);
	let run = p.admit().await;
	let path = format!("/api/executions/{}/patch", run.id);
	let input = json!({
		"idempotency_key":Uuid::new_v4(),
		"patch":"*** Begin Patch\n*** Add File: added.txt\n+patched line\n*** End Patch",
	});
	p.runner.lock().patch_request_lost = true;
	let (status, lost) = p.post(&path, input.clone()).await;
	assert_eq!(status, 409, "{lost}");
	assert_eq!(p.runner.lock().applied_patches, 0);

	let (status, patched) = p.post(&path, input).await;

	assert_eq!(status, 200, "{patched}");
	assert_eq!(patched["changed"], json!(["added.txt"]));
	assert_eq!(p.runner.lock().files["added.txt"], b"patched line\n");
	assert_eq!(p.runner.lock().applied_patches, 1);
	let patches = p.runner.bodies("/v2/files/patch");
	assert!(
		patches
			.iter()
			.all(|body| body["claim_id"] == patches[0]["claim_id"]),
		"{patches:?}"
	);
	worker.stop().await;
	p.close().await;
}

/// What happened to the volume after a patch whose reply was lost.
#[derive(Debug, PartialEq)]
enum Aftermath {
	/// A new volume, restored from a checkpoint: files and no receipts.
	Restored,
	/// A Thread wipe: the same claim and receipts, without the files.
	Wiped,
	/// The helper stopped between saving the receipt and finishing.
	StoppedMidway,
}

/// A patch whose reply was lost is never sent to a volume it was not claimed
/// for, and a receipt is not replayed for files that a wipe removed (#2188).
/// The helper that stopped midway is answered too. All reach the caller instead
/// of an Outage Wait.
#[rstest::rstest]
#[case::restored_volume(Aftermath::Restored, "SCRATCH_VOLUME_CHANGED")]
#[case::wiped_volume(Aftermath::Wiped, "SCRATCH_VOLUME_CHANGED")]
#[case::helper_stopped_midway(Aftermath::StoppedMidway, "PATCH_OUTCOME_UNCERTAIN")]
#[tokio::test]
async fn a_patch_without_an_answer_is_returned_to_the_caller(
	#[future] pod: Pod,
	#[case] aftermath: Aftermath,
	#[case] expected: &str,
) {
	let stops_midway = aftermath == Aftermath::StoppedMidway;
	let p = pod.await;
	let worker = CapabilityWorker::start(&p);
	let run = p.admit().await;
	let path = format!("/api/executions/{}/patch", run.id);
	let input = json!({
		"idempotency_key":Uuid::new_v4(),
		"patch":"*** Begin Patch\n*** Add File: added.txt\n+patched line\n*** End Patch",
	});
	{
		let mut runner = p.runner.lock();
		runner.patch_reply_lost = !stops_midway;
		runner.patch_stops_midway = stops_midway;
	}
	let (status, lost) = p.post(&path, input.clone()).await;
	assert_eq!(status, 409, "{lost}");
	assert_eq!(lost["error"]["code"], "FILE_HELPER_FAILED");
	{
		let mut runner = p.runner.lock();
		match aftermath {
			Aftermath::Restored => {
				for claim in runner.claims.values_mut() {
					*claim = "claim-restored".into();
				}
				runner.patch_receipts.clear();
			}
			Aftermath::Wiped => {
				runner.clears += 1;
				runner.files.clear();
			}
			Aftermath::StoppedMidway => {}
		}
	}

	let (status, answered) = p.post(&path, input).await;

	assert_eq!(status, 409, "{answered}");
	assert_eq!(answered["error"]["code"], expected, "{answered}");
	assert_eq!(p.runner.lock().applied_patches, usize::from(!stops_midway));
	worker.stop().await;
	p.close().await;
}

/// A queue Ask starts a reviewer. Its note and its eventual answer each
/// carry a separate file to the same reader and schedule their own archive.
#[rstest::rstest]
#[tokio::test]
async fn a_queue_item_exchanges_files_with_its_reviewer(#[future] pod: Pod) {
	use aidash_server::apps::drives::models::DriveJobsRow;
	use aidash_server::authorization::services::execution::testing::work_queue_evaluation_pass;
	use aidash_server::collaboration::models::ChannelAttachment;
	use reinhardt::db::orm::Model;

	let p = pod.await;
	let capabilities = CapabilityWorker::start(&p);
	let address =
		aidash_domain::nodes::NodeAddress::derived(p.f.config.deployment.as_str(), "acme");
	let mut policy = serde_json::from_value(p.policy.clone()).unwrap();
	aidash_application::registry::system::install_subjects(&mut policy, &address);
	common::replace_policy(&p.f.store, "acme", json!(policy)).await;
	let files = [
		("pages/p1/reviewer", "question.txt", "Check the total: 42"),
		("pages/p1/reader", "board.txt", "First subtotal: 17"),
		("pages/p1/reader", "answer.txt", "Verified: 42"),
	];
	for (_, filename, text) in files {
		p.runner
			.lock()
			.files
			.insert(filename.into(), text.as_bytes().to_vec());
	}
	let participants = ["feeder", "reader", "reviewer", "collector"]
		.map(|id| json!({"id":id,"agent":"research@1.1.0","why":"Review one page"}));
	let doc = json!({
		"participants":participants,
		"threads":[
			{"id":"feed","participants":["feeder","reader"],"writers":["feeder","reader"],"ask":[],"pass":[["feeder","reader"]],"why":"Submit pages"},
			{"id":"review","participants":["reader","reviewer"],"writers":["reader","reviewer"],"ask":[["reader","reviewer"]],"pass":[],"why":"Check each page"},
			{"id":"collect","participants":["reader","collector"],"writers":["reader","collector"],"ask":[],"pass":[["reader","collector"]],"why":"Collect results"}
		],
		"load_balancing":[{"queue":"pages","members":["reader","reviewer"],
			"completion_criteria":"Verify the total.","why":"One independent review per page"}],
		"entry_points":["feeder"],"exit_points":["collector"],"why_entry_exit":"Collect all reviews."
	});
	p.runner.script([
		call("goal_propose", json!({"goal":"Review the page."})),
		call("topology_apply", json!({"document":doc.to_string()})),
		call("work_handoff", json!({"instruction":"Process page one."})),
	]);
	p.runner.script_for(
		"feeder",
		[call(
			"queue_enqueue",
			json!({"queue":"pages","final":true,"items":[{"item_id":"p1","instruction":"Check the total."}]}),
		)],
	);
	p.runner.script_for(
		"reader",
		[call(
			"ask",
			json!({"thread":"review","to":"reviewer","content":"Please check.","files":["question.txt"]}),
		)],
	);
	p.runner.script_for(
		"reviewer",
		[
			call(
				"write_note",
				json!({"thread":"review","content":"Partial calculation.","files":["board.txt"]}),
			),
			call(
				"work_return",
				json!({"content":"Review finished.","files":["answer.txt"]}),
			),
		],
	);
	common::expect(
		p.post(
			"/api/threads",
			json!({
				"request":"Review the page.",
				"node":address.node,
				"task_model":{"model":{"id":"model","version":"1.0.0"}}
			}),
		)
		.await,
		200,
	);
	let harness = aidash_server::harness::Harness {
		federation: p.f.clone(),
	};
	let store = &p.f.store;
	for (recipient, filename, text) in files {
		// The first file takes the steps of three Agents and a Pod.
		let deadline = tokio::time::Instant::now() + Duration::from_secs(300);
		let deliveries = 'wait: loop {
			let runs = aidash_server::database::test_root(async |outside| {
				store.runs(outside, &TEST_FIXTURE).await
			})
			.await
			.unwrap();
			for run in &runs {
				assert_ne!(
					run.phase(),
					aidash_domain::RunPhase::Failed,
					"{:?}",
					run.causes
				);
				let task = aidash_server::database::test_root(async |outside| {
					store.task(outside, &TEST_FIXTURE, run.task_id).await
				})
				.await
				.unwrap();
				if task.title != recipient {
					continue;
				}
				let inputs = aidash_server::database::test_root(async |outside| {
					store.run_inputs(outside, &TEST_FIXTURE, run.id).await
				})
				.await
				.unwrap();
				let delivered: Vec<_> = inputs
					.into_iter()
					.filter(|i| i.is_thread_record() && i.content.contains(filename))
					.collect();
				if !delivered.is_empty() {
					break 'wait delivered;
				}
			}
			assert!(
				tokio::time::Instant::now() < deadline,
				"{recipient} did not receive {filename}"
			);
			if !harness.worker_once().await.unwrap() {
				Box::pin(work_queue_evaluation_pass(&p.f, chrono::Utc::now()))
					.await
					.unwrap();
				tokio::time::sleep(Duration::from_millis(30)).await;
			}
		};
		let [input] = deliveries.as_slice() else {
			panic!("Expected one delivery to {recipient}: {deliveries:?}");
		};
		assert!(input.message_id.is_some());
		let digest = aidash_server::capabilities::objects::digest(text.as_bytes());
		assert!(input.content.contains(&digest), "{input:?}");
		let mut tx = store.pool.begin(&TEST_FIXTURE).await.unwrap();
		let attachments = ChannelAttachment::objects()
			.filter(ChannelAttachment::field_message_key().eq(input.message_id))
			.all_with_executor(&mut *tx)
			.await
			.unwrap();
		tx.commit().await.unwrap();
		let [attachment] = attachments.as_slice() else {
			panic!("Expected one attachment on the message for {filename}");
		};
		assert_eq!(attachment.filename, filename);
		assert_eq!(attachment.sha256, digest);
		assert!(
			input.content.contains(&attachment.id.to_string()),
			"{input:?}"
		);
	}
	capabilities.stop().await;
	let mut tx = store.pool.begin(&TEST_FIXTURE).await.unwrap();
	let jobs = DriveJobsRow::objects()
		.all()
		.all_with_executor(&mut *tx)
		.await
		.unwrap();
	tx.commit().await.unwrap();
	assert_eq!(jobs.len(), files.len());
	for (_, filename, text) in files {
		let digest = aidash_server::capabilities::objects::digest(text.as_bytes());
		assert!(jobs.iter().any(|job| {
			let plan = json!(job.plan);
			let put = &plan["changes"][0]["Put"];
			put["digest"] == digest
				&& put["path"]
					.as_str()
					.is_some_and(|path| path.ends_with(filename))
		}));
	}
	p.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn a_refused_reply_leaves_no_attachment_when_the_reader_answers_in_text(#[future] pod: Pod) {
	use reinhardt::query::{
		Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
	};

	let p = pod.await;
	let _capabilities = CapabilityWorker::start(&p);
	let address =
		aidash_domain::nodes::NodeAddress::derived(p.f.config.deployment.as_str(), "acme");
	let mut policy = serde_json::from_value(p.policy.clone()).unwrap();
	aidash_application::registry::system::install_subjects(&mut policy, &address);
	common::replace_policy(&p.f.store, "acme", json!(policy)).await;
	let bytes = b"Unsent instrument reading 78";
	p.runner
		.lock()
		.files
		.insert("reading.txt".into(), bytes.to_vec());
	let doc = json!({
		"participants":[
			{"id":"hub","agent":"research@1.1.0","why":"Collect a measurement"},
			{"id":"reader","agent":"research@1.1.0","why":"Read the instrument"}
		],
		"threads":[{"id":"measure","participants":["hub","reader"],"writers":["hub"],
			"ask":[["hub","reader"]],"pass":[],"why":"Ask the reader for a measurement"}],
		"entry_points":["hub"],"exit_points":["hub"],"why_entry_exit":"The hub reports the result."
	});
	let (status, opened) = p
		.post(
			"/api/threads",
			json!({
				"request":"Find the instrument reading.",
				"node":address.node,
				"task_model":{"model":{"id":"model","version":"1.0.0"}}
			}),
		)
		.await;
	assert_eq!(status, 200, "{opened}");
	let harness = aidash_server::harness::Harness {
		federation: p.f.clone(),
	};
	p.runner.script([
		call(
			"goal_propose",
			json!({"goal":"Find the instrument reading."}),
		),
		call("topology_apply", json!({"document":doc.to_string()})),
		call(
			"work_handoff",
			json!({"instruction":"Ask for the reading."}),
		),
	]);
	p.runner.script_for(
		"hub",
		[call(
			"ask",
			json!({"to":"reader","thread":"measure","content":"What is the reading?"}),
		)],
	);
	p.runner.script_for(
		"reader",
		[
			call(
				"work_return",
				json!({"content":"See the file.","files":["reading.txt"]}),
			),
			call("work_return", json!({"content":"The dial reads 78."})),
		],
	);
	let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
	loop {
		let answered = p.runner.lock().model_requests.iter().any(|body| {
			runner::participant_id(body).as_deref() == Some("hub")
				&& body["messages"].to_string().contains("The dial reads 78.")
		});
		if answered {
			break;
		}
		assert!(
			tokio::time::Instant::now() < deadline,
			"The text-only reply did not reach the hub."
		);
		if !harness.worker_once().await.unwrap() {
			tokio::time::sleep(Duration::from_millis(30)).await;
		}
	}
	let runs = aidash_server::database::test_root(async |outside| {
		p.f.store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap();
	assert!(runs.iter().any(|run| {
		tool_results(run).iter().any(|(name, result)| {
			name == "work_return" && result["error"]["code"] == "reply_cannot_attach_files"
		})
	}));

	// A refused call must not leave a source file, even one with no message.
	// Check the permanent records. A temporary upload may still await release.
	let digest = aidash_server::capabilities::objects::digest(bytes);
	for (table, field) in [
		("channel_attachments", Expr::col("sha256")),
		("core_objects", Expr::col("digest")),
		(
			"workspace_deliverable_lineage_events",
			Expr::cust("payload->>'digest'"),
		),
	] {
		// orm-query-exception: inspect the same digest across storage and the JSON lineage log.
		let mut query = Query::select();
		query
			.column(Alias::new("id"))
			.from(Alias::new(table))
			.and_where(field.eq(Expr::value(digest.clone())));
		if table == "core_objects" {
			query.and_where(Expr::col("kind").eq(Expr::value("thread_attachment")));
		}
		if table == "workspace_deliverable_lineage_events" {
			query.and_where(Expr::cust("payload->>'stage'").eq(Expr::value("thread_attachment")));
		}
		let id: Option<Uuid> = sqlx::query_scalar(&query.to_string(PostgresQueryBuilder))
			.fetch_optional(p.f.store.pool.fixture_driver())
			.await
			.unwrap();
		assert_eq!(id, None, "refused bytes retained in {table}");
	}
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
	// The Conductor discovers Agents on a sibling Node that the worker may also
	// discover: the handoff inherits that read and the worker repeats it (#1331).
	let (status, sibling) = common::BrowserMapping::new(&p.f, "acme", "alice")
		.await
		.send(
			"POST",
			"/api/tenants/acme/nodes",
			json!({"label":"Sibling"}),
		)
		.await;
	assert_eq!(status, 201, "{sibling}");
	let sibling_name =
		aidash_domain::nodes::NodeName::parse(sibling["name"].as_str().unwrap()).unwrap();
	aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
		aidash_server::authorization::Authorization {
			pool: p.f.store.pool.clone(),
		}
		.set_catalog(
			outside,
			"acme",
			&sibling_name,
			&aidash_domain::registry::EntityRef {
				id: "research".into(),
				version: "1.1.0".into(),
			},
			0,
			true,
			"fixture",
		)
		.await
	}))
	.await
	.unwrap();
	let sibling_address = sibling["address"].clone();
	let participants = ["hub", "first", "second"].map(|id| {
		json!({
			"id":id,"agent":"research@1.1.0","why":"Independent artifact production"
		})
	});
	let doc = json!({
		"participants": participants,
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
	let harness = aidash_server::harness::Harness {
		federation: p.f.clone(),
	};
	p.runner
		.script([call("capability_search", json!({"query":"agent_discover"}))]);
	let search = participant_tool_result(
		&p,
		&harness,
		aidash_domain::tool::conductor::ID,
		"capability_search",
		0,
	)
	.await;
	let discover = search["results"]
		.as_array()
		.unwrap()
		.iter()
		.find(|entry| entry["alias"] == "agent_discover")
		.unwrap_or_else(|| panic!("Agent discovery missing from {search}"));
	p.runner.script([
		call("capability_load", json!({"alias":discover["alias"]})),
		call("agent_discover", json!({"node": sibling_address})),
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
	let conductor_id = aidash_domain::tool::conductor::ID;
	let discovery = participant_tool_result(&p, &harness, conductor_id, "agent_discover", 0).await;
	assert!(
		discovery["agents"].as_array().is_some_and(|agents| agents
			.iter()
			.any(|a| a["entity"]["id"] == "research" && a["node_id"] == sibling_address)),
		"{discovery}"
	);
	let applied = participant_tool_result(&p, &harness, conductor_id, "topology_apply", 0).await;
	assert_eq!(applied["revision"], 1, "{applied}");
	let advance = |test: fn(&[aidash_server::domain::Run]) -> bool| {
		let harness = &harness;
		let store = &p.f.store;
		async move {
			let deadline = tokio::time::Instant::now() + Duration::from_secs(90);
			loop {
				let runs = aidash_server::database::test_root(async |outside| {
					store.runs(outside, &TEST_FIXTURE).await
				})
				.await
				.unwrap();
				if test(&runs) {
					return;
				}
				assert!(
					tokio::time::Instant::now() < deadline,
					"Conducted Runs stalled: {:?}",
					runs.iter()
						.map(|run| {
							let tool = run.context.events().rev().find_map(|event| match event {
								aidash_domain::context::ContextEvent::Tool {
									call, result, ..
								} => Some((&call.name, result)),
								_ => None,
							});
							(&run.agent_id, run.phase(), &run.causes, tool)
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
	let conductor = aidash_server::database::test_root(async |outside| {
		p.f.store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap()
	.into_iter()
	.find(|run| run.thread_id == root && run.agent_id == aidash_domain::tool::conductor::ID)
	.expect("root Conductor");
	let discovered: i64 = sqlx::query_scalar(
		"SELECT count(*) FROM authorization_run_remote_reads WHERE run_id = $1 AND same_tenant",
	)
	.bind(conductor.id)
	.fetch_one(p.f.store.pool.fixture_driver())
	.await
	.unwrap();
	assert!(
		discovered > 0,
		"the Conductor did not record its sibling discovery"
	);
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
			json!({"to":seat,"thread":format!("{seat}-file"),"content":format!("Return the original file from {seat}.")}),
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
		p.runner.script_for("hub", [ask]);
		p.runner
			.script_for(seat, shell.into_iter().chain([response]));
		// Each scripted call is a separate step. Bound the wait for each
		// one, including the final delivery. Background polls cannot
		// extend this deadline because they consume no scripted reply.
		let remaining = || p.runner.remaining_replies("hub") + p.runner.remaining_replies(seat);
		let mut pending = remaining();
		let mut deadline = tokio::time::Instant::now() + Duration::from_secs(90);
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
			let left = remaining();
			if left < pending {
				pending = left;
				deadline = tokio::time::Instant::now() + Duration::from_secs(90);
			}
			if tokio::time::Instant::now() >= deadline {
				let runs = aidash_server::database::test_root(async |outside| {
					p.f.store.runs(outside, &TEST_FIXTURE).await
				})
				.await
				.unwrap();
				panic!(
					"The hub did not receive {filename} ({pending} replies left): {:?}",
					runs.iter()
						.filter(|r| r.agent_id != conductor_id)
						.map(|run| (
							&run.agent_id,
							run.phase(),
							&run.control,
							run.recovery.team_wait,
							&run.causes,
							tool_results(run)
								.into_iter()
								.filter(|(name, _)| name != "task_wait")
								.collect::<Vec<_>>()
						))
						.collect::<Vec<_>>()
				);
			}
			if !harness.worker_once().await.unwrap() {
				tokio::time::sleep(Duration::from_millis(30)).await;
			}
		};
		assert_eq!(thread, format!("{seat}-file"));
		assert_eq!(sha256, aidash_server::capabilities::objects::digest(bytes));
		if seat == "second" {
			// The hub has already imported the first reply. Its source message
			// must not put that reply in the other spoke's Thread preview.
			let state = p.runner.lock();
			let prompt = state
				.model_requests
				.iter()
				.filter(|body| runner::participant_id(body).as_deref() == Some("second"))
				.map(|body| body["messages"].to_string())
				.find(|text| text.contains("Return the original file from second."))
				.expect("the second spoke received its own Ask");
			assert!(!prompt.contains("Here is first.bin."), "{prompt}");
		}
		let path = format!("threads/{hub_thread}/{filename}");
		p.runner.script_for(
			"hub",
			[call(
				"thread_read",
				json!({"kind":"attachment","id":attachment,"representation":"metadata"}),
			)],
		);
		let deadline = tokio::time::Instant::now() + Duration::from_secs(90);
		let metadata = loop {
			let hub = aidash_server::database::test_root(async |outside| {
				p.f.store.run(outside, &TEST_FIXTURE, hub_run).await
			})
			.await
			.unwrap();
			if let Some((_, read)) = tool_results(&hub).into_iter().find(|(name, result)| {
				name == "thread_read" && result["metadata"]["id"] == json!(attachment)
			}) {
				break read["metadata"].clone();
			}
			assert!(
				tokio::time::Instant::now() < deadline,
				"No metadata for {filename}: {:?}",
				tool_results(&hub)
			);
			if !harness.worker_once().await.unwrap() {
				tokio::time::sleep(Duration::from_millis(30)).await;
			}
		};
		assert_eq!(metadata["sha256"], sha256, "{metadata}");
		p.runner.script_for(
			"hub",
			[call(
				"attachment_copy",
				json!({
					"id":attachment,"idempotency_key":Uuid::new_v4(),"path":path,
					"expected_sha256":metadata["sha256"]
				}),
			)],
		);
		let deadline = tokio::time::Instant::now() + Duration::from_secs(90);
		while !p.runner.lock().files.contains_key(&path) {
			if tokio::time::Instant::now() >= deadline {
				let run = aidash_server::database::test_root(async |outside| {
					p.f.store.run(outside, &TEST_FIXTURE, hub_run).await
				})
				.await
				.unwrap();
				panic!(
					"The hub did not import {filename}. Phase: {:?}. Tools: {:?}",
					run.phase(),
					tool_results(&run)
						.into_iter()
						.filter(|(tool, _)| tool != "task_wait")
						.collect::<Vec<_>>()
				);
			}
			if !harness.worker_once().await.unwrap() {
				tokio::time::sleep(Duration::from_millis(30)).await;
			}
		}
		assert_eq!(p.runner.lock().files[&path], bytes);
		let hub_id = hub_run.to_string();
		let write = p
			.runner
			.bodies("/v2/files/write")
			.into_iter()
			.rev()
			.find(|body| body["path"] == path && body["run_id"] == hub_id)
			.expect("the hub imported its own attachment");
		// The second import may reuse the first generation. Require a new
		// confirmation for each write, even if both share the same fence.
		wait_until_running(&p, &write["placement"]).await;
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
	let first_run: Uuid = sqlx::query_scalar(
		"SELECT r.id FROM tasks t JOIN task_executions r ON r.task_id = t.id WHERE t.title = 'first'",
	)
	.fetch_one(p.f.store.pool.fixture_driver())
	.await
	.unwrap();
	let revoked: i64 =
		sqlx::query_scalar("SELECT count(*) FROM egress_run_revocations WHERE run_id = $1")
			.bind(first_run)
			.fetch_one(p.f.store.pool.fixture_driver())
			.await
			.unwrap();
	assert_eq!(
		revoked, 0,
		"the compatible worker's Shell was revoked after the handoff"
	);
	let runs = aidash_server::database::test_root(async |outside| {
		p.f.store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap();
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
	let deadline = tokio::time::Instant::now() + Duration::from_secs(90);
	for (archive, bytes) in archives
		.iter()
		.zip([b"first\0\xff".as_slice(), b"second\0\xfe".as_slice()])
	{
		assert_eq!(
			archive["destination"],
			format!("private/alice/tasks/{}/exchanges", root.task_id)
		);
		assert_archived_file(&p, &address.node, archive, bytes, deadline).await;
	}
	p.close().await;
}

async fn assert_archived_file(
	p: &Pod,
	node: &aidash_domain::nodes::NodeName,
	archive: &Value,
	bytes: &[u8],
	deadline: tokio::time::Instant,
) {
	let changes: Vec<aidash_application::drive::Change> =
		serde_json::from_value(archive["changes"].clone()).unwrap();
	let [change] = changes.as_slice() else {
		panic!("Expected one archived file: {archive}");
	};
	let digest = aidash_server::capabilities::objects::digest(bytes);
	assert_eq!(change.digest(), Some(digest.as_str()), "{archive}");
	let path = change.path();
	let download = format!("/api/nodes/{node}/drive/file?path={path}");
	let client = p.app.client();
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

/// #1344 end to end (ADR 0253 Section 6): the Conductor checks a member's file
/// after the member returned it, and the member's Task Pod has moved by then.
/// The persisted call ends with its reason after one Runner call, and the
/// Conductor completes from the attachment that was already published.
#[rstest::rstest]
#[tokio::test]
async fn a_conductor_completes_from_the_published_file_when_its_last_search_meets_a_moved_pod(
	#[future] pod: Pod,
) {
	let p = pod.await;
	let capabilities = CapabilityWorker::start(&p);
	let address =
		aidash_domain::nodes::NodeAddress::derived(p.f.config.deployment.as_str(), "acme");
	let mut policy = serde_json::from_value(p.policy.clone()).unwrap();
	aidash_application::registry::system::install_subjects(&mut policy, &address);
	common::replace_policy(&p.f.store, "acme", json!(policy)).await;
	p.runner
		.lock()
		.files
		.insert("report.txt".into(), b"settled numbers".to_vec());
	let opened = common::expect(
		p.post(
			"/api/threads",
			json!({
				"request":"Write the report.",
				"node":address.node,
				"task_model":{"model":{"id":"model","version":"1.0.0"}}
			}),
		)
		.await,
		200,
	);
	let root: Uuid = serde_json::from_value(opened["id"].clone()).unwrap();
	let harness = aidash_server::harness::Harness {
		federation: p.f.clone(),
	};
	let conductor = aidash_domain::tool::conductor::ID;
	p.runner
		.script([call("capability_search", json!({"query":"file_search"}))]);
	let found = participant_tool_result(&p, &harness, conductor, "capability_search", 0).await;
	let search = found["results"]
		.as_array()
		.unwrap()
		.iter()
		.find(|entry| entry["alias"] == "file_search")
		.unwrap_or_else(|| panic!("file_search missing from {found}"));
	let doc = json!({
		"participants":[{"id":"writer","agent":"research@1.1.0","why":"Writes the report"}],
		"threads":[],
		"entry_points":["writer"],"exit_points":["writer"],"why_entry_exit":"One writer"
	});
	p.runner.script([
		call("capability_load", json!({"alias":search["alias"]})),
		call("goal_propose", json!({"goal":"Write the report."})),
		call("topology_apply", json!({"document":doc.to_string()})),
		call("work_handoff", json!({"instruction":"Write report.txt."})),
	]);
	// The writer's work is in its own Layer. A Task without one reads the Space
	// Base, and no Pod is asked (ADR 0180).
	let deadline = tokio::time::Instant::now() + Duration::from_secs(90);
	let writer = loop {
		let runs = aidash_server::database::test_root(async |outside| {
			p.f.store.runs(outside, &TEST_FIXTURE).await
		})
		.await
		.unwrap();
		if let Some(run) = runs.into_iter().find(|run| run.agent_id == "research") {
			break run;
		}
		assert!(
			tokio::time::Instant::now() < deadline,
			"the Conductor never handed the work over"
		);
		if !harness.worker_once().await.unwrap() {
			tokio::time::sleep(Duration::from_millis(30)).await;
		}
	};
	p.place(writer).await;
	p.runner.script([call(
		"file_read",
		json!({"path":"report.txt","max_bytes":64}),
	)]);

	// The writer's Pod is placed and running. From here on nothing but this
	// test moves it.
	let read = participant_tool_result(&p, &harness, "research", "file_read", 0).await;
	assert_eq!(read["content"], "settled numbers", "{read}");
	let placement = p.runner.bodies("/v2/files/read").pop().unwrap()["placement"].clone();
	wait_until_running(&p, &placement).await;
	capabilities.stop().await;
	let runs = aidash_server::database::test_root(async |outside| {
		p.f.store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap();
	let lead = runs
		.iter()
		.find(|run| run.thread_id == root && run.agent_id == conductor)
		.expect("root Conductor")
		.id;
	let writer = runs
		.iter()
		.find(|run| run.agent_id == "research")
		.expect("the writer's Run")
		.task_id;
	assert_eq!(placement["task_id"], writer.to_string());

	// The writer returns the file, so the Conductor holds a published copy.
	p.runner.script([call(
		"work_return",
		json!({"content":"The report is ready.","files":["report.txt"]}),
	)]);
	let deadline = tokio::time::Instant::now() + Duration::from_secs(90);
	let (attachment, sha256): (Uuid, String) = loop {
		let published = sqlx::query_as(
			"SELECT a.id, a.sha256 FROM channel_attachments a JOIN run_inputs i ON i.message_id = a.message_id WHERE i.run_id = $1 AND a.filename = 'report.txt'",
		)
		.bind(lead)
		.fetch_optional(p.f.store.pool.fixture_driver())
		.await
		.unwrap();
		if let Some(published) = published {
			break published;
		}
		assert!(
			tokio::time::Instant::now() < deadline,
			"the Conductor did not receive the report"
		);
		if !harness.worker_once().await.unwrap() {
			tokio::time::sleep(Duration::from_millis(30)).await;
		}
	};
	assert_eq!(
		sha256,
		aidash_server::capabilities::objects::digest(b"settled numbers")
	);

	// The Runner holds a newer generation of that Pod than the server knows.
	{
		let mut runner = p.runner.lock();
		let held = runner
			.pods
			.get_mut(placement["pod_id"].as_str().unwrap())
			.expect("the writer's Pod");
		held["generation"] = json!(placement["pod_generation"].as_i64().unwrap() + 1);
	}
	// Nothing renews the thirty seconds of the Pod's lease since the worker stopped.
	sqlx::query(
		"UPDATE execution_task_pods SET lease_expires_at = now() + interval '10 minutes' WHERE id = $1::uuid",
	)
	.bind(placement["pod_id"].as_str().unwrap())
	.execute(p.f.store.pool.fixture_driver())
	.await
	.unwrap();
	let ensured = p.runner.calls("/v2/pods/ensure");
	p.runner.script([call(
		"file_search",
		json!({"scope":"scratch","mode":"literal","query":"settled","task":writer}),
	)]);
	let refused = participant_tool_result(&p, &harness, conductor, "file_search", 0).await;
	assert!(
		refused["error"]
			.as_str()
			.is_some_and(|text| text.contains("STALE_TASK_POD_READ")),
		"{refused}"
	);
	assert_eq!(p.runner.calls("/v2/files/search"), 1, "no second attempt");
	assert_eq!(
		p.runner.calls("/v2/pods/ensure"),
		ensured,
		"a check of another Task never places its Pod"
	);
	let journal: Vec<(String, Option<Value>)> = sqlx::query_as(
		"SELECT status, result FROM invocations WHERE run_id = $1 AND tool = 'file_search'",
	)
	.bind(lead)
	.fetch_all(p.f.store.pool.fixture_driver())
	.await
	.unwrap();
	let [(status, result)] = journal.as_slice() else {
		panic!("one persisted call: {journal:?}");
	};
	assert_eq!(status, "COMPLETED", "{result:?}");

	// It goes on with the copy it was given and completes the Goal.
	p.runner.script([call(
		"thread_read",
		json!({"kind":"attachment","id":attachment}),
	)]);
	let copy = participant_tool_result(&p, &harness, conductor, "thread_read", 0).await;
	assert!(copy.to_string().contains("report.txt"), "{copy}");
	// Stopping the capability worker also stopped Drive publication. The
	// Conductor can finish with its Thread Attachment alone (ADR 0191).
	let archive = {
		use aidash_server::apps::drives::models::{DriveJobsRow, PublicationState};
		use reinhardt::db::orm::Model;

		let mut tx = p.f.store.pool.begin(&TEST_FIXTURE).await.unwrap();
		let jobs = DriveJobsRow::objects()
			.filter(DriveJobsRow::field_task_id().eq(writer))
			.all_with_executor(&mut *tx)
			.await
			.unwrap();
		tx.commit().await.unwrap();
		let [job] = jobs.as_slice() else {
			panic!("Expected one exchange job, found {}", jobs.len());
		};
		assert_eq!(job.state, PublicationState::Pending);
		json!(job.plan)
	};
	p.runner.script([
		json!({"role":"assistant","content":"The report is ready."}),
		json!({"role":"assistant","content":r#"{"verdict":"met","reason":"The report was returned."}"#}),
	]);
	let ended = p.drive(lead).await;
	assert_eq!(
		ended.phase(),
		aidash_domain::RunPhase::Completed,
		"{:?}",
		ended.causes
	);
	assert_eq!(p.runner.calls("/v2/files/search"), 1);
	assert_eq!(archive["exchange"]["root"], json!(ended.task_id));

	// Completion must leave the queued copy available to the next worker.
	let capabilities = CapabilityWorker::start(&p);
	assert_archived_file(
		&p,
		&address.node,
		&archive,
		b"settled numbers",
		tokio::time::Instant::now() + Duration::from_secs(90),
	)
	.await;
	capabilities.stop().await;
	p.close().await;
}

/// Wait for the indexed `name` Tool result of `agent`, ticking the harness.
async fn participant_tool_result(
	p: &Pod,
	harness: &aidash_server::harness::Harness,
	agent: &str,
	name: &str,
	index: usize,
) -> Value {
	let deadline = tokio::time::Instant::now() + Duration::from_secs(90);
	loop {
		let runs = aidash_server::database::test_root(async |outside| {
			p.f.store.runs(outside, &TEST_FIXTURE).await
		})
		.await
		.unwrap();
		if let Some(run) = runs.iter().find(|run| run.agent_id == agent)
			&& let Some((_, result)) = tool_results(run)
				.into_iter()
				.filter(|(called, _)| called == name)
				.nth(index)
		{
			return result;
		}
		assert!(
			tokio::time::Instant::now() < deadline,
			"{agent} never completed {name}: {:?}",
			runs.iter()
				.map(|run| (&run.agent_id, run.phase(), &run.causes))
				.collect::<Vec<_>>()
		);
		if !harness.worker_once().await.unwrap() {
			tokio::time::sleep(Duration::from_millis(30)).await;
		}
	}
}

/// Exercise a restricted Participant with a Deployment that actually offers the sandbox.
#[rstest::rstest]
#[tokio::test]
async fn a_conducted_participant_keeps_its_restricted_tools(
	#[with(true)]
	#[future]
	pod: Pod,
) {
	let p = pod.await;
	let address =
		aidash_domain::nodes::NodeAddress::derived(p.f.config.deployment.as_str(), "acme");
	let doc = json!({
		"participants":[{"id":"worker","agent":"research@1.1.0","why":"standard"}],
		"threads":[],
		"entry_points":["worker"],"exit_points":["worker"],"why_entry_exit":"standard"
	});
	let (status, opened) = p
		.post(
			"/api/threads",
			json!({
				"request":"Check the tools available to the worker.",
				"node":address.node,
				"task_model":{"model":{"id":"model","version":"1.0.0"}}
			}),
		)
		.await;
	assert_eq!(status, 200, "{opened}");
	p.runner.script([
		call("agent_discover", json!({})),
		call(
			"goal_propose",
			json!({"goal":"Check the tools available to the worker."}),
		),
		call("topology_apply", json!({"document":doc.to_string()})),
		call(
			"work_handoff",
			json!({"instruction":"Report the available tools."}),
		),
		call(
			"work_return",
			json!({"content":"The sandbox tools are present."}),
		),
	]);
	let harness = aidash_server::harness::Harness {
		federation: p.f.clone(),
	};

	let has = |request: &Value, name: &str| {
		request["tools"]
			.as_array()
			.is_some_and(|tools| tools.iter().any(|tool| tool["function"]["name"] == name))
	};
	// A handoff may park both Runs without a work_return tool receipt.
	// The request itself is the boundary at which the allowance must hold.
	let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
	let requests = loop {
		let requests = p.runner.lock().model_requests.clone();
		if requests.iter().any(|r| has(r, "work_return")) {
			break requests;
		}
		assert!(
			tokio::time::Instant::now() < deadline,
			"no Participant inference among {} requests",
			requests.len()
		);
		if !harness.worker_once().await.unwrap() {
			tokio::time::sleep(Duration::from_millis(30)).await;
		}
	};
	let member = requests.iter().find(|r| has(r, "work_return")).unwrap();
	let conductor = requests.iter().find(|r| has(r, "work_handoff")).unwrap();
	for name in [
		"shell",
		"shell_poll",
		"shell_cancel",
		"code_interpreter",
		"python_poll",
		"python_cancel",
		"apply_patch",
	] {
		assert!(has(member, name), "Participant lost {name}");
		assert!(!has(conductor, name), "Conductor received {name}");
	}
}

/// Run a conducted Skill-authoring Participant whose Agent version binds Shell,
/// file reads and (when `bind_skill`) one Registry Skill, then drive its
/// capability search (#1339). Returns the harness.
async fn conducted_skill_author(p: &Pod, bind_skill: bool) -> aidash_server::harness::Harness {
	let address =
		aidash_domain::nodes::NodeAddress::derived(p.f.config.deployment.as_str(), "acme");
	let mut policy: aidash_domain::policy::PolicyBundle =
		serde_json::from_value(p.policy.clone()).unwrap();
	aidash_application::registry::system::install_subjects(&mut policy, &address);
	policy.subjects.insert(
		aidash_server::domain::qualified_agent(&address, "skill-author", "1.0.0"),
		aidash_domain::policy::Subject {
			kind: aidash_domain::policy::SubjectKind::Agent,
			node: Some(address.node.clone()),
			groups: Default::default(),
			roles: Default::default(),
			enabled: true,
			delegated_by: None,
			attributes: json!({}),
		},
	);
	common::replace_policy(&p.f.store, "acme", json!(policy)).await;
	let skill = |id: &str, name: &str| {
		json!({
			"id":id,"version":"1.0.0","kind":"skill","name":{"en":name},
			"description":{"en":"Prepare the requested document."},"schema":{},
			"config":{"instructions":"Check the supporting file before drafting.",
				"files":[{"path":"references/checklist.md","content":"Check both editions against the signed report."}]}
		})
	};
	let guide = skill("author-guide", "Author guide");
	let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	let mut author =
		crate::common::registry_entry(&p.f.registry, &tenant, "research", "1.0.0").await;
	author.id = "skill-author".into();
	author.version = "1.0.0".into();
	author.binding_normalization = None;
	let mut bindings = vec![json!({
		"kind":"tool",
		"target":{"registry_deployment":p.f.config.deployment,"id":"aidash.shell","version":"1.1.0"},
		"alias":"shell","narrow":{}
	})];
	if bind_skill {
		bindings.insert(
			0,
			json!({
				"kind":"skill",
				"target":{"registry_deployment":p.f.config.deployment,"id":"author-guide","version":"1.0.0"},
				"narrow":{}
			}),
		);
	}
	author.config["bindings"] = json!(bindings);
	// Keep the Skill-support tools, but disable built-in Skills so the test
	// inventories only the custom Skill this Agent may bind.
	author.config["remove_default"] = json!(
		aidash_domain::exposure::ExposurePolicy::Deferred
			.default_tools()
			.into_iter()
			.filter(|name| !matches!(*name, "file_read" | "skill_asset_read"))
			.chain(
				aidash_domain::registry::bindings::builtin_skills::IDS
					.iter()
					.copied()
			)
			.collect::<Vec<_>>()
	);
	author.config["exposure"] = json!({"version":"deferred@1"});
	for entry in [
		guide,
		skill("unrelated-guide", "Unrelated guide"),
		json!(author),
	] {
		let (status, registered) = p.post("/api/registry", entry.clone()).await;
		assert_eq!(status, 200, "{registered}");
		let (status, approved) = p
			.post(
				"/api/authorization/acme/catalog/approvals",
				json!({"node":address.node,"approvals":[{"entry":{"id":entry["id"],"version":entry["version"]},"expected_revision":0,"enabled":true}]}),
			)
			.await;
		assert_eq!(status, 200, "{approved}");
	}
	let doc = json!({
		"participants":[{"id":"worker","agent":"skill-author@1.0.0","why":"standard"}],
		"threads":[],
		"entry_points":["worker"],"exit_points":["worker"],"why_entry_exit":"standard"
	});
	let (status, opened) = p
		.post(
			"/api/threads",
			json!({
				"request":"Read the authoring instructions and checklist.",
				"node":address.node,
				"task_model":{"model":{"id":"model","version":"1.0.0"}}
			}),
		)
		.await;
	assert_eq!(status, 200, "{opened}");
	p.runner.script([
		call("agent_discover", json!({})),
		call(
			"goal_propose",
			json!({"goal":"Read the authoring instructions and checklist."}),
		),
		call("topology_apply", json!({"document":doc.to_string()})),
		call(
			"work_handoff",
			json!({"instruction":"Read your Skill and its checklist."}),
		),
		call("capability_search", json!({})),
	]);
	let harness = aidash_server::harness::Harness {
		federation: p.f.clone(),
	};
	let deadline = tokio::time::Instant::now() + Duration::from_secs(90);
	loop {
		let runs = aidash_server::database::test_root(async |outside| {
			p.f.store.runs(outside, &TEST_FIXTURE).await
		})
		.await
		.unwrap();
		if runs
			.iter()
			.any(|run| run.agent_id == aidash_domain::tool::conductor::ID && run.recovery.team_wait)
		{
			break;
		}
		assert!(
			tokio::time::Instant::now() < deadline,
			"Conducted Runs stalled: {:?}",
			runs.iter()
				.map(|run| (&run.agent_id, run.phase(), &run.causes))
				.collect::<Vec<_>>()
		);
		if !harness.worker_once().await.unwrap() {
			tokio::time::sleep(Duration::from_millis(30)).await;
		}
	}
	harness
}

#[rstest::rstest]
#[tokio::test]
async fn a_conducted_skill_author_limited_to_shell_and_reads_loads_its_skill(#[future] pod: Pod) {
	let p = pod.await;
	let _capabilities = CapabilityWorker::start(&p);
	let harness = conducted_skill_author(&p, true).await;
	let search =
		participant_tool_result(&p, &harness, "skill-author", "capability_search", 0).await;
	let found = search["results"].as_array().expect("capability results");
	assert!(
		!found
			.iter()
			.any(|result| result["name"] == "Unrelated guide"),
		"{search}"
	);
	let guide = found
		.iter()
		.find(|result| result["name"] == "Author guide")
		.unwrap_or_else(|| panic!("Missing bound Skill in {search}"));
	let load = |entry: &Value| call("capability_load", json!({"alias":entry["alias"]}));
	p.runner.script(
		["shell", "file_read"]
			.into_iter()
			.map(|alias| {
				found
					.iter()
					.find(|entry| entry["alias"] == alias)
					.unwrap_or_else(|| panic!("Missing {alias} in {search}"))
			})
			.chain([guide])
			.map(load),
	);
	let loaded_aliases = ["shell", "file_read", guide["alias"].as_str().unwrap()];
	for (index, alias) in loaded_aliases.into_iter().enumerate() {
		let result =
			participant_tool_result(&p, &harness, "skill-author", "capability_load", index).await;
		assert_eq!(result["status"], "loaded", "{alias}: {result}");
	}
	p.runner.script([call(
		"skill_asset_read",
		json!({"alias":guide["alias"],"path":"references/checklist.md"}),
	)]);
	let asset = participant_tool_result(&p, &harness, "skill-author", "skill_asset_read", 0).await;
	assert_eq!(
		asset["content"], "Check both editions against the signed report.",
		"{asset}"
	);
	// The request that carried the loaded Skill offered Shell and file reads but
	// none of the default tools the Agent version removed.
	let requests = p.runner.lock().model_requests.clone();
	let loaded_request = requests
		.iter()
		.find(|request| {
			request["messages"]
				.to_string()
				.contains("Check the supporting file before drafting.")
		})
		.unwrap_or_else(|| panic!("the loaded Skill never reached a request: {requests:?}"));
	let tools: Vec<&str> = loaded_request["tools"]
		.as_array()
		.unwrap()
		.iter()
		.map(|tool| tool["function"]["name"].as_str().unwrap())
		.collect();
	for expected in ["shell", "file_read", "skill_asset_read"] {
		assert!(
			tools.contains(&expected),
			"{expected} was absent: {tools:?}"
		);
	}
	for removed in [
		"file_search",
		"drive_search",
		"attachment_copy",
		"task_create",
		"agent_discover",
		"thread_observe",
	] {
		assert!(
			!tools.contains(&removed),
			"{removed} was offered: {tools:?}"
		);
	}
	p.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn a_conducted_participant_without_the_skill_binding_cannot_load_it(#[future] pod: Pod) {
	let p = pod.await;
	let _capabilities = CapabilityWorker::start(&p);
	let harness = conducted_skill_author(&p, false).await;
	let search =
		participant_tool_result(&p, &harness, "skill-author", "capability_search", 0).await;
	let found = search["results"].as_array().expect("capability results");
	assert!(
		!found.iter().any(|result| result["kind"] == "skill"),
		"an unbound Skill was discovered: {search}"
	);
	assert!(
		!found.iter().any(|result| result["name"] == "Author guide"),
		"{search}"
	);
	// The alias names a Skill that the Agent did not bind, so the catalog cannot
	// load it even though the Skill is approved on this Node.
	p.runner.script([call(
		"capability_load",
		json!({"alias":"skill_author_guide_00000000","digest":format!("sha256:{}", "a".repeat(64))}),
	)]);
	let refused = participant_tool_result(&p, &harness, "skill-author", "capability_load", 0).await;
	assert!(
		refused["error"].is_string() || refused["status"] != "loaded",
		"an unbound Skill loaded: {refused}"
	);
	p.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn goal_evidence_skips_attachment_snapshots_without_a_goal_and_preserves_staging_limits_and_publish_veto(
	#[future] pod: Pod,
) {
	let p = pod.await;
	let _worker = CapabilityWorker::start(&p);
	sqlx::query(
		"INSERT INTO core_capacity_limits (tenant, completion_attachment_files, revision, updated_at) \
		 VALUES ('acme', 1, 1, CURRENT_TIMESTAMP)",
	)
	.execute(p.f.store.pool.fixture_driver())
	.await
	.unwrap();
	p.runner
		.lock()
		.files
		.insert("report.txt".into(), b"final deliverable".to_vec());

	let new_run = async |title: &str, goal: Option<&str>| {
		let node = aidash_domain::nodes::NodeName::derived("acme");
		let (status, opened) = p
			.post(
				"/api/threads",
				json!({
					"title": title,
					"request": "Complete the work",
					"goal": goal,
					"target_kind": "node",
					"target": {"id": node, "version": "1"}
				}),
			)
			.await;
		assert_eq!(status, 200, "{opened}");
		let task_id: Uuid = serde_json::from_value(opened["task"]["id"].clone()).unwrap();
		let (status, delegated) = p
			.post(
				&format!("/api/tasks/{task_id}/delegate"),
				json!({
					"node_id": p.f.config.deployment,
					"agent": {"id": "research", "version": "1.1.0"}
				}),
			)
			.await;
		assert_eq!(status, 200, "{delegated}");
		aidash_server::database::test_root(async |outside| {
			p.f.store.runs(outside, &TEST_FIXTURE).await
		})
		.await
		.unwrap()
		.into_iter()
		.find(|run| run.task_id == task_id)
		.expect("delegated Run")
	};

	// 1. goal=None with >configured file count reaches explicit staging capacity
	// refusal with zero Runner file snapshots.
	let over_limit = new_run("Over attachment limit", None).await;
	p.runner.script([json!({
		"role": "assistant",
		"content": json!({
			"text": "Two files attached.",
			"attachments": ["missing-a.txt", "missing-b.txt"]
		})
		.to_string()
	})]);
	let failed_over = p.drive(over_limit.id).await;
	assert_eq!(failed_over.phase(), aidash_server::domain::RunPhase::Failed);
	assert_eq!(
		p.runner.calls("/v2/files/manifest"),
		0,
		"goal=None must not snapshot attachments before staging capacity checks"
	);
	assert_eq!(p.runner.calls("/v2/files/read"), 0);
	assert!(
		format!("{:?}", failed_over.causes).contains("completion_attachment_files"),
		"expected explicit completion_attachment_files refusal, got {:?}",
		failed_over.causes
	);

	// 2. goal=None with a valid single file stages once and publishes.
	let single_no_goal = new_run("Single file without goal", None).await;
	p.runner.script([json!({
		"role": "assistant",
		"content": json!({
			"text": "One file attached.",
			"attachments": ["report.txt"]
		})
		.to_string()
	})]);
	let completed_no_goal = p.drive(single_no_goal.id).await;
	assert_eq!(
		completed_no_goal.phase(),
		aidash_server::domain::RunPhase::Completed,
		"{:?}",
		completed_no_goal.causes
	);
	assert_eq!(
		p.runner.calls("/v2/files/manifest"),
		1,
		"valid single file without a Goal must be snapshotted/staged once, not twice"
	);
	assert_eq!(p.runner.calls("/v2/files/read"), 1);
	let (status, history) = common::get(
		&p.app,
		&p.token,
		&format!("/api/threads/{}/message-history", single_no_goal.thread_id),
	)
	.await;
	assert_eq!(status, 200, "{history}");
	let published: Vec<_> = history["messages"]
		.as_array()
		.unwrap()
		.iter()
		.flat_map(|message| message["attachments"].as_array().unwrap())
		.collect();
	assert_eq!(published.len(), 1, "{history}");
	assert_eq!(published[0]["filename"], "report.txt");

	// The manifests of the attached file. The changes of the Task Layer are read
	// with a manifest of the whole Scratch Space.
	let attached = || {
		let asked = p.runner.bodies("/v2/files/manifest");
		asked.iter().filter(|body| body["root"] != ".").count()
	};
	// Identical answers and attachment metadata must still bind the judgment
	// to the exact file bytes the worker observed.
	let mut digests = Vec::new();
	for (index, bytes) in [b"final deliverable", b"other deliverable"]
		.into_iter()
		.enumerate()
	{
		p.runner
			.lock()
			.files
			.insert("report.txt".into(), bytes.to_vec());
		// The Agent wrote the file in its own Layer. The changes of that Layer are
		// evidence too, so placing it during the judgment would change them.
		let with_goal = new_run("Single file with goal", Some("Attach report.txt")).await;
		let with_goal = p.place(with_goal).await.run;
		let snapshots = attached();
		p.runner.script([
			json!({
				"role": "assistant",
				"content": json!({
					"text": "Attached for judgment.",
					"attachments": ["report.txt"]
				})
				.to_string()
			}),
			json!({
				"role": "assistant",
				"content": format!(
					"```json\n{}\n```",
					json!({"verdict": "met", "reason": "report.txt attachment evidence verified"})
				)
			}),
		]);
		let completed_with_goal = p.drive(with_goal.id).await;
		assert_eq!(
			completed_with_goal.phase(),
			aidash_server::domain::RunPhase::Completed,
			"{:?}",
			completed_with_goal.causes
		);
		assert_eq!(
			attached() - snapshots,
			3,
			"with a Goal, snapshot before the judgment, after it and for staging"
		);
		assert_eq!(p.runner.calls("/v2/files/read"), 2 + index);
		let record = completed_with_goal
			.context
			.goal_judging
			.last
			.as_ref()
			.unwrap();
		digests.push(
			record
				.input_digest
				.clone()
				.expect("persisted Goal judge input digest"),
		);
	}
	assert_ne!(
		digests[0], digests[1],
		"same-size file changes must affect judgment evidence"
	);
	let judge_seen = p.runner.lock().model_requests.iter().any(|req| {
		let text = req["messages"].to_string();
		text.contains("You judge whether a task's Goal has been met") && text.contains("report.txt")
	});
	assert!(
		judge_seen,
		"Goal judge request must carry attachment evidence"
	);

	// 4. goal=None retains the unresolved-publication veto.
	let vetoed = new_run("Unresolved publish veto", None).await;
	let veto_worker = Uuid::new_v4();
	let mut leased =
		p.f.store
			.lease_run(veto_worker, 30)
			.await
			.unwrap()
			.expect("lease vetoed Run");
	assert_eq!(leased.id, vetoed.id);
	leased
		.context
		.publish_failures
		.push(aidash_domain::goal::evidence::PublishAttempt {
			destination: "drive:acme/reports/out.txt".into(),
			at: chrono::Utc::now(),
			failure: Some(aidash_domain::goal::evidence::PublishFailure {
				code: "CONFLICT".into(),
				message: "base version moved".into(),
			}),
		});
	p.f.store
		.save_run(
			&TEST_FIXTURE,
			&leased,
			veto_worker,
			aidash_domain::run_state::RunEventKind::SourcesObserved,
		)
		.await
		.unwrap();
	p.f.store
		.release_lease(&TEST_FIXTURE, vetoed.id, veto_worker)
		.await
		.unwrap();
	p.runner
		.script([json!({"role": "assistant", "content": "Stopping without retrying publish."})]);
	let finished_veto = p.drive(vetoed.id).await;
	assert_eq!(
		finished_veto.phase(),
		aidash_server::domain::RunPhase::Failed
	);
	assert!(
		finished_veto
			.context
			.final_completion
			.as_ref()
			.and_then(|completion| completion.harness_failure.as_ref())
			.is_some(),
		"unresolved publication attempt must still veto completion when goal=None"
	);

	p.close().await;
}
