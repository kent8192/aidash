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

fn reflection_input(model_request: &Value) -> Option<Value> {
	let input =
		serde_json::from_str::<Value>(model_request["messages"][1]["content"].as_str()?).ok()?;
	input["context"].is_array().then_some(input)
}

#[rstest::rstest]
#[tokio::test]
async fn e2e_knowledge_remote_memory_reads_home_and_refuses_unverifiable_writes(
	#[future(awt)]
	#[with(true, false, false, true, (false, false, 32), false, false, false, true, false, true)]
	scoped_pair: Pair,
) {
	let p = scoped_pair;
	let native = p.native.as_ref().unwrap();
	let unit: Uuid = serde_json::from_value(native["private"].clone()).unwrap();
	p.model.material_calls.lock().await.push_back((
		"memory_recall".into(),
		json!({"text":"research","time":null,"kinds":[],"max_tokens":8192}),
	));

	let recalled = receiver_material::read_result(&p, 1).await;
	assert_eq!(recalled["result"], "recall", "{recalled}");
	assert_eq!(recalled["value"]["status"], "ready", "{recalled}");
	assert!(
		recalled["value"]["units"]
			.as_array()
			.unwrap()
			.iter()
			.any(|row| row["id"] == json!(unit)
				&& row["content"]["text"]
					.as_str()
					.unwrap()
					.starts_with("Native private claim")),
		"{recalled}"
	);
	// The Home has no local Run whose model can authorize a reflection.
	// The peer cannot fall back to a Registry role or the receiver's credential.
	let (status,refused)=common::peer_request(
        &p.aa,(&p.b,"acme"),&node_of(&p.a).parse().unwrap(),"",
        "/federation/v0.1/scoped/execution/commands",
        json!({"grant_id":p.grant,"admission_id":p.admission,"operation":"memory_reflect","data":{
            "run_id":p.admission,"key":"no-home-model","query":{"text":"research","time":null,"kinds":[],"max_tokens":8192}
        }}),
    ).await;
	assert_eq!(status, 403, "{refused}");

	// ADR 0126: the Home writes only what it can verify into the participant bank.
	let peer_mutate = async |key: &str, changes: Value| {
		common::peer_request(
			&p.aa,
			(&p.b, "acme"),
			&node_of(&p.a).parse().unwrap(),
			"",
			"/federation/v0.1/scoped/execution/commands",
			json!({"grant_id":p.grant,"admission_id":p.admission,"operation":"memory_mutate","data":{
				"run_id":p.admission,"key":key,"changes":changes
			}}),
		)
		.await
	};
	let (status, refused) = peer_mutate(
		"refuse-shared-delete",
		json!([{"operation":"delete","id":native["shared"],"expected_revision":1}]),
	)
	.await;
	assert_eq!(status, 403, "{refused}");
	let content = |text: &str, verification: &str, evidence: Value| json!({"text":text,"kind":"world","learning":"fact","verification":verification,"entities":[],"evidence":evidence,"links":[]});
	let asserted = Uuid::new_v4();
	let (status, body) = peer_mutate(
		"refuse-asserted-truth",
		json!([{"operation":"add","id":asserted,"content":content("Asserted by the receiver","supported",json!([]))}]),
	)
	.await;
	assert_eq!(status, 403, "{body}");
	let journal = Uuid::new_v4();
	let (status, body) = peer_mutate(
		"refuse-remote-journal",
		json!([{"operation":"add","id":journal,"content":content(
			"Cites the remote Journal","recorded",
			json!([{"kind":"journal_range","run_id":p.admission,"from_seq":0,"through_seq":1}]),
		)}]),
	)
	.await;
	assert_eq!(status, 400, "{body}");
	assert!(
		body.to_string()
			.contains("does not hold the Journal of a Run that executes on another Node"),
		"{body}"
	);
	let (status, body) = peer_mutate(
		"refuse-unknown-unit",
		json!([{"operation":"delete","id":Uuid::new_v4(),"expected_revision":1}]),
	)
	.await;
	assert_eq!(status, 403, "{body}");
	// A replay cannot acquire authority to write a fact without a Home Journal.
	let replayed = Uuid::new_v4();
	for _ in 0..2 {
		let (status,body) = peer_mutate("replayed-write",json!([{"operation":"add","id":replayed,"content":content("Replayed receiver fact","recorded",json!([]))}])).await;
		assert_eq!(status, 400, "{body}");
		assert!(body.to_string().contains("does not hold the Journal"));
	}
	let rows: Vec<(Uuid, i64, bool)> = sqlx::query_as(
		"SELECT id, revision, deleted FROM memory_units WHERE id = ANY($1) ORDER BY revision",
	)
	.bind(vec![asserted, journal, replayed])
	.fetch_all(p.a.store.pool.fixture_driver())
	.await
	.unwrap();
	assert!(rows.is_empty(), "{rows:?}");

	// The owner can inspect charges for the participant bank.
	let thread =
		p.a.store
			.task(&TEST_FIXTURE, p.task)
			.await
			.unwrap()
			.thread_id;
	let operate = async |action: Value| {
		common::post(
			&p.aa, &p.token, &format!("/api/threads/{thread}/memory/operate"),
			json!({"operation_id":Uuid::new_v4(),"provider":native["provider"],"bank":native["bank"],"action":action}),
		).await
	};
	let (status, usage) = operate(json!({"action":"usage","after":null})).await;
	assert_eq!(status, 200, "{usage}");
	assert_eq!(usage["result"], "usage", "{usage}");
	let charged = usage["value"]["items"].as_array().unwrap();
	assert!(!charged.is_empty(), "{usage}");
	assert!(
		charged
			.iter()
			.all(|item| item["calls"].as_i64().unwrap() >= 1),
		"{usage}"
	);
	assert_eq!(usage["value"]["next"], Value::Null);
	let (status, tail) =
		operate(json!({"action":"usage","after":charged.last().unwrap()["id"]})).await;
	assert_eq!(status, 200, "{tail}");
	assert_eq!(tail["value"], json!({"items":[], "next":null}));
	let provider = p._msw_provider.as_ref().unwrap();
	let calls = provider.all_calls().len();
	let (status, empty_budget) = operate(json!({
		"action":"recall", "query":{"text":"research","time":null,"kinds":[],"max_tokens":0}
	}))
	.await;
	assert_eq!(status, 200, "{empty_budget}");
	assert_eq!(
		empty_budget,
		json!({"result":"recall","value":{"status":"no_space"}})
	);
	let (status, invalid) = operate(json!({
		"action":"recall", "query":{"text":"  ","time":null,"kinds":[],"max_tokens":32}
	}))
	.await;
	assert_eq!(status, 400, "{invalid}");
	assert_eq!(invalid["error"], "invalid bounded memory query");
	assert_eq!(
		provider.all_calls().len(),
		calls,
		"refused or empty-budget recall must dispatch no model calls"
	);

	let on_home: bool = sqlx::query_scalar("SELECT NOT deleted FROM memory_units WHERE id = $1")
		.bind(unit)
		.fetch_one(p.a.store.pool.fixture_driver())
		.await
		.unwrap();
	let shared: bool = sqlx::query_scalar("SELECT NOT deleted FROM memory_units WHERE id = $1")
		.bind(serde_json::from_value::<Uuid>(native["shared"].clone()).unwrap())
		.fetch_one(p.a.store.pool.fixture_driver())
		.await
		.unwrap();
	assert!(on_home && shared);
	let receiver: i64 = sqlx::query_scalar("SELECT count(*) FROM memory_units WHERE id = $1")
		.bind(unit)
		.fetch_one(p.b.store.pool.fixture_driver())
		.await
		.unwrap();
	assert_eq!(receiver, 0);
	let reflection = provider
		.all_calls()
		.iter()
		.filter_map(|call| {
			call.body_json::<Value>()
				.ok()
				.and_then(|body| reflection_input(&body))
		})
		.collect::<Vec<_>>();
	assert!(
		reflection.is_empty(),
		"a refused peer reflection cannot dispatch a model"
	);
	provider.verify();
	p.close().await;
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
#[tokio::test]
async fn e2e_knowledge_memory_history_keeps_audit_revisions_and_withholds_deleted_content(
	#[future(awt)]
	#[with(true, false, false, true, (false, false, 32), false, false, false, true, false, true)]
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
	let base = format!("/api/threads/{thread}/memory");
	let unit = native["private"].clone();
	let operate = async |action: Value| {
		common::post(
			&p.aa, &p.token, &format!("{base}/operate"),
			json!({"operation_id":Uuid::new_v4(),"provider":native["provider"],"bank":native["bank"],"action":action}),
		).await
	};
	let mutate = async |operation_id: Uuid, change: Value| {
		common::post(
			&p.aa, &p.token, &format!("{base}/units/mutate"),
			json!({"operation_id":operation_id,"provider":native["provider"],"bank":native["bank"],"changes":[change]}),
		).await
	};
	let history = |revision, before| json!({"action":"history","id":unit,"expected_revision":revision,"before":before});
	let (status, initial) = operate(history(1, None::<i64>)).await;
	assert_eq!(status, 200, "{initial}");
	assert_eq!(initial["value"][0]["revision"], 1, "{initial}");
	// History is read through the bank that holds the unit, and only for units that exist.
	for foreign in [native["shared"].clone(), json!(Uuid::new_v4())] {
		let (status, body) =
			operate(json!({"action":"history","id":foreign,"expected_revision":1,"before":null}))
				.await;
		assert_eq!(status, 403, "{body}");
	}
	let mut content = initial["value"][0]["content"].clone();
	assert!(
		content["text"]
			.as_str()
			.unwrap()
			.starts_with("Native private claim")
	);
	content["text"] = json!("Corrected research claim");
	let corrected = Uuid::new_v4();
	let correction =
		json!({"operation":"correct","id":unit,"expected_revision":1,"content":content});
	let (status, changed) = mutate(corrected, correction.clone()).await;
	assert_eq!(status, 200, "{changed}");
	let (status, repeated) = mutate(corrected, correction.clone()).await;
	assert_eq!(status, 200, "{repeated}");
	assert_eq!(repeated, changed);

	let (status, stale) = operate(history(1, None::<i64>)).await;
	assert_eq!(status, 409, "{stale}");
	assert!(
		stale
			.to_string()
			.contains("observed memory history revision changed"),
		"{stale}"
	);
	let (status, past) = operate(history(2, Some(2))).await;
	assert_eq!(status, 200, "{past}");
	let past = past["value"].as_array().unwrap();
	assert_eq!(past.len(), 1, "{past:?}");
	assert_eq!(past[0]["content"], initial["value"][0]["content"]);

	let impact = async || {
		let (status, body) = common::post(
			&p.aa,
			&p.token,
			&format!("{base}/units/impact"),
			json!({"provider":native["provider"],"bank":native["bank"],"units":[unit]}),
		)
		.await;
		assert_eq!(status, 200, "{body}");
		assert_eq!(body["units"].as_array().unwrap().len(), 1, "{body}");
		let row = &body["units"][0];
		assert_eq!(row["id"], unit, "{row}");
		if !row["readable_revision"].is_null() {
			assert!(row["person_deletion"].is_object(), "{row}");
		}
		assert!(
			!body.to_string().contains("Corrected research claim"),
			"{body}"
		);
		row["readable_revision"].clone()
	};
	assert_eq!(impact().await, 2);

	let (status, deleted) = mutate(
		Uuid::new_v4(),
		json!({"operation":"delete","id":unit,"expected_revision":2}),
	)
	.await;
	assert_eq!(status, 200, "{deleted}");
	assert_eq!(impact().await, Value::Null);
	let (status, obsolete) = mutate(corrected, correction).await;
	assert_eq!(status, 409, "{obsolete}");
	assert!(
		obsolete
			.to_string()
			.contains("its result has since changed"),
		"{obsolete}"
	);
	assert!(
		!obsolete.to_string().contains("Corrected research claim"),
		"{obsolete}"
	);
	let (status, audit) = operate(history(3, None::<i64>)).await;
	assert_eq!(status, 200, "{audit}");
	let revisions = audit["value"].as_array().unwrap();
	assert_eq!(
		revisions
			.iter()
			.map(|row| row["revision"].as_i64().unwrap())
			.collect::<Vec<_>>(),
		[3, 2, 1]
	);
	assert!(
		revisions.iter().all(|row| row["content"].is_null()),
		"{audit}"
	);

	let (status, inspected) = operate(json!({"action":"inspect","after":null})).await;
	assert_eq!(status, 200, "{inspected}");
	let items = inspected["value"]["items"].as_array().unwrap();
	let tombstone = items.iter().find(|item| item["id"] == unit).unwrap();
	assert_eq!(tombstone["revision"], 3);
	assert_eq!(tombstone["deleted"], true);
	assert_eq!(tombstone["disclosure_current"], false);
	assert!(
		inspected["value"]["purge_jobs"]
			.as_array()
			.unwrap()
			.iter()
			.any(|job| job["unit_id"] == unit && job["revision"] == 3),
		"{inspected}"
	);

	p.close().await;
}

#[rstest::rstest]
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
		json!({"parent_id":p.task,"title":"Assigned research","description":"Use the participant memory"}),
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
