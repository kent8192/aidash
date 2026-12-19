use super::*;
use reinhardt_test::msw::{MockResponse, MockServiceWorker, rest};

pub(super) async fn provider(script: &ModelScript) -> MockServiceWorker {
	let worker = MockServiceWorker::new();
	worker.handle(rest::get("/v1/models/fixture/endpoints").respond(MockResponse::json(json!({
		"data":{"architecture":{"input_modalities":["text","image"]},"endpoints":[{"tag":"fixture/verified","context_length":128000}]}
	}))));
	worker.handle(
		rest::get("/v1/endpoints/zdr").respond(MockResponse::json(json!({
			"data":[{"model_id":"fixture","tag":"fixture/verified","safety_retention":false}]
		}))),
	);
	let calls = script.material_calls.clone();
	let round = AtomicUsize::new(0);
	worker.handle(rest::post("/v1/chat/completions").respond_with(move |request| {
		let body: Value = request.body_json().unwrap();
		if let Some(input) = reflection_input(&body) {
			let unit = &input["context"][0];
			let answer = json!({"step":"answer","reflection":{
				"text":"The report cites an admitted participant fact.",
				"evidence":[{"kind":"unit","bank":unit["bank"],"id":unit["id"],"revision":unit["revision"]}]
			}});
			return MockResponse::json(json!({
				"choices":[{"index":0,"finish_reason":"stop","message":{"role":"assistant","content":answer.to_string()}}],
				"usage":{"prompt_tokens":5,"completion_tokens":3}
			}));
		}
		let round = round.fetch_add(1, Ordering::Relaxed) + 1;
		let (reason, message) = match calls.try_lock().unwrap().pop_front() {
			Some((name, arguments)) => (
				"tool_calls",
				json!({"role":"assistant","tool_calls":[{"id":format!("material-{round}"),"type":"function","function":{"name":name,"arguments":arguments.to_string()}}]}),
			),
			None => ("stop", json!({"role":"assistant","content":"Done."})),
		};
		MockResponse::json(json!({"choices":[{"index":0,"finish_reason":reason,"message":message}],"usage":{"prompt_tokens":1,"completion_tokens":1}}))
	}));
	worker.handle(rest::post("/v1/embeddings").respond_with(|request| {
		assert!(!request.headers.contains_key("authorization"));
		let body: Value = request.body_json().unwrap();
		MockResponse::json(json!({"model":body["model"],"data":[{"index":0,"embedding":[1.0,0.0,0.0]}],"usage":{"prompt_tokens":1,"total_tokens":1}}))
	}));
	worker.start().await;
	worker
}

#[rstest::rstest]
#[tokio::test]
async fn e2e_knowledge_remote_run_cannot_copy_a_home_attachment_to_receiver_scratch(
	#[future(awt)]
	#[with(false, false, false, false, (false, false, 32), false, false, false, true, true, true)]
	scoped_pair: Pair,
) {
	let p = scoped_pair;
	let thread =
		p.a.store
			.task(&TEST_FIXTURE, p.task)
			.await
			.unwrap()
			.thread_id;
	let mut tools = aidash_domain::federation::tool_lists::DEFAULT_TOOLS.to_vec();
	tools.push("attachment_copy");
	receiver_material::set_lists(&p.a, &p.b, &tools, 1).await;
	receiver_material::set_lists(&p.b, &p.a, &tools, 1).await;
	let home_reader = common::issued_credential(&p.a.store, "acme", "alice").await;
	let (status, mapping) = common::set_peer_mapping(&p.a, "acme", "alice", json!({
		"node":aidash_domain::nodes::NodeName::derived("acme"),"source_node":node_of(&p.b),
		"source_subject":"alice","credential_id":home_reader["credential"]["id"],"enabled":true,"expected_revision":0
	})).await;
	assert_eq!(status, 200, "{mapping}");

	let bytes = b"Data from the report";
	let (status, original) = common::tus_attach(
		&p.aa,
		&p.token,
		&thread.to_string(),
		"input.txt",
		"text/plain",
		bytes,
	)
	.await;
	assert_eq!(status, 200, "{original}");
	let (status, posted) = request(&p.aa, &p.token, "POST", &format!("/api/threads/{thread}/channel-messages"), json!({
		"content":"Please attach the report","idempotency_key":Uuid::new_v4(),"attachment_ids":[original["id"]]
	})).await;
	assert_eq!(status, 200, "{posted}");

	p.model
		.material_calls
		.lock()
		.await
		.extend([("thread_observe".into(), json!({}))]);
	let observed = receiver_material::read_result(&p, 1).await;
	assert!(
		observed
			.to_string()
			.contains(original["id"].as_str().unwrap()),
		"{observed}"
	);
	let fetched = p.peers.attachment_fetches.load(Ordering::Acquire);
	p.model.material_calls.lock().await.push_back((
		"attachment_copy".into(),
		json!({"id":original["id"],"path":"report.txt","idempotency_key":Uuid::new_v4()}),
	));
	let copied = receiver_material::read_result(&p, 2).await;
	assert_eq!(copied["status"], "refused", "{copied}");
	assert_eq!(copied["error"]["code"], "copy_would_disclose", "{copied}");
	assert_eq!(p.peers.attachment_fetches.load(Ordering::Acquire), fetched);
	p.close().await;
}

#[rstest::rstest]
#[ignore = "fixture registers retired native memory roles; see #1277"]
#[tokio::test]
async fn e2e_knowledge_task_participant_changes_require_the_observed_assignment(
	#[future(awt)]
	#[with(true, false, false, true, (false, false, 32), false, false, false, false, false, true)]
	scoped_pair: Pair,
) {
	let p = scoped_pair;
	let native = p.native.as_ref().unwrap();
	let thread =
		p.a.store
			.task(&TEST_FIXTURE, p.task)
			.await
			.unwrap()
			.thread_id;
	// A Task uses a logical participant only through an observed, open Task revision.
	let selected = &native["selection"];
	let (status, page) = common::get(
		&p.aa,
		&p.token,
		&format!("/api/threads/{thread}/memory/participants"),
	)
	.await;
	assert_eq!(status, 200, "{page}");
	assert!(
		page["items"]
			.as_array()
			.unwrap()
			.iter()
			.any(|item| item["id"] == selected["participant"]
				&& item["revision"] == selected["expected_revision"]),
		"{page}"
	);
	let (status, open) = request(
		&p.aa,
		&p.token,
		"POST",
		&format!("/api/threads/{thread}/tasks"),
		json!({"title":"Assigned research","description":"Use the participant memory"}),
	)
	.await;
	assert_eq!(status, 200, "{open}");
	let path = format!(
		"/api/threads/{thread}/tasks/{}/memory-participant",
		open["id"].as_str().unwrap()
	);
	let current = json!({"participant_id":selected["participant"],"participant_revision":selected["expected_revision"]});
	let assign = async |task_revision: &Value, expected: &Value, target: &Value| {
		common::post(
			&p.aa,
			&p.token,
			&path,
			json!({"task_revision":task_revision,"expected":expected,"target":target}),
		)
		.await
	};
	let (status, unassigned) = common::get(&p.aa, &p.token, &path).await;
	assert_eq!(status, 200, "{unassigned}");
	assert_eq!(
		unassigned,
		json!({"task_revision":open["revision"],"participant":null})
	);
	let revision = &open["revision"];
	let (status, body) = assign(
		&json!(revision.as_i64().unwrap() + 1),
		&Value::Null,
		&current,
	)
	.await;
	assert_eq!(status, 409, "{body}");
	assert!(
		body.to_string()
			.contains("requires the observed open Task revision"),
		"{body}"
	);
	let foreign = json!({"participant_id":Uuid::new_v4(),"participant_revision":1});
	let (status, body) = assign(revision, &Value::Null, &foreign).await;
	assert_eq!(status, 403, "{body}");
	for _ in 0..2 {
		// Repeating the observed change returns the same assignment.
		let (status, assigned) = assign(revision, &Value::Null, &current).await;
		assert_eq!(status, 200, "{assigned}");
		assert_eq!(assigned, current);
	}
	let (status, shown) = common::get(&p.aa, &p.token, &path).await;
	assert_eq!(status, 200, "{shown}");
	assert_eq!(shown["participant"], current);
	let mut newer = current.clone();
	newer["participant_revision"] = json!(selected["expected_revision"].as_i64().unwrap() + 1);
	let (status, body) = assign(revision, &current, &newer).await;
	assert_eq!(status, 409, "{body}");
	assert!(
		body.to_string()
			.contains("logical participant revision changed"),
		"{body}"
	);
	let (status, body) = assign(revision, &Value::Null, &Value::Null).await;
	assert_eq!(status, 409, "{body}");
	assert!(
		body.to_string()
			.contains("observed participant assignment changed"),
		"{body}"
	);
	let (status, cleared) = assign(revision, &current, &Value::Null).await;
	assert_eq!(status, 200, "{cleared}");
	assert_eq!(cleared, Value::Null);
	let (status, shown) = common::get(&p.aa, &p.token, &path).await;
	assert_eq!(status, 200, "{shown}");
	assert_eq!(shown["participant"], Value::Null);
	p.close().await;
}
