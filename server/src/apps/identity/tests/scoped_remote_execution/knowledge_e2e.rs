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
	worker.handle(rest::post("/v1/chat/completions").respond_with(move |_| {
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
	#[with(false, false, false, false, false, false, false, true, true, true)]
	scoped_pair: Pair,
) {
	let p = scoped_pair;
	let thread = aidash_server::database::test_root(async |outside| {
		p.a.store.task(outside, &TEST_FIXTURE, p.task).await
	})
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
	let (status, posted) = p.aa.post_as(
		&p.token,
		&format!("/api/threads/{thread}/channel-messages"),
		json!({
		"content":"Please attach the report","idempotency_key":Uuid::new_v4(),"attachment_ids":[original["id"]]
	}),
	).await;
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
	assert_eq!(copied["status"], "rejected", "{copied}");
	assert_eq!(copied["error"]["code"], "copy_would_disclose", "{copied}");
	assert_eq!(p.peers.attachment_fetches.load(Ordering::Acquire), fetched);
	p.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn e2e_knowledge_task_participant_changes_require_the_observed_assignment(
	#[future(awt)]
	#[with(false, false, false, true)]
	scoped_pair: Pair,
) {
	let p = scoped_pair;
	let thread = aidash_server::database::test_root(async |outside| {
		p.a.store.task(outside, &TEST_FIXTURE, p.task).await
	})
	.await
	.unwrap()
	.thread_id;
	// A Task uses a logical participant only through an observed, open Task revision.
	let (status, participant) =
		p.aa.post_as(
			&p.token,
			&format!("/api/threads/{thread}/memory/participants"),
			json!({"agent":{"id":"research","version":"1.0.0"}}),
		)
		.await;
	assert_eq!(status, 200, "{participant}");
	let selected =
		json!({"participant":participant["id"],"expected_revision":participant["revision"]});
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
	let (status, open) = p.aa.post_as(
		&p.token,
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

/// Block grant preparation on a participant update. While it waits, a writer
/// must still be able to acquire the index row immediately (ADR 0256).
async fn prepare_behind_participant(
	p: &Pair,
	thread: Uuid,
	participant: Uuid,
	path: &str,
	input: Value,
) -> (u16, Value) {
	use aidash_server::database::lock_order::{self, LockKey, LockMode, LockResource, NonBlocking};
	use reinhardt::query::{ExprTrait as _, QueryStatementBuilder as _};
	use std::time::Duration;
	let mut writer = p.a.store.pool.begin(&TEST_FIXTURE).await.unwrap();
	let row = lock_order::query_one(
		writer.as_mut(),
		LockResource::MemoryParticipants,
		vec![LockKey::Uuid(participant)],
		LockMode::Update,
		None,
		// orm-query-exception: hold the participant row and identify its PostgreSQL blocker.
		Query::select()
			.expr_as(Expr::cust("pg_backend_pid()"), Alias::new("pid"))
			.from(Alias::new("memory_participants"))
			.and_where(Expr::col("id").eq(Expr::value(participant)))
			.to_owned(),
	)
	.await
	.unwrap();
	let pid: i32 = row.try_get("pid").unwrap();
	let waiting = Query::select()
		.expr(Expr::cust("COUNT(*)"))
		.from(Alias::new("pg_stat_activity"))
		.and_where(Expr::cust_with_values(
			"? = ANY(pg_blocking_pids(pid))",
			[pid],
		))
		.to_string(PostgresQueryBuilder);
	let prepare = p.aa.post_as(&p.token, path, input);
	tokio::pin!(prepare);
	let observed = async {
		loop {
			let count: i64 = sqlx::query_scalar(&waiting)
				.fetch_one(p.a.store.pool.fixture_driver())
				.await
				.unwrap();
			if count > 0 {
				break;
			}
			tokio::time::sleep(Duration::from_millis(20)).await;
		}
	};
	tokio::select! {
		result = &mut prepare => panic!("grant bypassed the participant lock: {result:?}"),
		result = tokio::time::timeout(Duration::from_secs(60),observed) => result.expect("grant did not reach participant lock"),
	}
	lock_order::query_one(
		writer.as_mut(),
		LockResource::SemanticIndexes,
		vec![LockKey::Uuid(thread)],
		LockMode::Update,
		Some(NonBlocking::Nowait),
		// orm-query-exception: probe the index lock while the grant waits.
		Query::select()
			.column(Alias::new("thread_id"))
			.from(Alias::new("semantic_indexes"))
			.and_where(Expr::col("thread_id").eq(Expr::value(thread)))
			.to_owned(),
	)
	.await
	.expect("grant must not hold the index ahead of its participant");
	writer.rollback().await.unwrap();
	prepare.await
}

#[rstest::rstest]
#[tokio::test]
async fn required_home_native_grant_pins_the_unrestricted_participant(
	#[future(awt)]
	#[with(true, false, true, true)]
	scoped_pair: Pair,
) {
	let p = scoped_pair;
	let thread = aidash_server::database::test_root(async |outside| {
		p.a.store.task(outside, &TEST_FIXTURE, p.task).await
	})
	.await
	.unwrap()
	.thread_id;
	let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	let agent = json!({"id":"memory-reader","version":"1.0.0"});
	let narrowed = json!({"id":"memory-reader","version":"2.0.0"});
	for (runtime, reference) in [(&p.a, &agent), (&p.b, &agent), (&p.a, &narrowed)] {
		let mut entry =
			crate::common::registry_entry(&runtime.registry, &tenant, "research", "1.0.0").await;
		entry.binding_normalization = None;
		entry.id = reference["id"].as_str().unwrap().into();
		entry.version = reference["version"].as_str().unwrap().into();
		entry.config["exposure"] = json!({"version":"deferred@1"});
		entry.config["remove_default"] = json!([]);
		if reference == &narrowed {
			entry.config["bindings"].as_array_mut().unwrap().push(json!({
				"kind":"tool",
				"target":aidash_domain::registry::bindings::QualifiedRef::builtin(runtime.config.deployment.as_str(),"memory_read"),
				"narrow":{"scope":{"scope":["node"]}}
			}));
		}
		crate::common::register_entry(&runtime.registry, &tenant, entry.clone()).await;
		common::approve_agent(runtime, "acme", &entry).await;
	}
	let participants = format!("/api/threads/{thread}/memory/participants");
	let (status, participant) =
		common::post(&p.aa, &p.token, &participants, json!({"agent":agent})).await;
	assert_eq!(status, 200, "{participant}");
	let id: Uuid = serde_json::from_value(participant["id"].clone()).unwrap();
	let path = format!("/api/tasks/{}/remote-grants", p.task);
	let input = json!({"id":p.grant,"node_id":node_of(&p.b),"agent":agent,"ttl_seconds":3600,
		"semantic":{"mode":"required_home","embedding":{"id":"home-embedding","version":"1.0.0"},
			"native":{"participant":id,"expected_revision":participant["revision"],"provider":{"id":"aidash.memory","version":"1.0.0"}}}});
	// A denial on just the first Lookup operation must reject both banks,
	// even though memory_grep and memory_read are still allowed.
	let auth = aidash_server::authorization::Authorization {
		pool: p.a.store.pool.clone(),
	};
	let original =
		aidash_server::database::test_root(async |outside| auth.snapshot(outside, "acme").await)
			.await
			.unwrap();
	let mut denied = serde_json::to_value(&original.bundle).unwrap();
	let list = aidash_domain::registry::bindings::QualifiedRef::builtin(
		p.a.config.deployment.as_str(),
		"memory_list",
	);
	denied["policies"].as_array_mut().unwrap().push(json!({
		"id":"deny-list","effect":"deny","subjects":{"any":true},"actions":["registry.read"],
		"resources":{"kinds":["tool"],"ids":[list.resource_id()]}
	}));
	auth.replace(
		"acme",
		original.revision,
		serde_json::from_value(denied).unwrap(),
		"deployment_administrator",
	)
	.await
	.unwrap();
	let (status, refusal) = common::post(&p.aa, &p.token, &path, input.clone()).await;
	assert_eq!(status, 403, "{refusal}");
	auth.replace(
		"acme",
		live_revision(&p.a).await,
		original.bundle,
		"deployment_administrator",
	)
	.await
	.unwrap();

	let (status, prepared) = prepare_behind_participant(&p, thread, id, &path, input.clone()).await;
	assert_eq!(status, 200, "{prepared}");
	assert_eq!(
		prepared["semantic"]["native"]["selection"],
		input["semantic"]["native"]
	);
	assert_eq!(
		prepared["semantic"]["embedding"]["entry"],
		input["semantic"]["embedding"]
	);
	assert_eq!(prepared["semantic"]["index_revision"], 0);
	let (status, replay) = common::post(&p.aa, &p.token, &path, input).await;
	assert_eq!(status, 200, "{replay}");
	assert_eq!(replay, prepared);
	let (status, active) = common::post(&p.aa, &p.token, &p.activation(), json!({})).await;
	assert_eq!(status, 200, "{active}");
	let admission = active["admission_id"].clone();
	let (status, replay) = common::post(&p.aa, &p.token, &p.activation(), json!({})).await;
	assert_eq!(status, 200, "{replay}");
	assert_eq!(replay["admission_id"], admission);
	let home = common::default_node(&p.a.store, "acme").await;
	let lookup = |operation: &str, args: Value| {
		common::peer_request(
			&p.aa,
			(&p.b, "acme"),
			&home,
			"",
			"/federation/v0.1/scoped/execution/commands",
			json!({"grant_id":p.grant,"admission_id":admission,"operation":operation,"data":{"run_id":admission,"input":args}}),
		)
	};
	let (status, listed) = lookup("memory_list", json!({"scope":"personal"})).await;
	assert_eq!(status, 200, "{listed}");
	let (status, updated) = common::post(
		&p.aa,
		&p.token,
		&format!("{participants}/{id}/upgrade"),
		json!({"agent":narrowed,"expected_revision":participant["revision"]}),
	)
	.await;
	assert_eq!(status, 200, "{updated}");
	assert_eq!(updated["revision"], 2);
	for (op, args) in [
		("memory_list", json!({"scope":"personal"})),
		(
			"memory_read",
			json!({"scope":"personal","path":"personal.md"}),
		),
	] {
		let (status, body) = lookup(op, args).await;
		assert!([403, 409].contains(&status), "{op}: {status} {body}");
	}
	p.close().await;
}
