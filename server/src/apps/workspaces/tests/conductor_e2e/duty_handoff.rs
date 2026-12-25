//! #1439 E2E: Duties that open conducted Topologies, Node seats, Person seats
//! and the Topology Requests that change who may do what (ADR 0176, ADR 0193).
//!
//! Scratch Space tick-time stops (#1377) live next to the existing #1377 tests
//! in `execution/capabilities/tests/core_capabilities/duties.rs`.
#![allow(unused_imports)]
use super::*;
use aidash_server::database::fixture::PoolFixture as _;
use aidash_server::database::test_root;

// ---------------------------------------------------------------------------
// Node seats
// ---------------------------------------------------------------------------

/// A one-seat team whose only Participant is a Node.
fn node_team(node: Value) -> Value {
	json!({"participants":[{"id":"auditor","node":node,"why":"The supplier keeps the receipts."}],
		"threads":[],
		"entry_points":["auditor"],"exit_points":["auditor"],"why_entry_exit":"Return the audit."})
}

/// A Node seat the host cannot use is refused with a code the Conductor can
/// act on, before any approval or any request to the other Node (#1274 AC5,
/// D36): the address must parse, the other Node must consent, and work never
/// returns to the Node it is already on.
#[rstest::rstest]
#[case::bad_address("nowhere", "invalid_node")]
#[case::no_consent("aidash://elsewhere", "node_consent_required")]
#[case::this_node("self", "node_cycle")]
#[tokio::test]
async fn a_node_seat_the_host_cannot_use_is_refused_with_a_typed_code(
	#[case] target: &str,
	#[case] code: &str,
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let runtime = Federation::inject(&fixture.application.context)
		.await
		.unwrap();
	let here = NodeAddress::derived(runtime.config.deployment.as_str(), "acme");
	let node = match target {
		"self" => json!(here),
		"nowhere" => json!("nowhere"),
		other => json!(NodeAddress::derived(other, "acme")),
	};
	let scenario = Scenario::open(
		&fixture,
		false,
		vec![
			call(
				"goal_propose",
				json!({"goal":"Review only the twelve receipts."}),
			),
			call(
				"topology_check",
				json!({"document":node_team(node).to_string()}),
			),
			call(
				"human_request",
				json!({"kind":"QUESTION","prompt":"The Node seat was refused; what now?"}),
			),
		],
	)
	.await;

	scenario.until(RunPhase::Waiting).await;

	let seen = scenario.requests.lock().unwrap().clone();
	assert!(
		seen.iter()
			.any(|request| request["messages"].to_string().contains(code)),
		"the Conductor must see {code}: {seen:#?}"
	);
	assert!(
		scenario.card().await["topology"].is_null(),
		"a refused Node seat leaves no team"
	);
	assert!(
		aidash_server::database::test_root(async |outside| scenario
			.runtime
			.store
			.runs(outside, &TEST_FIXTURE)
			.await)
		.await
		.unwrap()
		.iter()
		.all(|run| run.agent_id == aidash_domain::tool::conductor::ID),
		"nothing was handed to another Node"
	);
}

/// Lets work go from `home` to `receiver`: both sides register the other Node
/// and allow its tools, and the receiver knows the Requester.
async fn consent(
	home: (&Federation, &common::TestApplication, &NodeAddress),
	receiver: (&Federation, &common::TestApplication, &NodeAddress),
) {
	common::register_pair((home.0, home.1, "acme"), (receiver.0, receiver.1, "acme")).await;
	let credential = common::issued_credential(&receiver.0.store, "acme", "alice").await;
	let (status, body) = common::set_peer_mapping(
		receiver.0,
		"acme",
		"alice",
		json!({"node":receiver.2.node,"source_node":home.2,"source_subject":"alice",
			"credential_id":credential["credential"]["id"],"enabled":true,"expected_revision":0}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	for (f, local, other) in [
		(home.0, home.2, receiver.2),
		(receiver.0, receiver.2, home.2),
	] {
		let other = other.to_string().replace(':', "%3A").replace('/', "%2F");
		let (status, body) = common::BrowserMapping::new(f, "acme", "alice")
			.await
			.send(
				"PUT",
				&format!(
					"/api/tenants/acme/nodes/{}/registrations/{other}/tool-lists",
					local.node
				),
				json!({"revision":1,"request":{"tools":["*"],"hosts":[]},"allowance":["*"],"block":[]}),
			)
			.await;
		assert_eq!(status, 200, "{body}");
	}
}

/// #1767: a saved team whose only seat is a Node has nobody who could run the
/// Duty's Router. A dedicated local Task runs it once, and what it decides goes
/// to the saved Node.
#[rstest::rstest]
#[tokio::test]
async fn a_router_on_a_node_only_team_runs_here_and_hands_its_work_to_the_node(
	#[future(awt)]
	#[from(common::native_peer)]
	home: common::PeerFixture,
	#[future(awt)]
	#[from(common::native_peer)]
	#[with("aidash://receiving-node")]
	receiver: common::PeerFixture,
) {
	use aidash_domain::deliverable::{Completion, CompletionDetails, Deliverable};
	use reinhardt::query::{
		Alias, Expr, ExprTrait as _, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
	};

	enable_duty_webhooks(&home.application).await;
	let (b, _, _) = receiver.runtime.parts();
	let there = NodeAddress::derived(b.config.deployment.as_str(), "acme");
	let team = saved_team_of(&home.application, node_team(json!(there))).await;
	let here = NodeAddress::derived(team.runtime.config.deployment.as_str(), "acme");
	// A receiving Run uses the strictest Data Protection policy for remote work.
	b.store
		.keyless
		.declare_hosted_origin_of(&team._provider.url)
		.unwrap();
	let (policy, _) =
		common::bootstrap_subject(&b, &receiver.application, &team._provider.url).await;
	let mut policy = serde_json::from_value(policy).unwrap();
	aidash_application::registry::system::install_subjects(&mut policy, &there);
	common::replace_policy(&b.store, "acme", json!(policy)).await;
	let (status, body) = common::BrowserMapping::new(&b, "acme", "alice")
		.await
		.send(
			"PUT",
			"/api/tenants/acme/conductor-model",
			json!({"task_model":{"model":{"id":"model","version":"1.0.0"}}}),
		)
		.await;
	assert_eq!(status, 200, "{body}");
	consent(
		(&team.runtime, &team.app, &here),
		(&b, &receiver.application, &there),
	)
	.await;

	let duty = team
		.duty(json!({"router":{"language":"python","source":"print('{}')"}}))
		.await;
	let (status, trigger) = common::post(
		&team.app,
		&team.token,
		&format!("/api/duties/{duty}/triggers"),
		json!({"kind":"webhook"}),
	)
	.await;
	assert_eq!(status, 200, "{trigger}");
	let (status, receipt) = send_event(
		&team.app,
		trigger["url"].as_str().unwrap(),
		trigger["secret"].as_str().unwrap(),
		br#"{"receipts":12}"#,
	)
	.await;
	assert_eq!(status, 200, "{receipt}");
	assert_eq!(receipt["outcome"], "routing", "{receipt}");

	let driver = team.runtime.store.pool.fixture_driver();
	let handoffs = || {
		let sql = Query::select()
			.column(Alias::new("node_handoff"))
			.from(Alias::new("tasks"))
			.and_where(Expr::col("node_handoff").is_not_null())
			.to_string(PostgresQueryBuilder);
		async move {
			sqlx::query_scalar::<_, Value>(&sql)
				.fetch_all(driver)
				.await
				.unwrap()
		}
	};
	let scripts = scripts_of(&team, duty, "router").await;
	assert_eq!(scripts.len(), 1, "one Router invocation");
	let run = team.run_of(scripts[0]).await;
	assert!(run.is_local(team.runtime.config.deployment.as_str()));
	assert_eq!(run.agent_id, "aidash.data-analyst");
	assert!(
		handoffs().await.is_empty(),
		"the Node never runs the script"
	);

	// End the script as its Run would, with a decision that asks for work.
	let decision =
		json!({"action":"task","title":"Audit","description":"Check the twelve receipts."});
	let details = CompletionDetails {
		outcome: None,
		outcome_reason: None,
		task_id: scripts[0],
		verdict: None,
		attachments: Vec::new(),
		deliverable: Deliverable::default(),
		report: Vec::new(),
	};
	let message = Query::insert()
		.into_table(Alias::new("messages"))
		.columns(
			[
				"id",
				"tenant",
				"thread_id",
				"sender",
				"content",
				"idempotency_key",
				"completion",
			]
			.map(Alias::new),
		)
		.values_expr(vec![
			Expr::value(Completion::message_id(scripts[0], "script")).into(),
			Expr::value("acme").into(),
			Expr::value(run.thread_id).into(),
			Expr::value("test").into(),
			Expr::value(decision.to_string()).into(),
			Expr::value(format!("script:{}", scripts[0])).into(),
			Expr::value(serde_json::to_value(details).unwrap()).into(),
		])
		.unwrap()
		.to_string(PostgresQueryBuilder);
	sqlx::query(&message).execute(driver).await.unwrap();
	let mut tx = team.runtime.store.pool.begin(&TEST_FIXTURE).await.unwrap();
	aidash_server::database::lock_order::execute_update_for_mode(
		&mut *tx,
		aidash_server::database::lock_order::LockResource::Tasks,
		vec![aidash_server::database::lock_order::LockKey::Uuid(
			scripts[0],
		)],
		aidash_server::database::lock_order::LockMode::NoKeyUpdate,
		true,
		|update| {
			update
				.value("status", "COMPLETED")
				.and_where(Expr::col("id").eq(Expr::value(scripts[0])));
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	let settled = test_root(async |outside| pass(outside, &team.runtime, Utc::now()).await)
		.await
		.unwrap();
	assert_eq!(settled.scripts_settled, 1, "{settled:?}");

	let sent = handoffs().await;
	assert_eq!(sent.len(), 1, "one hand-off to the saved Node: {sent:?}");
	assert_eq!(
		sent[0]["path"].as_array().unwrap().last().unwrap(),
		&json!(there)
	);
	assert_eq!(scripts_of(&team, duty, "router").await, scripts);
}

// ---------------------------------------------------------------------------
// Participant requests and who edits
// ---------------------------------------------------------------------------

/// Starts a Conductor that applies `first`, hands the Goal over and lets the
/// first member send a Topology Request. Returns the Scenario and the id of the
/// request message. `readable` lets other people of the Node read the Card;
/// `external` first approves the External Agent `claude-ext@1.0.0`.
async fn team_with_a_request(
	fixture: &common::ApplicationFixture,
	readable: bool,
	external: bool,
	first: &Value,
) -> (Scenario, Uuid) {
	let (runtime, _, _) = fixture.runtime.parts();
	let scenario = Scenario::open_on(
		runtime,
		fixture.application.clone(),
		false,
		readable,
		false,
		vec![],
		Start::Design,
	)
	.await;
	if external {
		let node = aidash_domain::nodes::NodeName::derived("acme");
		register_external_agent(&scenario.app, &scenario.token, json!(node)).await;
	}
	scenario.responses.lock().unwrap().extend([
		call("goal_propose", json!({"goal":"Review the report."})),
		call("topology_apply", json!({"document":first.to_string()})),
		call(
			"work_handoff",
			json!({"instruction":"Review the report.","question":null}),
		),
		call(
			"topology_request",
			json!({"reason":"The team should change."}),
		),
	]);
	scenario.advance_until(|r| r.recovery.team_wait).await;
	let worker = Harness {
		federation: scenario.runtime.clone(),
	};
	for _ in 0..120 {
		let mut tx = scenario
			.runtime
			.store
			.pool
			.fixture_driver()
			.begin()
			.await
			.unwrap();
		sqlx::query("SET LOCAL aidash.scope = 'deployment'")
			.execute(&mut *tx)
			.await
			.unwrap();
		let request = sqlx::query_scalar::<_, Uuid>(
			"SELECT (data->>'message_id')::uuid FROM events WHERE kind='topology.requested' AND thread_id IN (SELECT id FROM threads WHERE card_thread_id=$1)",
		)
		.bind(scenario.thread)
		.fetch_optional(&mut *tx)
		.await
		.unwrap();
		tx.commit().await.unwrap();
		if let Some(request) = request {
			return (scenario, request);
		}
		tick(&worker).await;
	}
	panic!("the member never sent its Topology Request");
}

/// Registers and approves the External Agent `claude-ext@1.0.0` on the Node.
async fn register_external_agent(app: &common::TestApplication, token: &str, node: Value) {
	let entry = json!({
		"id":"claude-ext","version":"1.0.0","kind":"external_agent",
		"name":{"en":"Claude Ext"},"description":{"en":"ACP external agent"},
		"config":{"harness":"claude_code","model":"claude-sonnet-4-5","guidance":"Assist"}
	});
	let (status, registered) = common::post(app, token, "/api/registry", entry).await;
	assert_eq!(status, 200, "{registered}");
	let (status, approved) = common::post(
		app,
		token,
		"/api/authorization/acme/catalog/approvals",
		json!({"node":node,"approvals":[{"entry":{"id":"claude-ext","version":"1.0.0"},"expected_revision":0,"enabled":true}]}),
	)
	.await;
	assert_eq!(status, 200, "{approved}");
}

/// Has the Conductor apply `changed` for `request` and reports whether the
/// requester was asked: the approval it awaits, if any, and the saved revision
/// after the Conductor settled (1 while it waits, 2 once it applied).
async fn apply_request(scenario: &Scenario, changed: &Value, request: Uuid) -> (Option<Uuid>, i64) {
	scenario.responses.lock().unwrap().push_back(call(
		"topology_apply",
		json!({"document":changed.to_string(),"revision":1,"request":request}),
	));
	let worker = Harness {
		federation: scenario.runtime.clone(),
	};
	let mut awaited = None;
	for _ in 0..120 {
		let card = scenario.card().await;
		if card["topology"]["revision"] == json!(2) {
			break;
		}
		let run = aidash_server::database::test_root(async |outside| {
			scenario
				.runtime
				.store
				.run(outside, &TEST_FIXTURE, scenario.run)
				.await
		})
		.await
		.unwrap();
		if let Some((approval, _)) = common::awaited_tool_call(&run) {
			awaited = Some(approval);
			break;
		}
		tick(&worker).await;
	}
	let revision = scenario.card().await["topology"]["revision"]
		.as_i64()
		.unwrap();
	(awaited, revision)
}

/// A hub with one Person spoke. `person` and `why` may change between edits.
fn person_team(person: &str, why: &str) -> Value {
	json!({
		"participants":[
			{"id":"a","agent":"research@1.0.0","why":"standard"},
			{"id":"p","person":person,"why":why}
		],
		"threads":[{"id":"link-ap","participants":["a","p"],"writers":["a","p"],"ask":[],"pass":[],"why":"standard"}],
		"entry_points":["a"],"exit_points":["a"],"why_entry_exit":"standard"
	})
}

/// ADR 0193: replacing the person on a Person seat is an authority change like
/// adding a Node or an External Agent seat, so a Participant's request for it
/// needs the requester. A change that leaves the person alone does not.
#[rstest::rstest]
#[case::another_person("bob", "standard", true)]
#[case::same_person_new_reason("requester", "Now explained better.", false)]
#[tokio::test]
async fn replacing_the_person_on_a_seat_needs_the_requesters_approval(
	#[case] person: &str,
	#[case] why: &str,
	#[case] approval: bool,
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let (scenario, request) =
		team_with_a_request(&fixture, true, false, &person_team("requester", "standard")).await;

	let (awaited, revision) = apply_request(&scenario, &person_team(person, why), request).await;

	assert_eq!(awaited.is_some(), approval, "approval awaited");
	assert_eq!(revision, if approval { 1 } else { 2 });
}

/// A Participant's request for a Person or External Agent seat that the team
/// did not have needs the requester (ADR 0193).
#[rstest::rstest]
#[case::person_seat(false)]
#[case::external_agent_seat(true)]
#[tokio::test]
async fn a_participants_request_for_another_kind_of_seat_needs_the_requester(
	#[case] external: bool,
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let first = star_team(&["b"], "One spoke.");
	let mut changed = first.clone();
	if external {
		changed["participants"][1] =
			json!({"id":"b","external_agent":"claude-ext@1.0.0","why":"standard"});
	} else {
		changed["participants"]
			.as_array_mut()
			.unwrap()
			.push(json!({"id":"p","person":"requester","why":"standard"}));

		changed["threads"].as_array_mut().unwrap().push(
			json!({"id":"link-ap","participants":["a","p"],"writers":["a"],"ask":[],"pass":[],"why":"standard"}),
		);
	}
	let (scenario, request) = team_with_a_request(&fixture, true, external, &first).await;

	let (awaited, revision) = apply_request(&scenario, &changed, request).await;

	assert!(awaited.is_some(), "the requester decides: {changed}");
	assert_eq!(revision, 1);
}

/// D52, ADR 0193: a person's edit is confirmed only for the person who is the
/// requester. Someone else who can read the Card posting the exact document
/// does not stand in for the requester.
#[rstest::rstest]
#[tokio::test]
async fn an_edit_by_someone_other_than_the_requester_is_not_a_confirmation(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let (runtime, _, _) = fixture.runtime.parts();
	let scenario = Scenario::open_on(
		runtime,
		fixture.application.clone(),
		false,
		true,
		false,
		vec![],
		Start::Design,
	)
	.await;
	let node = aidash_domain::nodes::NodeName::derived("acme");
	register_external_agent(&scenario.app, &scenario.token, json!(node)).await;
	let doc = json!({
		"participants":[{"id":"worker","external_agent":"claude-ext@1.0.0","why":"standard"}],
		"threads":[],
		"entry_points":["worker"],"exit_points":["worker"],"why_entry_exit":"standard"
	});
	let bob = common::issued_credential(&scenario.runtime.store, "acme", "bob").await;
	let (status, posted) = common::post(
		&scenario.app,
		bob["token"].as_str().unwrap(),
		&format!("/api/threads/{}/topology/requests", scenario.thread),
		json!({"expected_revision":0,"document":doc,"changes":[],"reason":"Use the external agent.","summary":"Use the approved external agent."}),
	)
	.await;
	assert_eq!(status, 200, "a reader may propose an edit: {posted}");
	scenario.responses.lock().unwrap().extend([
		call(
			"thread_read",
			json!({"kind":"message","id":posted["message_id"]}),
		),
		call("goal_propose", json!({"goal":"Check the report."})),
		call(
			"topology_apply",
			json!({"document":doc.to_string(),"revision":0,"request":posted["message_id"]}),
		),
		say("Applied the requested team."),
		say(r#"{"verdict":"met","reason":"The requested team was applied."}"#),
	]);

	let waiting = scenario
		.advance_until(|r| {
			common::awaited_tool_call(r).is_some() || r.phase() == RunPhase::Completed
		})
		.await;

	assert!(
		common::awaited_tool_call(&waiting).is_some(),
		"the requester still decides: bob's identical edit is not their confirmation"
	);
	assert!(scenario.card().await["topology"].is_null());
}

// ---------------------------------------------------------------------------
// Person seats
// ---------------------------------------------------------------------------

/// A Person seat's reader is checked again each time it is asked: once the
/// person can no longer read the Card the question is refused and nothing is
/// put to them.
#[rstest::rstest]
#[tokio::test]
async fn a_person_who_lost_read_access_is_not_asked(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let (runtime, _, _) = fixture.runtime.parts();
	let team = person_team("bob", "Bob can confirm the total.");
	let scenario = Scenario::open_on(
		runtime,
		fixture.application.clone(),
		false,
		true,
		false,
		vec![
			call("goal_propose", json!({"goal":"Check the total."})),
			call("topology_apply", json!({"document":team.to_string()})),
			call(
				"human_request",
				json!({"kind":"QUESTION","prompt":"Anything to add before bob is asked?"}),
			),
		],
		Start::Design,
	)
	.await;
	let waiting = scenario.until(RunPhase::Waiting).await;
	assert_eq!(scenario.card().await["topology"]["revision"], 1);

	// Bob can no longer read the Card.
	let mut tx = scenario
		.runtime
		.store
		.pool
		.begin(&TEST_FIXTURE)
		.await
		.unwrap();
	aidash_server::database::lock_order::execute_update_for_mode(
		&mut *tx,
		aidash_server::database::lock_order::LockResource::Threads,
		vec![aidash_server::database::lock_order::LockKey::Uuid(
			scenario.thread,
		)],
		aidash_server::database::lock_order::LockMode::NoKeyUpdate,
		true,
		|update| {
			update
				.value(reinhardt::query::Alias::new("node_readable"), false)
				.and_where(
					reinhardt::query::Expr::col("id")
						.eq(reinhardt::query::Expr::value(scenario.thread)),
				);
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	scenario.responses.lock().unwrap().extend([
		call(
			"human_request",
			json!({"participant":"p","kind":"QUESTION","prompt":"Is the total twelve?"}),
		),
		call(
			"human_request",
			json!({"kind":"QUESTION","prompt":"Bob could not be asked; how should we go on?"}),
		),
	]);
	let aidash_domain::RunState::Waiting(wait) = waiting.state else {
		panic!("expected the first question")
	};
	let (status, answer) = common::post(
		&scenario.app,
		&scenario.token,
		&format!("/api/human-requests/{}/answer", wait.request_id().unwrap()),
		json!({"answer":"No"}),
	)
	.await;
	assert_eq!(status, 200, "{answer}");

	let script = scenario.responses.clone();
	scenario
		.advance_until(|run| run.phase() == RunPhase::Waiting && script.lock().unwrap().is_empty())
		.await;

	let asked_bob: i64 = questions_with_prompt(&scenario, "Is the total twelve?").await;
	assert_eq!(asked_bob, 0, "no question reached a person who cannot read");
}

/// A member asks a Person only through a Thread it writes to with them (D27):
/// a member that shares no writing Thread with the person is refused.
#[rstest::rstest]
#[tokio::test]
async fn a_member_that_does_not_write_to_the_person_cannot_ask_them(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let (runtime, _, _) = fixture.runtime.parts();
	// Hub `a` talks to helper `b` and to person `p`; `b` has no Thread with `p`.
	let team = json!({
		"participants":[
			{"id":"a","agent":"research@1.0.0","why":"standard"},
			{"id":"b","agent":"research@1.0.0","why":"standard"},
			{"id":"p","person":"bob","why":"Bob can confirm the total."}
		],
		"threads":[
			{"id":"link-ab","participants":["a","b"],"writers":["a","b"],"ask":[["a","b"]],"pass":[],"why":"standard"},
			{"id":"link-ap","participants":["a","p"],"writers":["a","p"],"ask":[],"pass":[],"why":"standard"}
		],
		"entry_points":["a"],"exit_points":["a"],"why_entry_exit":"standard"
	});
	let scenario = Scenario::open_on(
		runtime,
		fixture.application.clone(),
		false,
		true,
		false,
		vec![
			call("goal_propose", json!({"goal":"Check the total."})),
			call("topology_apply", json!({"document":team.to_string()})),
			call(
				"work_handoff",
				json!({"instruction":"Have the helper check the total."}),
			),
			call(
				"ask",
				json!({"thread":"link-ab","to":"b","content":"Please ask bob for the total."}),
			),
			call(
				"human_request",
				json!({"participant":"p","kind":"QUESTION","prompt":"Is the total twelve?"}),
			),
		],
		Start::Design,
	)
	.await;
	scenario.advance_until(|r| r.recovery.team_wait).await;
	let worker = Harness {
		federation: scenario.runtime.clone(),
	};
	for _ in 0..80 {
		if scenario.responses.lock().unwrap().is_empty() {
			// One more turn lets the helper read the refusal.
			tick(&worker).await;
			tick(&worker).await;
			break;
		}
		tick(&worker).await;
	}

	let asked: i64 = questions_with_prompt(&scenario, "Is the total twelve?").await;
	assert_eq!(asked, 0, "bob was never asked");
	assert!(
		scenario.responses.lock().unwrap().is_empty(),
		"the helper reached its human_request call"
	);
}

// ---------------------------------------------------------------------------
// Duties on a saved Topology
// ---------------------------------------------------------------------------

/// Registers and approves a second saved Topology on the Node and returns its
/// reference.
async fn register_topology(team: &SavedTeam, id: &str, document: &Value) -> Value {
	let reference = json!({"id":id,"version":"1.0.0"});
	let node = NodeAddress::derived(team.runtime.config.deployment.as_str(), "acme");
	let topology: aidash_domain::topology::Topology =
		serde_json::from_value(document.clone()).unwrap();
	let playbook = aidash_domain::playbook::Playbook::from_topology(&topology, "A saved team");
	let entry = json!({"id":id,"version":"1.0.0","kind":"playbook",
		"name":{"en":id},"description":{"en":"A saved team"},"config":playbook});
	let (status, registered) = common::post(&team.app, &team.token, "/api/registry", entry).await;
	assert_eq!(status, 200, "{registered}");
	let (status, approved) = common::post(
		&team.app,
		&team.token,
		"/api/authorization/acme/catalog/approvals",
		json!({"node":node.node,"approvals":[{"entry":reference,"expected_revision":0,"enabled":true}]}),
	)
	.await;
	assert_eq!(status, 200, "{approved}");
	reference
}

/// Creates a Duty and points it at `reference`, returning the status and body
/// of the point-at step.
async fn duty_naming(team: &SavedTeam, title: &str, reference: &Value) -> (u16, Value, Uuid) {
	let (status, duty) = common::post(
		&team.app,
		&team.token,
		&format!("/api/threads/{}/duties", team.origin),
		json!({"title":title,"mission":"Check the report.","procedure":"Read the report.",
			"goal":"Check the report.","agent":{"id":"research","version":"1.0.0"},
			"trigger":{"kind":"interval","every_seconds":3600}}),
	)
	.await;
	assert_eq!(status, 200, "{duty}");
	let id: Uuid = serde_json::from_value(duty["id"].clone()).unwrap();
	let (status, updated) = common::request(
		&team.app,
		&team.token,
		"PATCH",
		&format!("/api/duties/{id}"),
		json!({"playbook":reference,
			"task_model":{"model":{"id":"model","version":"1.0.0"}}}),
	)
	.await;
	(status, updated, id)
}

/// ADR 0176: what a Duty's Router delivers to running work goes to that
/// Thread's Conductor. A team member that books the next event of a trigger
/// does not take the event for itself: the Conductor of its Card wakes.
#[rstest::rstest]
#[tokio::test]
async fn an_event_a_team_member_booked_wakes_the_conductor(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	enable_duty_webhooks(&fixture.application).await;
	let team = saved_team(&fixture).await;
	let duty = team.duty(json!({})).await;
	let (status, trigger) = common::post(
		&team.app,
		&team.token,
		&format!("/api/duties/{duty}/triggers"),
		json!({"kind":"webhook"}),
	)
	.await;
	assert_eq!(status, 200, "{trigger}");
	team.make_due(duty).await;
	let started = test_root(async |outside| pass(outside, &team.runtime, Utc::now()).await)
		.await
		.unwrap();
	assert_eq!(started.started.len(), 1, "{started:?}");
	let conductor = team.run_of(started.started[0]).await;
	let member = aidash_server::database::test_root(async |outside| {
		team.runtime.store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap()
	.into_iter()
	.find(|run| run.task_id == conductor.recovery.team_tasks[0])
	.expect("a member Run");
	assert_ne!(member.id, conductor.id);

	// A member books the next event, then the event arrives.
	common::duty_tools::book(
		&team.runtime.store,
		&member,
		serde_json::from_value(trigger["id"].clone()).unwrap(),
	)
	.await
	.unwrap();
	let (status, delivered) = send_event(
		&team.app,
		trigger["url"].as_str().unwrap(),
		trigger["secret"].as_str().unwrap(),
		br#"{"conclusion":"success"}"#,
	)
	.await;

	assert_eq!(status, 200, "{delivered}");
	assert_eq!(delivered["outcome"], "delivered", "{delivered}");
	let wake = format!("duty_event:{}", delivered["event_id"].as_str().unwrap());
	let reasons = |run: Uuid| {
		let driver = team.runtime.store.pool.fixture_driver();
		async move {
			sqlx::query_scalar::<_, String>("SELECT reason FROM run_activations WHERE run_id = $1")
				.bind(run)
				.fetch_all(driver)
				.await
				.unwrap()
		}
	};
	assert!(
		reasons(conductor.id).await.contains(&wake),
		"the Conductor wakes for the event"
	);
	assert!(
		!reasons(member.id).await.contains(&wake),
		"the member that booked it does not take it"
	);
}

/// "Run now" is an ordinary Run in the clicker's own mode: only a scheduled
/// tick puts the Duty's mode on the Threads of its saved team (#557 D4).
#[rstest::rstest]
#[tokio::test]
async fn run_now_on_a_saved_team_leaves_the_duty_mode_off(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let team = saved_team(&fixture).await;
	let duty = team
		.duty(json!({"title":"Moded team","approval_mode":"dont_ask"}))
		.await;

	let (status, started) = common::post(
		&team.app,
		&team.token,
		&format!("/api/duties/{duty}/run-now"),
		Value::Null,
	)
	.await;

	assert_eq!(status, 200, "{started}");
	let task: Uuid = serde_json::from_value(started["task_id"].clone()).unwrap();
	let run = team.run_of(task).await;
	assert_eq!(run.recovery.team_tasks.len(), 2);
	assert_eq!(team.mode(run.thread_id).await, None);
	for member in &run.recovery.team_tasks {
		let thread = team.thread_of_task(*member).await;
		assert_eq!(team.mode(thread).await, None, "member Task {member}");
	}
}

/// A tick checks the saved Topology is still approved: when the approval is
/// revoked the Duty stops, naming the Topology (Duty glossary).
#[rstest::rstest]
#[tokio::test]
async fn a_revoked_saved_topology_stops_the_duty_at_its_next_tick(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let team = saved_team(&fixture).await;
	let duty = team.duty(json!({})).await;
	let node = NodeAddress::derived(team.runtime.config.deployment.as_str(), "acme");
	let (status, revoked) = common::post(
		&team.app,
		&team.token,
		"/api/authorization/acme/catalog/approvals",
		json!({"node":node.node,"approvals":[{"entry":team.reference,"expected_revision":1,"enabled":false}]}),
	)
	.await;
	assert_eq!(status, 200, "{revoked}");
	team.make_due(duty).await;

	let report = test_root(async |outside| pass(outside, &team.runtime, Utc::now()).await)
		.await
		.unwrap();

	assert!(report.started.is_empty(), "{report:?}");
	let (status, read) = common::get(&team.app, &team.token, &format!("/api/duties/{duty}")).await;
	assert_eq!(status, 200, "{read}");
	assert_eq!(read["duty"]["halt"], "agent_version_unusable", "{read}");
	assert_eq!(
		read["duty"]["halt_reason"], "Playbook duty-team@1.0.0 can no longer be started",
		"{read}"
	);
}

/// A Duty's saved Topology may not seat the Tenant Configurator. The Registry
/// already refuses to hold an External Agent under the Configurator's id, so
/// no Topology can name it that way; the Duty's own refusal
/// (`duty_agent_refusal`) is a second guard that no API path reaches.
#[rstest::rstest]
#[tokio::test]
async fn the_registry_refuses_an_external_agent_named_like_the_tenant_configurator(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let team = saved_team(&fixture).await;
	let id = aidash_domain::identity::tenant_administration::CONFIGURATOR_ID;
	let entry = json!({"id":id,"version":"1.0.0","kind":"external_agent",
		"name":{"en":"Configurator"},"description":{"en":"Named like the Configurator"},
		"config":{"harness":"claude_code","model":"claude-sonnet-4-5","guidance":"Assist"}});

	let (status, refused) = common::post(&team.app, &team.token, "/api/registry", entry).await;

	assert_eq!(status, 403, "{refused}");
}

/// A Duty's saved Topology may seat a Person: the tick opens the Card as the
/// requester, so a person who can read it is asked, and one who cannot makes
/// the tick fail with `person_unavailable`.
#[rstest::rstest]
#[case::the_requester("requester", true)]
#[case::someone_who_cannot_read("bob", false)]
#[tokio::test]
async fn a_duty_team_with_a_person_seat_starts_only_when_that_person_can_read_the_card(
	#[case] person: &str,
	#[case] starts: bool,
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let team = saved_team(&fixture).await;
	let mut document = team.document.clone();
	document["participants"] = json!([
		document["participants"][0].clone(),
		{"id":"checker","person":person,"why":"A person confirms the result."}
	]);

	document["threads"] = json!([{"id":"check","participants":["worker","checker"],"writers":["worker","checker"],"ask":[],"pass":[],"why":"Confirm the result."}]);
	document["entry_points"] = json!(["worker"]);
	document["exit_points"] = json!(["worker"]);
	let reference = register_topology(&team, "person-team", &document).await;
	let (status, updated, duty) = duty_naming(&team, "Person team", &reference).await;
	assert_eq!(status, 200, "{updated}");
	team.make_due(duty).await;

	let report = test_root(async |outside| pass(outside, &team.runtime, Utc::now()).await)
		.await
		.unwrap();

	assert_eq!(report.started.len(), usize::from(starts), "{report:?}");
	if !starts {
		let reasons: Vec<Option<String>> =
			sqlx::query_scalar("SELECT reason FROM duty_ticks WHERE duty_id = $1")
				.bind(duty)
				.fetch_all(team.runtime.store.pool.fixture_driver())
				.await
				.unwrap();
		assert!(
			reasons
				.iter()
				.flatten()
				.any(|reason| reason.contains("person_unavailable")),
			"{reasons:?}"
		);
	}
}

/// How many human requests carry `prompt`, read outside any Tenant scope.
async fn questions_with_prompt(scenario: &Scenario, prompt: &str) -> i64 {
	let mut tx = scenario
		.runtime
		.store
		.pool
		.fixture_driver()
		.begin()
		.await
		.unwrap();
	sqlx::query("SET LOCAL aidash.scope = 'deployment'")
		.execute(&mut *tx)
		.await
		.unwrap();
	sqlx::query_scalar("SELECT count(*) FROM human_requests WHERE prompt = $1")
		.bind(prompt)
		.fetch_one(&mut *tx)
		.await
		.unwrap()
}
