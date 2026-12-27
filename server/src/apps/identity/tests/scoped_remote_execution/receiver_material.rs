//! Receiver material is pinned and read under the live authority of a Remote Grant.
use super::*;
use aidash_domain::federation::tool_lists::DEFAULT_TOOLS;
use reinhardt::query::{ExprTrait as _, QueryStatementBuilder as _};

/// `columns` of the rows in `table` that name one record.
fn rows_naming(table: &str, columns: &[&str], kind: &str, id: Uuid) -> String {
	Query::select()
		.columns(columns.iter().map(|column| Alias::new(*column)))
		.from(Alias::new(table))
		.and_where(Expr::col("resource_kind").eq(Expr::value(kind)))
		.and_where(Expr::col("resource_id").eq(Expr::value(id)))
		.to_string(PostgresQueryBuilder)
}

fn registration_path(peer: &Federation) -> String {
	let node = aidash_domain::nodes::NodeName::derived("acme");
	let peer = node_of(peer).replace(':', "%3A").replace('/', "%2F");
	format!("/api/tenants/acme/nodes/{node}/registrations/{peer}")
}

pub(super) async fn set_lists(f: &Federation, peer: &Federation, tools: &[&str], revision: i64) {
	let administrator = common::BrowserMapping::new(f, "acme", "alice").await;
	let path = format!("{}/tool-lists", registration_path(peer));
	let (status, body) = administrator
		.send(
			"PUT",
			&path,
			json!({"revision":revision,"request":{"tools":tools,"hosts":[]},"allowance":tools,"block":[]}),
		)
		.await;
	assert_eq!(status, 200, "{body}");
}

async fn add_files(
	f: &Federation,
	app: &common::TestApplication,
	token: &str,
	files: &[(&str, &str)],
) -> Vec<(Value, Uuid)> {
	// Each file arrives through a resumable upload (ADR 0168).
	let mut added = Vec::new();
	for (path, text) in files {
		let name = path.rsplit('/').next().unwrap();
		let upload_id = common::tus_upload(app, token, name, "text/plain", text.as_bytes()).await;
		let (status, body) = request(
			app,
			token,
			"POST",
			"/api/references",
			json!({"upload_id": upload_id, "path": path}),
		)
		.await;
		assert_eq!(status, 200, "{body}");
		added.push(body["attachment"].clone());
	}
	let mut references = vec![];
	for attachment in &added {
		let id: Uuid = serde_json::from_value(attachment["reference_id"].clone()).unwrap();
		let file: Uuid = sqlx::query_scalar(
			"SELECT (data->'original'->>'file_id')::uuid FROM core_records WHERE id = $1 AND kind = 'reference'",
		)
		.bind(id)
		.fetch_one(f.store.pool.fixture_driver())
		.await
		.unwrap();
		references.push((attachment.clone(), file));
	}
	references
}

async fn approve(p: &Pair, reference: &EntityRef, revision: i64, enabled: bool) {
	let authorization = aidash_server::authorization::Authorization {
		pool: p.b.store.pool.clone(),
	};
	aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
		authorization
			.set_catalog(
				outside,
				"acme",
				&aidash_domain::nodes::NodeName::derived("acme"),
				reference,
				revision,
				enabled,
				"deployment_administrator",
			)
			.await
	}))
	.await
	.unwrap();
}

async fn register_source(p: &Pair, id: &str, source: &Value) -> EntityRef {
	let source_id = EntityRef {
		id: id.into(),
		version: "1.0.0".into(),
	};
	let (status, saved) = request(
		&p.ba,
		&p.receiver_token,
		"POST",
		"/api/registry",
		json!({"id":source_id.id,"version":source_id.version,"kind":"source","name":{"en":"Receiver material"},"description":{"en":"Receiver-only content"},"schema":{},"config":{"schema_version":1,"source":source}}),
	)
	.await;
	assert_eq!(status, 200, "{saved}");
	approve(p, &source_id, 0, true).await;
	source_id
}

async fn bind_source(p: &Pair, source: &Value) -> (EntityRef, EntityRef) {
	let source_id = register_source(p, "receiver-material", source).await;
	let mut entry = receiver_agent(p).await;
	entry.config["bindings"].as_array_mut().unwrap().push(json!({
		"kind":"source","target":{"registry_deployment":p.b.config.deployment,"id":source_id.id,"version":source_id.version}
	}));
	(source_id, register_agent(p, entry).await)
}

async fn receiver_agent(p: &Pair) -> aidash_domain::registry::Entry {
	let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	let mut entry = aidash_server::database::test_root(async |outside| {
		p.b.registry
			.get(outside, &tenant, "research", "1.0.0")
			.await
	})
	.await
	.unwrap();
	entry.id = "receiver-research".into();
	entry.binding_normalization = None;
	entry.config["remove_default"] = json!([]);
	entry
}

async fn register_agent(p: &Pair, entry: aidash_domain::registry::Entry) -> EntityRef {
	let agent = EntityRef {
		id: entry.id.clone(),
		version: entry.version.clone(),
	};
	let (status, saved) = request(
		&p.ba,
		&p.receiver_token,
		"POST",
		"/api/registry",
		json!(entry),
	)
	.await;
	assert_eq!(status, 200, "{saved}");
	let node = aidash_domain::nodes::NodeName::derived("acme");
	let executor = aidash_domain::agent_subject(&node_of(&p.b), &agent.id, &agent.version);
	let mut policy = p.source_policy.clone();
	policy["subjects"][&executor] = json!({"kind":"agent","node":node});
	common::replace_policy(&p.a.store, "acme", policy).await;
	let mut policy = p.receiver_policy.clone();
	policy["subjects"][&executor] = json!({"kind":"agent","node":node});
	policy["policies"].as_array_mut().unwrap().push(json!({
		"id":"no-direct-reference-read","effect":"deny","subjects":{"any":true},
		"actions":["reference.read"],"resources":{"kinds":["reference"]}
	}));
	common::replace_policy(&p.b.store, "acme", policy).await;
	approve(p, &agent, 0, true).await;
	agent
}

async fn prepare(p: &Pair, agent: &EntityRef) -> (u16, Value) {
	request(
		&p.aa,
		&p.token,
		"POST",
		&format!("/api/tasks/{}/remote-grants", p.task),
		json!({"id":p.grant,"node_id":node_of(&p.b),"agent":agent,"ttl_seconds":3600,"semantic":{"mode":"disabled"}}),
	)
	.await
}

async fn activate(p: &mut Pair) {
	let (status, activated) = request(&p.aa, &p.token, "POST", &p.activation(), json!({})).await;
	assert_eq!(status, 200, "{activated}");
	p.admission = serde_json::from_value(activated["admission_id"].clone()).unwrap();
}

fn result(run: &aidash_domain::Run, round: usize) -> Option<Value> {
	json!(run.context)["history"]
		.as_array()?
		.iter()
		.find_map(|entry| {
			let event = &entry["event"];
			(event["call"]["id"] == format!("material-{round}"))
				.then(|| event.get("result").cloned())
				.flatten()
		})
}

pub(super) async fn read_result(p: &Pair, round: usize) -> Value {
	for _ in 0..20 {
		let run = p.run().await;
		if let Some(found) = result(&run, round) {
			return super::common::tool_receipt(&found);
		}
		assert_eq!(run.control.as_str(), "ACTIVE", "{:?}", run.causes);
		assert!(!run.phase().is_terminal(), "{:?}", run.causes);
		p.step().await;
	}
	panic!("tool result not recorded: {:?}", p.run().await);
}

#[rstest::rstest]
#[tokio::test]
async fn a_remote_trigger_wait_refuses_the_booking_without_losing_the_lease(
	#[future(awt)] scoped_pair: Pair,
) {
	let p = scoped_pair;
	let mut tools = DEFAULT_TOOLS.to_vec();
	tools.push("task_wait");
	set_lists(&p.a, &p.b, &tools, 1).await;
	set_lists(&p.b, &p.a, &tools, 1).await;
	// A receiver must refuse before looking up the trigger on either Node.
	let trigger = Uuid::new_v4();
	p.model.material_calls.lock().await.push_back((
		"task_wait".into(),
		json!({"on_trigger":trigger,"seconds":170}),
	));
	let receipt = read_result(&p, 1).await;
	assert_eq!(
		receipt["error"],
		"a Run that arrived through Federation cannot book Duty events"
	);
	assert_eq!(p.run().await.control, aidash_domain::RunControl::Active);
	// orm-query-exception: count bookings independently on both Nodes.
	let query = Query::select()
		.expr(Expr::cust("COUNT(*)"))
		.from(Alias::new("duty_bookings"))
		.and_where(Expr::col("run_id").eq(Expr::value(p.admission)))
		.to_string(PostgresQueryBuilder);
	for node in [&p.a, &p.b] {
		let booked: i64 = sqlx::query_scalar(&query)
			.fetch_one(node.store.pool.fixture_driver())
			.await
			.unwrap();
		assert_eq!(booked, 0);
	}
	step_to_model_request(&p, 2).await;
	p.close().await;
}

/// `result` is the stored error of a resource that does not exist, which quotes nothing.
fn assert_unavailable(result: &Value) {
	assert_eq!(result["error"]["code"], "not_found", "{result}");
	assert!(
		result["error"]["quotes"]
			.as_array()
			.is_none_or(Vec::is_empty),
		"{result}"
	);
}

#[rstest::rstest]
#[tokio::test]
async fn remote_librarian_reads_only_its_pinned_references_and_stops_on_withdrawal(
	#[future(awt)]
	#[with(false, false, true)]
	scoped_pair: Pair,
) {
	let mut p = scoped_pair;
	let files = add_files(
		&p.b,
		&p.ba,
		&p.receiver_token,
		&[
			("catalog.md", "receiver-only index"),
			("unbound.md", "unbound content"),
		],
	)
	.await;
	common::tenant_root(&p.b, "other").await;
	let (status, policy) = request(
		&p.ba,
		&common::administrator_token(&p.b.store.pool).await,
		"POST",
		"/api/authorization/other",
		json!({"expected_revision":0,"bundle":{
			"tenant":"other","subjects":{"alice":{"kind":"user"}},
			"policies":[{"id":"references","effect":"allow","subjects":{"any":true},
				"actions":["reference.upload"],"resources":{"kinds":["reference"]}}]
		}}),
	)
	.await;
	assert_eq!(status, 200, "{policy}");
	let other_token = common::subject_credential(&p.b.store, "other", "alice").await;
	let foreign = add_files(
		&p.b,
		&p.ba,
		&other_token,
		&[("foreign.md", "foreign content")],
	)
	.await;
	let (source, agent) = bind_source(
		&p,
		&json!({"adapter":"reference_attachments","references":[files[0].0]}),
	)
	.await;

	let (status, refused) = prepare(&p, &agent).await;
	assert_eq!(status, 403, "{refused}");
	assert_eq!(
		refused["error"],
		"file_read, which this Agent needs, is not in the Home's Federation Tool Request"
	);
	let mut tools = DEFAULT_TOOLS.to_vec();
	tools.extend(["file_read", "file_search"]);
	set_lists(&p.a, &p.b, &tools, 1).await;
	let (status, refused) = prepare(&p, &agent).await;
	assert_eq!(status, 403, "{refused}");
	assert_eq!(
		refused["error"],
		"file_read, which this Agent needs, is not in the receiving Node's Federation Tool Allowance"
	);
	let denied: i64 = sqlx::query_scalar(
		"SELECT count(*) FROM authorization_decisions WHERE decision->>'reason' = 'required_tool_not_listed'",
	)
	.fetch_one(p.b.store.pool.fixture_driver())
	.await
	.unwrap();
	assert!(denied > 0);
	set_lists(&p.b, &p.a, &tools, 1).await;
	let (status, grant) = prepare(&p, &agent).await;
	assert_eq!(status, 200, "{grant}");
	activate(&mut p).await;

	p.model.material_calls.lock().await.extend([
		(
			"file_search".into(),
			json!({"query":"","mode":"path","scope":"references"}),
		),
		(
			"file_read".into(),
			json!({"file_id":files[0].1,"representation":"text"}),
		),
		(
			"file_read".into(),
			json!({"file_id":files[1].1,"representation":"text"}),
		),
		(
			"file_read".into(),
			json!({"file_id":foreign[0].1,"representation":"text"}),
		),
	]);
	let found = read_result(&p, 1).await;
	let matches = found["matches"].as_array().unwrap();
	assert_eq!(matches.len(), 1, "{found}");
	assert_eq!(matches[0]["path"], "references/catalog.md");
	assert_eq!(matches[0]["file_id"], json!(files[0].1));
	let read = read_result(&p, 2).await;
	assert_eq!(read["content"], "receiver-only index");
	for round in [3, 4] {
		assert_unavailable(&read_result(&p, round).await);
	}

	let inferences = p.requests.lock().await.len();
	approve(&p, &source, 1, false).await;
	let stopped = step_until_paused(&p).await;
	assert_eq!(stopped.control.as_str(), "PAUSED");
	assert_eq!(p.requests.lock().await.len(), inferences);
	p.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn a_remote_run_discovers_and_loads_only_its_bound_skill(
	#[future(awt)]
	#[with(false, false, true)]
	scoped_pair: Pair,
) {
	let mut p = scoped_pair;
	let skill = aidash_domain::capabilities::skills::imported(
		"fixture".into(),
		"---\nname: remote-skill\ndescription: Bound instructions\n---\nUse the receiver's pinned procedure.\n".into(),
		vec![],
	)
	.unwrap();
	let (_, agent) = bind_source(
		&p,
		&json!({"adapter":"skill_attachments","attachments":[skill]}),
	)
	.await;
	let unbound = aidash_domain::capabilities::skills::imported(
		"fixture".into(),
		"---\nname: unbound-skill\ndescription: Unbound instructions\n---\nThis Skill belongs to another Source.\n".into(),
		vec![],
	)
	.unwrap();
	register_source(
		&p,
		"unbound-skill",
		&json!({"adapter":"skill_attachments","attachments":[unbound]}),
	)
	.await;
	let mut tools = DEFAULT_TOOLS.to_vec();
	tools.extend(["capability_search", "capability_load"]);
	set_lists(&p.a, &p.b, &tools, 1).await;
	set_lists(&p.b, &p.a, &tools, 1).await;
	let (status, grant) = prepare(&p, &agent).await;
	assert_eq!(status, 200, "{grant}");
	activate(&mut p).await;
	p.model.material_calls.lock().await.extend([
        ("capability_search".into(),json!({"query":"remote-skill"})),
        ("capability_load".into(), json!({"alias":aidash_domain::exposure::skill_alias("remote-skill",&aidash_domain::exposure::CapabilityIdentity::DirectSkill {skill_id:skill.skill_id,origin:skill.origin.clone()})})),
        ("capability_load".into(), json!({"alias":aidash_domain::exposure::skill_alias("unbound-skill",&aidash_domain::exposure::CapabilityIdentity::DirectSkill {skill_id:unbound.skill_id,origin:unbound.origin.clone()})})),
    ]);
	let listed = read_result(&p, 1).await;
	assert!(
		listed["results"]
			.as_array()
			.unwrap()
			.iter()
			.any(|item| item["name"] == "remote-skill")
	);
	assert!(!listed.to_string().contains("unbound-skill"));
	assert_eq!(read_result(&p, 2).await["status"], "loaded");
	assert_eq!(
		read_result(&p, 3).await["error"]["code"],
		"capability_unknown"
	);
	p.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn an_explicit_never_remote_tool_is_refused_with_its_public_name(
	#[future(awt)]
	#[with(false, false, true)]
	scoped_pair: Pair,
) {
	let p = scoped_pair;
	let inspect = async |agent: Value| {
		request(
			&p.aa,
			&p.token,
			"POST",
			&format!("/api/tasks/{}/remote-grants/inspect", p.task),
			json!({"node_id":node_of(&p.b),"agent":agent}),
		)
		.await
	};
	let (status, requirements) = inspect(json!({"id":"research","version":"1.0.0"})).await;
	assert_eq!(status, 200, "{requirements}");
	assert_eq!(requirements["native_required"], false);
	let mut entry = receiver_agent(&p).await;
	let tool = aidash_domain::registry::bindings::QualifiedRef::builtin(
		p.b.config.deployment.as_str(),
		"duty_list",
	);
	entry.config["bindings"]
		.as_array_mut()
		.unwrap()
		.push(json!({
			"kind":"tool","target":tool
		}));
	let agent = register_agent(&p, entry).await;
	let (status, body) = prepare(&p, &agent).await;
	assert_eq!(status, 403, "{body}");
	assert_eq!(body["code"], "tool_never_remote");
	assert_eq!(body["tool"], "duty_list");
	assert_eq!(
		body["error"],
		"the receiving Node cannot run duty_list, which this Agent uses, remotely"
	);
	assert_eq!(inspect(json!(agent)).await, (403, body));
	let receiver = common::default_node(&p.b.store, "acme").await;
	let (status, wire) = common::peer_request(
		&p.ba,
		(&p.a, "acme"),
		&receiver,
		"alice",
		"/federation/v0.1/scoped/execution/inspect",
		json!({"task_id":p.task,"agent":agent,"requirements":{}}),
	)
	.await;
	assert_eq!(status, 403, "{wire}");
	assert_eq!(wire, json!({"code":"tool_never_remote","tool":"duty_list"}));
	p.close().await;
}

#[rstest::rstest]
#[case::receiver_run_only(false, "run_only")]
#[case::receiver_add(false, "add")]
#[case::receiver_decline(false, "decline")]
#[case::receiver_block(false, "block")]
#[case::home_run_only(true, "run_only")]
#[case::home_add(true, "add")]
#[case::home_decline(true, "decline")]
#[tokio::test]
async fn a_list_holder_can_answer_a_real_remote_tool_ask(
	#[future(awt)] scoped_pair: Pair,
	#[case] home: bool,
	#[case] choice: &str,
) {
	let p = scoped_pair;
	let (local, peer) = if home { (&p.a, &p.b) } else { (&p.b, &p.a) };
	let tools: Vec<_> = DEFAULT_TOOLS
		.iter()
		.copied()
		.filter(|tool| *tool != "thread_message")
		.collect();
	set_lists(local, peer, &tools, 1).await;
	let waiting = step_until_paused(&p).await;
	let paused = waiting.recovery.paused_call.as_ref().unwrap();
	assert_eq!(paused.ask.as_ref().unwrap().key, "thread_message");
	assert_eq!(paused.ask.as_ref().unwrap().lacking.home, home);
	assert_eq!(paused.ask.as_ref().unwrap().lacking.receiver, !home);
	let administrator = common::BrowserMapping::new(local, "acme", "alice").await;
	let asks = format!("{}/tool-asks", registration_path(peer));
	let (status, listed) = administrator.send("GET", &asks, Value::Null).await;
	assert_eq!(status, 200, "{listed}");
	let asks_on_page = listed["asks"].as_array().unwrap();
	assert_eq!(asks_on_page.len(), 1, "{listed}");
	let ask = &asks_on_page[0];
	let id = if home { p.grant } else { p.admission };
	assert_eq!(ask["id"], json!(id));
	assert_eq!(ask["side"], if home { "home" } else { "receiver" });
	assert_eq!(ask["call"], paused.key);
	let answer = format!("{asks}/{id}/answer");
	let mut response = json!({"choice":choice,"key":"thread_message","call":paused.key});

	let (status, stale) = administrator
		.send(
			"POST",
			&answer,
			json!({"choice":choice,"key":"thread_message","call":"stale-page"}),
		)
		.await;
	assert_eq!(status, 409, "{stale}");
	// Each side's resume must respect a pause imposed by a person or a Safety Stop.
	for source in ["tenant", "deployment_administrator"] {
		let mut tx = p.b.store.pool.begin(&TEST_FIXTURE).await.unwrap();
		aidash_server::database::lock_order::execute_update_for_mode(
			tx.as_mut(),
			aidash_server::database::lock_order::LockResource::TaskExecutions,
			vec![aidash_server::database::lock_order::LockKey::Uuid(
				p.admission,
			)],
			aidash_server::database::lock_order::LockMode::Update,
			true,
			|update| {
				update
					.value(reinhardt::query::Alias::new("control_source"), source)
					.and_where(
						reinhardt::query::Expr::col("id")
							.eq(reinhardt::query::Expr::value(p.admission)),
					);
			},
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
		let (status, refused) = administrator.send("POST", &answer, response.clone()).await;
		assert_eq!(status, 409, "{source}: {refused}");
		assert_eq!(p.run().await.control.as_str(), "PAUSED");
	}
	let mut tx = p.b.store.pool.begin(&TEST_FIXTURE).await.unwrap();
	aidash_server::database::lock_order::execute_update_for_mode(
		tx.as_mut(),
		aidash_server::database::lock_order::LockResource::TaskExecutions,
		vec![aidash_server::database::lock_order::LockKey::Uuid(
			p.admission,
		)],
		aidash_server::database::lock_order::LockMode::Update,
		true,
		|update| {
			update
				.value(reinhardt::query::Alias::new("control_source"), "system")
				.and_where(
					reinhardt::query::Expr::col("id")
						.eq(reinhardt::query::Expr::value(p.admission)),
				);
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();

	let policy = if home {
		&p.source_policy
	} else {
		&p.receiver_policy
	};
	let mut denied = policy.clone();
	denied["policies"].as_array_mut().unwrap().push(json!({
		"id":"withdraw-list-management","effect":"deny","subjects":{"ids":["alice"]},
		"actions":["node.federation_tools.manage"],"resources":{"kinds":["node_registration"]}
	}));
	common::replace_policy(&local.store, "acme", denied).await;
	let (status, refused) = administrator.send("POST", &answer, response.clone()).await;
	assert_eq!(status, 403, "{refused}");
	assert_eq!(p.run().await.control.as_str(), "PAUSED");
	common::replace_policy(&local.store, "acme", policy.clone()).await;

	if choice == "add" {
		response["pattern"] = json!("task_*");
		let (status, refused) = administrator.send("POST", &answer, response.clone()).await;
		assert_eq!(status, 400, "{refused}");
		assert_eq!(
			refused["error"],
			"the pattern has to match the tool that is asked about"
		);
		let still_waiting = p.run().await;
		assert_eq!(still_waiting.control.as_str(), "PAUSED");
		assert_eq!(
			still_waiting.recovery.paused_call,
			waiting.recovery.paused_call
		);
		let (status, unchanged) = administrator.send("GET", &asks, Value::Null).await;
		assert_eq!(status, 200, "{unchanged}");
		assert_eq!(unchanged, listed);
		response["pattern"] = json!("  thread_m*age  ");
	}

	let (status, answered) = administrator.send("POST", &answer, response).await;
	assert_eq!(status, 200, "{answered}");
	assert_eq!(answered["choice"], choice);
	assert_eq!(answered["resumed"], true);
	assert_eq!(p.run().await.control.as_str(), "ACTIVE");

	let (request, allowance, block): (Value, Value, Value) = sqlx::query_as(
		"SELECT tool_request, tool_allowance, tool_block FROM node_registrations WHERE source_node = $1",
	)
	.bind(node_of(peer))
	.fetch_one(local.store.pool.fixture_driver())
	.await
	.unwrap();
	let list = if home { &request["tools"] } else { &allowance };
	let key = json!("thread_message");
	assert!(!list.as_array().unwrap().contains(&key), "{list}");
	assert!(
		!list.as_array().unwrap().contains(&json!("task_*")),
		"{list}"
	);
	assert_eq!(
		list.as_array().unwrap().contains(&json!("thread_m*age")),
		choice == "add"
	);
	assert_eq!(block.as_array().unwrap().contains(&key), choice == "block");
	let additions_sql = if home {
		"SELECT COALESCE(tool_request_additions, '[]'::jsonb) FROM authorization_remote_grants WHERE id = $1"
	} else {
		"SELECT COALESCE(run_tool_allowance, '[]'::jsonb) FROM authorization_remote_admissions WHERE id = $1"
	};
	let additions: Value = sqlx::query_scalar(additions_sql)
		.bind(id)
		.fetch_one(local.store.pool.fixture_driver())
		.await
		.unwrap();
	assert_eq!(
		additions.as_array().unwrap().contains(&key),
		choice == "run_only"
	);
	let (status, listed) = administrator.send("GET", &asks, Value::Null).await;
	assert_eq!(status, 200, "{listed}");
	assert_eq!(listed, json!({"asks":[]}));
	for _ in 0..16 {
		if p.run().await.phase().is_terminal() {
			break;
		}
		p.step().await;
	}
	let run = p.run().await;
	assert_eq!(run.phase().as_str(), "COMPLETED", "{:?}", run.causes);
	let task = aidash_server::database::test_root(async |outside| {
		p.a.store.task(outside, &TEST_FIXTURE, p.task).await
	})
	.await
	.unwrap();
	let snapshot = aidash_server::database::test_root(async |outside| {
		p.a.store
			.snapshot(outside, &TEST_FIXTURE, task.thread_id)
			.await
	})
	.await
	.unwrap();
	let delivered = snapshot
		.messages
		.iter()
		.any(|message| message.content == "Scoped remote progress");
	assert_eq!(delivered, matches!(choice, "run_only" | "add"));
	p.close().await;
}

#[rstest::rstest]
#[case::person_only(false)]
#[case::receiving_card(true)]
#[tokio::test]
async fn the_home_checks_its_request_before_staging_a_message_without_a_delegating_area(
	#[future(awt)] scoped_pair: Pair,
	#[case] receiving_card: bool,
) {
	let p = scoped_pair;
	let bytes = b"message attachment";
	let key = "receiver-message-with-file";
	let open = json!({
		"grant_id":p.grant,"admission_id":p.admission,"key":key,
		"purpose":{"kind":"message","content":"Report from the remote Run"},
		"files":[{"path":"report.txt","digest":aidash_server::capabilities::objects::digest(bytes),"size":bytes.len(),"media_type":"text/plain"}]
	});
	let destination = common::default_node(&p.a.store, "acme").await;
	let path = "/federation/v0.1/scoped/execution/deliveries/prepare";
	let (status, denied) =
		common::peer_request(&p.aa, (&p.b, "acme"), &destination, "", path, open.clone()).await;
	assert_eq!(status, 400, "{denied}");
	assert_eq!(denied["error"], "this tool is not available on this Node");

	let mut tools = DEFAULT_TOOLS.to_vec();
	tools.push("thread_message:files");
	set_lists(&p.a, &p.b, &tools, 1).await;
	let (status, staged) =
		common::peer_request(&p.aa, (&p.b, "acme"), &destination, "", path, open.clone()).await;
	assert_eq!(status, 200, "{staged}");
	assert_eq!(staged["state"], "staging", "{staged}");
	let (status, repeated) =
		common::peer_request(&p.aa, (&p.b, "acme"), &destination, "", path, open.clone()).await;
	assert_eq!(status, 200, "{repeated}");
	assert_eq!(repeated, staged);

	use base64::{Engine as _, engine::general_purpose::STANDARD};
	let chunk_path = "/federation/v0.1/scoped/execution/deliveries/chunks";
	let chunk = json!({
		"grant_id":p.grant, "admission_id":p.admission, "key":key,
		"tool":"thread_message", "file":0, "offset":0, "data":STANDARD.encode(bytes)
	});
	for (field, value, error) in [
		("file", json!(1), "TRANSFER_FILE_INDEX"),
		("data", json!("%%%"), "INVALID_CHUNK"),
		("offset", json!(1), "TRANSFER_CHUNK_RANGE"),
	] {
		let mut invalid = chunk.clone();
		invalid[field] = value;
		let (status, refused) =
			common::peer_request(&p.aa, (&p.b, "acme"), &destination, "", chunk_path, invalid)
				.await;
		assert_eq!(status, 400, "{refused}");
		assert_eq!(refused["error"], error);
	}
	let (status, chunked) = common::peer_request(
		&p.aa,
		(&p.b, "acme"),
		&destination,
		"",
		chunk_path,
		chunk.clone(),
	)
	.await;
	assert_eq!(status, 200, "{chunked}");

	// Only the Home's receiving Card can name a local recipient. The
	// executing peer's admission is never a substitute for that Run.
	let home = p.a.store.pool.fixture_driver();
	let recipient = receiving_card.then(Uuid::new_v4);
	if let Some(run) = recipient {
		let thread = aidash_server::database::test_root(async |outside| {
			p.a.store.task(outside, &TEST_FIXTURE, p.task).await
		})
		.await
		.unwrap()
		.thread_id;
		let mut tx = p.a.store.pool.begin(&TEST_FIXTURE).await.unwrap();
		aidash_server::database::lock_order::execute_update_for_mode(
			tx.as_mut(),
			aidash_server::database::lock_order::LockResource::Threads,
			vec![aidash_server::database::lock_order::LockKey::Uuid(thread)],
			aidash_server::database::lock_order::LockMode::Update,
			true,
			|update| {
				update
					.value_expr(Alias::new("incoming_admission"), Expr::value(run))
					.and_where(Expr::col("id").eq(Expr::value(thread)));
			},
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
	}
	let path = "/federation/v0.1/scoped/execution/deliveries/commit";
	let (status, committed) =
		common::peer_request(&p.aa, (&p.b, "acme"), &destination, "", path, open.clone()).await;
	assert_eq!(status, 200, "{committed}");
	assert_eq!(committed["state"], "committed");
	assert_eq!(
		committed["receipt"]["files"][0]["digest"],
		aidash_server::capabilities::objects::digest(bytes)
	);
	let (status, replayed) =
		common::peer_request(&p.aa, (&p.b, "acme"), &destination, "", path, open).await;
	assert_eq!(status, 200, "{replayed}");
	assert_eq!(replayed, committed);
	let receipt = &committed["receipt"];
	let message: Uuid = serde_json::from_value(receipt["message_id"].clone()).unwrap();
	let attachment: Uuid =
		serde_json::from_value(receipt["files"][0]["attachment_id"].clone()).unwrap();
	for (kind, id) in [("message", message), ("attachment", attachment)] {
		let outputs: Vec<Uuid> = sqlx::query_scalar(&rows_naming(
			"authorization_remote_outputs",
			&["grant_id"],
			kind,
			id,
		))
		.fetch_all(home)
		.await
		.unwrap();
		assert_eq!(outputs, vec![p.grant]);
		let addressed: Vec<(String, Uuid)> = sqlx::query_as(&rows_naming(
			"authorization_publications",
			&["audience_scope", "audience_id"],
			kind,
			id,
		))
		.fetch_all(home)
		.await
		.unwrap();
		assert_eq!(
			addressed,
			recipient
				.map(|run| ("run".to_string(), run))
				.into_iter()
				.collect::<Vec<_>>(),
			"{kind} must not be replayed to future Thread members"
		);
		let inputs: Vec<Uuid> = sqlx::query_scalar(&rows_naming(
			"authorization_run_inputs",
			&["run_id"],
			kind,
			id,
		))
		.fetch_all(home)
		.await
		.unwrap();
		assert_eq!(inputs, recipient.into_iter().collect::<Vec<_>>(), "{kind}");
	}
	let (status, late) =
		common::peer_request(&p.aa, (&p.b, "acme"), &destination, "", chunk_path, chunk).await;
	assert_eq!(status, 409, "{late}");
	assert_eq!(late["error"], "TRANSFER_UNAVAILABLE");
	let delivery = staged["transfer_id"].as_str().unwrap();
	let record = async || -> Value {
		sqlx::query_scalar(
			"SELECT data FROM core_records
		  WHERE kind='transfer_in' AND data->'description'->>'transfer_id'=$1",
		)
		.bind(delivery)
		.fetch_one(p.a.store.pool.fixture_driver())
		.await
		.unwrap()
	};
	let before = record().await;
	assert_eq!(before["reserved"], 0);
	let provisional: Uuid =
		serde_json::from_value(before["chunks"]["0:0"]["file_id"].clone()).unwrap();
	let (stop, stopping) = tokio::sync::watch::channel(false);
	let worker = tokio::spawn(aidash_server::capabilities::reclamation::run(
		p.a.store.clone(),
		stopping,
	));
	let reclaimed = tokio::time::timeout(std::time::Duration::from_secs(12), async {
		loop {
			let data = record().await;
			if data["objects_released"] == true {
				break data;
			}
			tokio::time::sleep(std::time::Duration::from_millis(100)).await;
		}
	})
	.await;
	stop.send(true).unwrap();
	worker.await.unwrap().unwrap();
	let after = reclaimed.expect("the receiver's provisional chunks should be reclaimed");
	assert_eq!(after["chunks"], json!({}));
	assert_eq!(after["reserved"], 0);
	assert_eq!(after["receipt"], committed["receipt"]);
	let exists: bool =
		sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM core_objects WHERE id = $1)")
			.bind(provisional)
			.fetch_one(p.a.store.pool.fixture_driver())
			.await
			.unwrap();
	assert!(!exists, "reclamation must erase the provisional object");
	let task = aidash_server::database::test_root(async |outside| {
		p.a.store.task(outside, &TEST_FIXTURE, p.task).await
	})
	.await
	.unwrap();
	let thread = task.thread_id;
	let (status, history) = common::get(
		&p.aa,
		&p.token,
		&format!("/api/threads/{thread}/message-history"),
	)
	.await;
	assert_eq!(status, 200, "{history}");
	let messages = history["messages"]
		.as_array()
		.unwrap()
		.iter()
		.filter(|entry| entry["message"]["content"] == "Report from the remote Run")
		.collect::<Vec<_>>();
	assert_eq!(messages.len(), 1, "{history}");
	let files = messages[0]["attachments"].as_array().unwrap();
	assert_eq!(files.len(), 1);
	assert_eq!(files[0]["filename"], "report.txt");
	let id = files[0]["id"].as_str().unwrap();
	let download = common::http_response(
		&p.aa,
		"GET",
		&format!("/api/threads/{thread}/attachments/{id}"),
		&[("authorization", &format!("Bearer {}", p.token))],
		b"",
	)
	.await;
	assert_eq!(download.status_code(), 200);
	assert_eq!(download.body().as_ref(), bytes);
	p.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn completion_attachment_retries_keep_one_planned_file_for_the_admitted_message(
	#[future(awt)] scoped_pair: Pair,
) {
	use base64::{Engine as _, engine::general_purpose::STANDARD};

	let p = scoped_pair;
	let destination = common::default_node(&p.a.store, "acme").await;
	let send = async |operation: &str, input: Value| {
		common::peer_request(
			&p.aa,
			(&p.b, "acme"),
			&destination,
			"",
			&format!("/federation/v0.1/scoped/execution/deliveries/{operation}"),
			input,
		)
		.await
	};
	let bytes = b"completed report";
	let digest = aidash_server::capabilities::objects::digest(bytes);
	let message = Uuid::now_v7();
	let key = "completion-report";
	let open = json!({
		"grant_id":p.grant,"admission_id":p.admission,"key":key,
		"purpose":{"kind":"completion_attachments","message_id":message},
		"files":[{"path":"report.txt","digest":digest,"size":bytes.len(),"media_type":"text/plain"}]
	});
	let (status, staged) = send("prepare", open.clone()).await;
	assert_eq!(status, 200, "{staged}");
	assert_eq!(staged["state"], "staging");
	let mut changed = open.clone();
	changed["purpose"]["message_id"] = json!(Uuid::now_v7());
	let (status, body) = send("prepare", changed.clone()).await;
	assert_eq!(status, 409, "{body}");
	let (status, body) = send("commit", changed).await;
	assert_eq!(status, 403, "{body}");
	let (status, body) = send("commit", open.clone()).await;
	assert_eq!(status, 409, "{body}");
	let chunk = json!({
		"grant_id":p.grant,"admission_id":p.admission,"key":key,
		"tool":"completion_attachments","file":0,"offset":0,"data":STANDARD.encode(bytes)
	});
	let (status, first) = send("chunks", chunk.clone()).await;
	assert_eq!(status, 200, "{first}");
	let mut changed = chunk.clone();
	changed["data"] = json!(STANDARD.encode(vec![0; bytes.len()]));
	let (status, body) = send("chunks", changed).await;
	assert_eq!(status, 409, "{body}");
	let (status, replayed) = send("chunks", chunk.clone()).await;
	assert_eq!(status, 200, "{replayed}");
	assert_eq!(replayed, first);
	let mut unsupported = chunk.clone();
	unsupported["tool"] = json!("web_search");
	let (status, body) = send("chunks", unsupported).await;
	assert_eq!(status, 400, "{body}");
	let (status, stored) = send("commit", open.clone()).await;
	assert_eq!(status, 200, "{stored}");
	assert_eq!(stored["state"], "committed");
	let attachment = Uuid::new_v5(&message, b"report.txt");
	assert_eq!(stored["receipt"]["message_id"], json!(message));
	assert_eq!(
		stored["receipt"]["files"],
		json!([{"attachment_id":attachment,"path":"report.txt","digest":digest,"size":bytes.len()}])
	);
	let (status, replayed) = send("commit", open.clone()).await;
	assert_eq!(status, 200, "{replayed}");
	assert_eq!(replayed["receipt"], stored["receipt"]);
	let (status, revoked) = request(
		&p.aa,
		&p.token,
		"POST",
		&format!("/api/tasks/{}/remote-grants/{}/revoke", p.task, p.grant),
		json!({}),
	)
	.await;
	assert_eq!(status, 200, "{revoked}");
	let (status, denied) = send("commit", open).await;
	assert_eq!(status, 403, "{denied}");
	let planned: Vec<Uuid> = sqlx::query_scalar(
		"SELECT id FROM channel_attachments WHERE planned_completion = $1 AND message_id IS NULL",
	)
	.bind(message)
	.fetch_all(p.a.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(planned, vec![attachment]);
	p.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn peer_tool_discovery_reads_the_receivers_current_allowance_and_block(
	#[future(awt)] scoped_pair: Pair,
) {
	let p = scoped_pair;
	let home = common::BrowserMapping::new(&p.a, "acme", "alice").await;
	let receiver = common::BrowserMapping::new(&p.b, "acme", "alice").await;
	let configure = format!("{}/tool-lists", registration_path(&p.a));
	let offered = format!("{}/tools", registration_path(&p.b));
	for (revision, block) in [(1, json!([])), (2, json!(["thread_message"]))] {
		let (status, changed) = receiver
			.send(
				"PUT",
				&configure,
				json!({
					"revision":revision,"request":{"tools":DEFAULT_TOOLS,"hosts":[]},
					"allowance":["thread_read","thread_message"],"block":block
				}),
			)
			.await;
		assert_eq!(status, 200, "{changed}");
		let (status, discovered) = home.send("GET", &offered, Value::Null).await;
		assert_eq!(status, 200, "{discovered}");
		let keys: Vec<_> = discovered["tools"]
			.as_array()
			.unwrap()
			.iter()
			.map(|tool| tool["key"].as_str().unwrap())
			.collect();
		if revision == 1 {
			assert_eq!(keys, ["thread_message", "thread_read"]);
		} else {
			assert_eq!(keys, ["thread_read"]);
		}
	}
	p.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn remote_run_thread_read_normalizes_empty_and_current_selectors_while_refusing_unrelated(
	#[future(awt)] scoped_pair: Pair,
) {
	let p = scoped_pair;
	let run = p.run().await;
	let task = aidash_server::database::test_root(async |outside| {
		p.a.store.task(outside, &TEST_FIXTURE, p.task).await
	})
	.await
	.unwrap();
	let unrelated_thread = Uuid::new_v4();
	{
		let mut calls = p.model.material_calls.lock().await;
		calls.push_back(("thread_read".into(), json!({"kind":"task","id":p.task})));
		calls.push_back((
			"thread_read".into(),
			json!({"kind":"task","id":p.task,"thread_id":""}),
		));
		calls.push_back((
			"thread_read".into(),
			json!({"kind":"task","id":p.task,"thread_id":run.thread_id}),
		));
		calls.push_back((
			"thread_read".into(),
			json!({"kind":"task","id":p.task,"thread_id":unrelated_thread}),
		));
	}
	for round in 1..=3 {
		let read = read_result(&p, round).await;
		assert!(
			read["content"]
				.as_str()
				.is_some_and(|content| content.contains(&task.title)),
			"round {round}: {read}"
		);
	}
	let refused = read_result(&p, 4).await;
	assert!(
		refused["error"].is_string(),
		"unrelated thread must refuse without retrying locally: {refused}"
	);
	p.close().await;
}
