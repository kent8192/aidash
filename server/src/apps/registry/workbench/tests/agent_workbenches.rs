#![allow(clippy::disallowed_methods)] // Fixtures reach the database outside a tenancy scope.
use aidash_server::database::fixture::PoolFixture as _;
use aidash_server::database::test_root;
#[allow(unused_imports)]
use aidash_server_test_support::fixtures as common;
use common::native_application as application_fixture;
use common::upstream_fixtures as upstream;
use common::{cleanup, request};
use reinhardt::ServerRouter as Router;
use rstest::fixture;
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use upstream::reply;

async fn finished_test(app: &common::TestApplication, token: &str, path: &str, id: &str) -> Value {
	for _ in 0..100 {
		let (_, sessions) = common::get(app, token, path).await;
		let session = sessions
			.as_array()
			.unwrap()
			.iter()
			.find(|item| item["id"] == id)
			.unwrap()
			.clone();
		if session["status"] != "running" {
			return session;
		}
		tokio::time::sleep(std::time::Duration::from_millis(50)).await;
	}
	panic!("test session did not finish: {id}");
}

fn agent() -> Value {
	// Exclude unrelated native-memory schemas from the external-Tool sandbox fixture.
	json!({"id":"","version":"1.0.0","kind":"agent","name":{"en":"Test agent"},"description":{"en":"Authoring fixture"},"capabilities":["summarize"],"tags":[],"languages":["en"],"schema":{},"config":{"model":{"id":"fixture-model","version":"1.0.0"},"instructions":"Summarize carefully","bindings":[],"remove_default":["memory_list","memory_grep","memory_read","memory_amend"]}})
}

#[rstest::rstest]
#[tokio::test]
async fn simulated_test_never_invokes_the_registered_external_tool(
	#[future(awt)] application_fixture: common::ApplicationFixture,

	#[future(awt)]
	#[from(simulated_test_never_invokes_the_registered_external_tool_provider)]
	fixture: SimulatedTestNeverInvokesTheRegisteredExternalToolProvider,
) {
	let tool_hits = fixture.state.tool_hits;
	let real_hits = fixture.state.real_hits;
	let server = fixture.server;

	let endpoint = server.url.clone();
	let (f, url, schema) = application_fixture.runtime.parts();
	// The model fixture is a Keyless endpoint on loopback (ADR 0036).
	f.store.keyless.permit_origin_of(&endpoint).unwrap();
	let app = application_fixture.application.clone();
	common::tenant_root_in(f.store.pool.fixture_driver(), "acme").await;
	let deployment_administrator = common::administrator_token(&f.store.pool).await;
	for (id, kind, config) in [
		(
			"fixture-model",
			"model",
			// The default tools, including the Schedule tools (#557), outgrow 32,768.
			json!({"provider":"openai_compatible","model_id":"fixture","endpoint":format!("{endpoint}/v1"),"context_window":65536,"provider_max_output_tokens":2048,"modalities":["text"],"cost":{}}),
		),
		(
			"fixture-tool",
			"tool",
			json!({"registry_deployment":f.config.deployment,"provider":"integration.http@1","operation":"invoke","default_alias":"plugin_0","tier":"integration","narrow":{},"transport":{"transport":"http","endpoint":format!("{endpoint}/effect"),"replay":"read_only"}}),
		),
	] {
		let entry = json!({"id":id,"version":"1.0.0","kind":kind,"name":{"en":id},"description":{"en":"fixture"},"capabilities":[],"tags":[],"languages":["en"],"schema":{},"config":config});
		test_root(async |outside| {
			f.registry
				.register(
					outside,
					&aidash_domain::tenancy::TenantName::new("acme").unwrap(),
					serde_json::from_value(entry).unwrap(),
				)
				.await
		})
		.await
		.unwrap();
	}
	let bundle = json!({"tenant":"acme","subjects":{"alice":{"kind":"user"}},"policies":[{"id":"profiles","effect":"allow","subjects":{"ids":["alice"]},"actions":["workbench.test_profile.update","workbench.test_limits.update"],"resources":{"kinds":["*"]}},{"id":"creator","effect":"allow","subjects":{"ids":["alice"]},"actions":["agent_draft.create","agent_draft.read","agent_draft.write","agent_draft.test","agent_dependency.read"],"resources":{"kinds":["agent_draft","registry_entry"]}}]});
	common::tenant_root(&f, "acme").await;
	assert_eq!(
		common::post(
			&app,
			&deployment_administrator,
			"/api/authorization/acme",
			json!({"expected_revision":0,"bundle":bundle})
		)
		.await
		.0,
		200
	);
	let token = &common::subject_credential(&f.store, "acme", "alice").await;
	// The default test limits (40,000 input bytes, 32,768 total tokens) no
	// longer hold an Agent with every default tool. This test is about the
	// simulated tool, so it raises them to the Deployment's ceilings.
	let limits_path = "/api/workbench/test-limits/acme";
	let (status, read) = common::get(&app, token, limits_path).await;
	assert_eq!(status, 200, "test limits: {read}");
	let mut limits = read["limits"].clone();
	for field in ["max_input_bytes", "max_steps"] {
		limits[field] = read["ceilings"][field].clone();
	}
	let (status, saved) = request(&app, token, "PUT", limits_path, limits).await;
	assert_eq!(status, 200, "test limits: {saved}");
	let mut entry = agent();
	entry["config"]["bindings"] = json!([{"kind":"tool","target":{"registry_deployment":f.config.deployment,"id":"fixture-tool","version":"1.0.0"},"alias":"plugin_0","narrow":{},"exposure":"eager"}]);
	entry["config"]["exposure"] = json!({"version":"deferred@1"});
	let (status, draft) =
		common::post(&app, token, "/api/workbench/drafts", json!({"entry":entry})).await;
	assert_eq!(status, 200, "draft: {draft}");
	// The default tools alone take most of the default 16,384-token total limit, so a two-step
	// session (the call, then the answer) needs a Tenant limit the default tools fit twice.
	// Write at the revision the limits have now, so an existing row is not a conflict.
	let (status, current) = request(
		&app,
		token,
		"GET",
		"/api/workbench/test-limits/acme",
		Value::Null,
	)
	.await;
	assert_eq!(status, 200, "test limits: {current}");
	let limits = current["limits"].clone();
	let (status, saved) = request(
		&app,
		token,
		"PUT",
		"/api/workbench/test-limits/acme",
		limits,
	)
	.await;
	assert_eq!(status, 200, "test limits: {saved}");
	let path = format!(
		"/api/workbench/drafts/{}/tests",
		draft["id"].as_str().unwrap()
	);
	for (fixtures, expected) in [
		(json!({}), "blocked"),
		(
			json!({"plugin_0":{"status":"success","response":{"ok":true}}}),
			"completed",
		),
	] {
		let (status, session) = common::post(
			&app,
			token,
			&path,
			json!({"expected_revision":1,"message":"Please use the tool","fixtures":fixtures}),
		)
		.await;
		assert_eq!(status, 200, "start test: {session}");
		let id = session["id"].as_str().unwrap();
		let mut finished = Value::Null;
		for _ in 0..100 {
			let (_, sessions) = common::get(&app, token, &path).await;
			finished = sessions
				.as_array()
				.unwrap()
				.iter()
				.find(|item| item["id"] == id)
				.unwrap()
				.clone();
			if finished["status"] != "running" {
				break;
			}
			tokio::time::sleep(std::time::Duration::from_millis(50)).await;
		}
		assert_eq!(finished["status"], expected, "session: {finished}");
		assert_eq!(finished["tool_calls"][0]["name"], "plugin_0");
	}
	assert_eq!(
		tool_hits.load(Ordering::SeqCst),
		0,
		"simulation reached a real tool endpoint"
	);
	let (status, profile) = request(&app, token, "PUT", "/api/workbench/test-profiles/acme/sandbox", json!({"expected_revision":0,"enabled":true,"rules":[{"tool":{"id":"fixture-tool","version":"1.0.0"},"endpoint":format!("{endpoint}/test-effect"),"read_only_verified":true,"allowed_actions":["read"],"allowed_resources":["sandbox"]}]})).await;
	assert_eq!(status, 200, "profile: {profile}");
	let (status, visible) = common::get(
		&app,
		token,
		&format!(
			"/api/workbench/test-profiles?draft_id={}",
			draft["id"].as_str().unwrap()
		),
	)
	.await;
	assert_eq!(status, 200, "visible profiles: {visible}");
	assert_eq!(visible[0]["id"], "sandbox");
	assert!(
		visible[0].get("rules").is_none(),
		"profile scope should not leak from list"
	);
	let (status, real) = common::post(&app, token, &path, json!({"expected_revision":1,"message":"Use the confined Tool","mode":"real","profile_id":"sandbox"})).await;
	assert_eq!(status, 200, "real test: {real}");
	let id = real["id"].as_str().unwrap();
	let mut finished = Value::Null;
	for _ in 0..100 {
		let (_, sessions) = common::get(&app, token, &path).await;
		finished = sessions
			.as_array()
			.unwrap()
			.iter()
			.find(|item| item["id"] == id)
			.unwrap()
			.clone();
		if finished["status"] != "running" {
			break;
		}
		tokio::time::sleep(std::time::Duration::from_millis(50)).await;
	}
	assert_eq!(finished["status"], "completed", "real session: {finished}");
	assert_eq!(finished["tool_calls"][0]["outcome"], "real");
	assert_eq!(real_hits.load(Ordering::SeqCst), 1);
	assert_eq!(tool_hits.load(Ordering::SeqCst), 0);
	let (status, continued) = common::post(&app, token, &path, json!({"expected_revision":1,"message":"Continue the conversation","mode":"real","profile_id":"sandbox","continue_from":id})).await;
	assert_eq!(status, 200, "continue: {continued}");
	let continuation = finished_test(&app, token, &path, continued["id"].as_str().unwrap()).await;
	assert_eq!(
		continuation["status"], "completed",
		"continuation: {continuation}"
	);
	assert!(
		continuation["conversation"].as_array().unwrap().len()
			> finished["conversation"].as_array().unwrap().len()
	);
	assert_eq!(
		real_hits.load(Ordering::SeqCst),
		1,
		"continuation unexpectedly repeated a Tool"
	);
	let (status, reset) = common::post(&app, token, &path, json!({"expected_revision":1,"message":"Fresh conversation after reset","mode":"real","profile_id":"sandbox"})).await;
	assert_eq!(status, 200, "reset: {reset}");
	let reset = finished_test(&app, token, &path, reset["id"].as_str().unwrap()).await;
	assert_eq!(reset["status"], "completed", "reset session: {reset}");
	assert_eq!(real_hits.load(Ordering::SeqCst), 2);
	let (status, revised) = request(&app, token, "PUT", "/api/workbench/test-profiles/acme/sandbox", json!({"expected_revision":1,"enabled":true,"rules":[{"tool":{"id":"fixture-tool","version":"1.0.0"},"endpoint":format!("{endpoint}/test-effect"),"read_only_verified":true,"allowed_actions":["read"],"allowed_resources":["other"]}]})).await;
	assert_eq!(status, 200, "revised profile: {revised}");
	let (status, denied) = common::post(&app, token, &path, json!({"expected_revision":1,"message":"Try outside the test resource","mode":"real","profile_id":"sandbox"})).await;
	assert_eq!(status, 200, "denied test: {denied}");
	let denied = finished_test(&app, token, &path, denied["id"].as_str().unwrap()).await;
	assert_ne!(
		denied["status"], "completed",
		"out-of-profile call completed: {denied}"
	);
	assert_eq!(denied["status"], "blocked");
	assert_eq!(denied["tool_calls"][0]["outcome"], "denied");
	assert_eq!(
		real_hits.load(Ordering::SeqCst),
		2,
		"out-of-profile call reached the endpoint"
	);
	// A later Tenant promise applies to the next sandbox model send as well.
	{
		use aidash_server::apps::identity::models::TenantDataProtection;
		use reinhardt::db::orm::Model;
		let policy = TenantDataProtection::build()
			.tenant("acme")
			.level("no_training")
			.forbid_plan_connections(false)
			.forbid_keyless_endpoints(true)
			.updated_at(chrono::Utc::now())
			.updated_by("fixture")
			.finish();
		f.store
			.pool
			.atomic(&aidash_application::tenancy::TEST_FIXTURE, async |tx| {
				TenantDataProtection::objects()
					.insert_with_executor(tx, &policy)
					.await
					.map_err(reinhardt::core::exception::Error::from)?;
				Ok(())
			})
			.await
			.unwrap();
	}
	let (status, refused) = common::post(
		&app,
		token,
		&path,
		json!({"expected_revision":1,"message":"Tenant content after the policy raise"}),
	)
	.await;
	assert_eq!(status, 200, "{refused}");
	let refused = finished_test(&app, token, &path, refused["id"].as_str().unwrap()).await;
	assert_eq!(refused["status"], "failed", "{refused}");
	assert!(
		refused["error"]
			.as_str()
			.unwrap()
			.contains("forbids Keyless endpoints"),
		"{refused}"
	);
	assert_eq!(tool_hits.load(Ordering::SeqCst), 0);
	assert_eq!(real_hits.load(Ordering::SeqCst), 2);
	drop(server);
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn draft_conflict_register_and_factual_inspection(
	#[future(awt)] application_fixture: common::ApplicationFixture,
) {
	let (f, url, schema) = application_fixture.runtime.parts();
	let app = application_fixture.application.clone();
	common::tenant_root_in(f.store.pool.fixture_driver(), "acme").await;
	let deployment_administrator = common::administrator_token(&f.store.pool).await;
	let model = json!({"id":"fixture-model","version":"1.0.0","kind":"model","name":{"en":"Fixture model"},"description":{"en":"Fixture"},"capabilities":[],"tags":[],"languages":["en"],"schema":{},"config":{"provider":"openai_compatible","model_id":"fixture","endpoint":"http://127.0.0.1:9999/v1","context_window":65536,"provider_max_output_tokens":2048,"modalities":["text"],"cost":{}}});
	test_root(async |outside| {
		f.registry
			.register(
				outside,
				&aidash_domain::tenancy::TenantName::new("acme").unwrap(),
				serde_json::from_value(model).unwrap(),
			)
			.await
	})
	.await
	.unwrap();
	let bundle = json!({"tenant":"acme","subjects":{"alice":{"kind":"user"},"bob":{"kind":"user"}},"policies":[
		{"id":"profiles","effect":"allow","subjects":{"ids":["alice"]},"actions":["workbench.test_profile.update"],"resources":{"kinds":["*"]}},
		{"id":"creator","effect":"allow","subjects":{"ids":["alice"]},"actions":["agent_draft.create","agent_draft.read","agent_draft.write","agent_draft.register","agent_draft.test","agent_draft.share","agent_draft.transfer","agent_draft.archive","agent_dependency.read","agent_version.inspect","agent_incident.manage","agent_incident.read"],"resources":{"kinds":["agent_draft","registry_entry","agent_version","agent_incident"]}},
		{"id":"registrar","effect":"allow","subjects":{"ids":["alice"]},"actions":["registry.create"],"resources":{"kinds":["*"]}},
		{"id":"editor","effect":"allow","subjects":{"ids":["bob"]},"actions":["agent_draft.read","agent_draft.write"],"resources":{"kinds":["agent_draft"]}}
	]});
	common::tenant_root(&f, "acme").await;
	let (status, body) = common::post(
		&app,
		&deployment_administrator,
		"/api/authorization/acme",
		json!({"expected_revision":0,"bundle":bundle}),
	)
	.await;
	assert_eq!(status, 200, "policy: {body}");
	let alice_token = &common::subject_credential(&f.store, "acme", "alice").await;
	let bob_token = &common::subject_credential(&f.store, "acme", "bob").await;
	let (status, draft) = common::post(
		&app,
		alice_token,
		"/api/workbench/drafts",
		json!({"entry":agent(),"documents":[],"release_notes":"First version"}),
	)
	.await;
	assert_eq!(status, 200, "draft: {draft}");
	let draft_id = draft["id"].as_str().unwrap();
	let agent_id = draft["entry"]["id"].as_str().unwrap();
	assert!(draft["entry"]["config"].get("schema_version").is_none());
	assert!(
		draft["entry"]["config"]
			.get("allow_task_creation")
			.is_none()
	);
	let mut invalid = draft["entry"].clone();
	invalid["config"]["allow_task_creation"] = Value::Null;
	assert_eq!(
		request(
			&app,
			alice_token,
			"PUT",
			&format!("/api/workbench/drafts/{draft_id}"),
			json!({"expected_revision":1,"entry":invalid})
		)
		.await
		.0,
		400
	);
	assert_eq!(
		common::get(
			&app,
			bob_token,
			&format!("/api/workbench/drafts/{draft_id}")
		)
		.await
		.0,
		403
	);
	let mut changed = draft["entry"].clone();
	changed["config"]["instructions"] = json!("Summarize accurately and cite sources");
	let path = format!("/api/workbench/drafts/{draft_id}");
	let validate_path = format!("{path}/validate");
	let (status, validation) = common::post(
		&app,
		alice_token,
		&validate_path,
		json!({"expected_revision":1}),
	)
	.await;
	assert_eq!(status, 200, "validation: {validation}");
	assert_eq!(validation["revision"], 1);
	assert_eq!(validation["valid"], true);
	let (status, saved) = request(
		&app,
		alice_token,
		"PUT",
		&path,
		json!({"expected_revision":1,"entry":changed,"documents":[],"release_notes":"First version"}),
	)
	.await;
	assert_eq!(status, 200, "save: {saved}");
	assert_eq!(saved["revision"], 2);
	assert_eq!(
		request(
			&app,
			alice_token,
			"PUT",
			&path,
			json!({"expected_revision":1,"entry":changed,"documents":[],"release_notes":"stale"})
		)
		.await
		.0,
		409
	);
	let (status, validated) = common::post(
		&app,
		alice_token,
		&validate_path,
		json!({"expected_revision":2}),
	)
	.await;
	assert_eq!(status, 200, "validation: {validated}");
	assert_eq!(validated["valid"], true, "validation: {validated}");
	assert_eq!(validated["revision"], 2);
	let register_path = format!("{path}/register");
	let (status, registration) = common::post(
		&app,
		alice_token,
		&register_path,
		json!({"expected_revision":1}),
	)
	.await;
	assert_eq!(status, 409, "stale registration: {registration}");
	assert_eq!(
		registration["error"],
		"draft revision changed or is archived"
	);
	let (status, versions) = common::get(&app, alice_token, &format!("{path}/versions")).await;
	assert_eq!(status, 200, "versions: {versions}");
	assert_eq!(versions, json!([]));
	let (status, registration) = common::post(
		&app,
		alice_token,
		&register_path,
		json!({"expected_revision":2}),
	)
	.await;
	assert_eq!(status, 200, "register: {registration}");
	assert_eq!(registration["entry"]["id"], agent_id);
	assert_eq!(registration["behavioral_tested"], false);
	assert!(
		registration["carry_results"]
			.as_array()
			.unwrap()
			.iter()
			.any(|result| {
				result["carried"] == false
					&& result["changed"] == json!(["no earlier carrying approval"])
			})
	);
	let (status, versions) = common::get(&app, alice_token, &format!("{path}/versions")).await;
	assert_eq!(status, 200, "versions: {versions}");
	assert_eq!(versions[0]["entry"]["id"], agent_id);
	assert_eq!(versions[0]["entry"], registration["entry"]);
	assert_eq!(versions[0]["draft_revision"], 2);
	assert_eq!(versions[0]["release_notes"], "First version");
	assert_eq!(versions[0]["behavioral_tested"], false);
	assert_eq!(
		common::post(
			&app,
			alice_token,
			&register_path,
			json!({"expected_revision":2})
		)
		.await
		.0,
		200
	);
	let catalog = aidash_server::database::test_root(async |outside| {
		aidash_server::authorization::Authorization {
			pool: f.store.pool.clone(),
		}
		.catalog(
			outside,
			"acme",
			&aidash_domain::nodes::NodeName::derived("acme"),
		)
		.await
	})
	.await
	.unwrap();
	assert!(catalog.is_empty(), "{catalog:?}");
	assert_eq!(
		common::get(
			&app,
			alice_token,
			&format!("/api/registry/{agent_id}/1.0.0")
		)
		.await
		.0,
		403
	);
	let trust_path = format!("/api/workbench/versions/{agent_id}/1.0.0");
	let (status, inspection) = common::get(&app, alice_token, &trust_path).await;
	assert_eq!(status, 200, "inspection: {inspection}");
	assert_eq!(inspection["external_assessment_available"], false);
	assert_eq!(inspection["threads"], json!([]));
	assert_eq!(inspection["test_evidence"], json!([]));
	let (status, incident) = common::post(&app, alice_token, &format!("{trust_path}/incidents"), json!({"severity":"medium","owner":"alice","notes":"Manual report","evidence":[{"title":"Observation","content":"Fixed copy"}]})).await;
	assert_eq!(status, 200, "incident: {incident}");
	let (status, archived_incident) = request(&app, alice_token, "PUT", &format!("/api/workbench/incidents/{}", incident["id"].as_str().unwrap()), json!({"expected_revision":1,"severity":"medium","status":"open","archived":true,"owner":"alice","notes":"Manual report","add_evidence":[]})).await;
	assert_eq!(status, 200, "archive open incident: {archived_incident}");
	assert_eq!(archived_incident["evidence_expires_at"], Value::Null);
	let (status, report) = common::get(
		&app,
		alice_token,
		&format!("{trust_path}/report?format=json"),
	)
	.await;
	assert_eq!(status, 200, "report: {report}");
	assert_eq!(report["permission_context"]["tenant"], "acme");
	assert_eq!(report["permission_context"]["subject"], "alice");
	assert!(
		report["note"]
			.as_str()
			.unwrap()
			.contains("no Trust assessment")
	);
	assert!(
		report["incidents"][0]["evidence"][0]
			.get("content")
			.is_none()
	);
	assert_eq!(
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			aidash_server::workbench::purge_incident_evidence(outside, &f.store.pool).await
		}))
		.await
		.unwrap(),
		0
	);
	let incident_path = format!(
		"/api/workbench/incidents/{}",
		incident["id"].as_str().unwrap()
	);
	assert_eq!(request(&app, alice_token, "PUT", &incident_path, json!({"expected_revision":2,"severity":"medium","status":"resolved","archived":true,"owner":"alice","notes":"Manual report","add_evidence":[]})).await.0, 200);
	{
		let query_bind_1 = incident["id"]
			.as_str()
			.unwrap()
			.parse::<uuid::Uuid>()
			.unwrap();
		sqlx::query(
			&reinhardt::query::Query::update()
				.table(reinhardt::query::Alias::new("agent_incidents"))
				.value_expr(
					reinhardt::query::Alias::new("evidence_expires_at"),
					reinhardt::query::Expr::cust("clock_timestamp() - interval '1 day'"),
				)
				.and_where(
					reinhardt::query::SimpleExpr::from(reinhardt::query::Expr::col(
						reinhardt::query::Alias::new("id"),
					))
					.eq(SimpleExpr::CustomWithExpr(
						"(?)".to_owned(),
						vec![Expr::value(query_bind_1.to_owned()).into()],
					)),
				)
				.to_string(reinhardt::query::PostgresQueryBuilder),
		)
		.execute(f.store.pool.fixture_driver())
		.await
	}
	.unwrap();
	assert_eq!(
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			aidash_server::workbench::purge_incident_evidence(outside, &f.store.pool).await
		}))
		.await
		.unwrap(),
		1
	);
	let (_, expired) = common::get(&app, alice_token, &incident_path).await;
	assert_eq!(expired["evidence"][0]["content"], Value::Null);
	assert!(expired["evidence_expired_at"].is_string());
	let (status, reopened) = request(&app, alice_token, "PUT", &incident_path, json!({"expected_revision":3,"severity":"medium","status":"open","archived":false,"owner":"alice","notes":"Reopened after expiry","add_evidence":[]})).await;
	assert_eq!(status, 200, "reopen expired incident: {reopened}");
	assert_eq!(reopened["evidence"][0]["content"], Value::Null);
	let share_path = format!("{path}/shares");
	assert_eq!(
		common::post(
			&app,
			alice_token,
			&share_path,
			json!({"subject":"bob","can_edit":false,"enabled":true,"include_documents":false})
		)
		.await
		.0,
		200
	);
	assert_eq!(common::get(&app, bob_token, &path).await.0, 200);
	assert_eq!(
		request(
			&app,
			bob_token,
			"PUT",
			&path,
			json!({"expected_revision":2,"entry":saved["entry"]})
		)
		.await
		.0,
		403
	);
	assert_eq!(
		common::post(
			&app,
			alice_token,
			&share_path,
			json!({"subject":"bob","can_edit":true,"enabled":true,"include_documents":false})
		)
		.await
		.0,
		200
	);
	let (status, edited) = request(
		&app,
		bob_token,
		"PUT",
		&path,
		json!({"expected_revision":2,"entry":saved["entry"],"release_notes":"Editor update"}),
	)
	.await;
	assert_eq!(status, 200, "shared edit: {edited}");
	assert_eq!(edited["revision"], 3);
	assert_eq!(
		common::post(
			&app,
			bob_token,
			&register_path,
			json!({"expected_revision":3})
		)
		.await
		.0,
		403
	);
	assert_eq!(
		common::post(
			&app,
			alice_token,
			&register_path,
			json!({"expected_revision":3})
		)
		.await
		.0,
		409
	);
	let private_documents =
		json!([{"name":"notes.txt","media_type":"text/plain","text":"Private note"}]);
	let (status, with_documents) = request(&app, alice_token, "PUT", &path, json!({"expected_revision":3,"entry":edited["entry"],"documents":private_documents,"release_notes":"Add reference"})).await;
	assert_eq!(status, 200, "add private document: {with_documents}");
	assert_eq!(common::get(&app, bob_token, &path).await.0, 403);
	let (_, shares) = common::get(&app, alice_token, &share_path).await;
	assert_eq!(shares[0]["documents_current"], false);
	assert_eq!(
		common::post(
			&app,
			alice_token,
			&share_path,
			json!({"subject":"bob","can_edit":true,"enabled":true,"include_documents":false})
		)
		.await
		.0,
		400
	);
	assert_eq!(
		common::post(
			&app,
			alice_token,
			&share_path,
			json!({"subject":"bob","can_edit":true,"enabled":true,"include_documents":true})
		)
		.await
		.0,
		200
	);
	assert_eq!(common::get(&app, bob_token, &path).await.0, 200);
	let (status, duplicate) = common::post(
		&app,
		alice_token,
		&format!("{path}/duplicate"),
		json!({"expected_revision":4}),
	)
	.await;
	assert_eq!(status, 200, "duplicate: {duplicate}");
	assert_ne!(duplicate["entry"]["id"], agent_id);
	assert_eq!(duplicate["source_id"], agent_id);
	assert_eq!(
		common::post(
			&app,
			alice_token,
			&format!("{path}/archive"),
			json!({"expected_revision":4,"archived":true})
		)
		.await
		.0,
		200
	);
	assert_eq!(
		common::post(
			&app,
			alice_token,
			&format!("{path}/archive"),
			json!({"expected_revision":5,"archived":false})
		)
		.await
		.0,
		200
	);
	assert_eq!(
		common::post(
			&app,
			alice_token,
			&format!("{path}/transfer"),
			json!({"expected_revision":6,"new_owner":"bob"})
		)
		.await
		.0,
		200
	);
	assert_eq!(common::get(&app, alice_token, &path).await.0, 403);
	assert_eq!(common::get(&app, bob_token, &path).await.0, 200);
	let restricted = json!({"tenant":"acme","subjects":{"alice":{"kind":"user"},"bob":{"kind":"user"}},"policies":[
		{"id":"profiles","effect":"allow","subjects":{"ids":["alice"]},"actions":["workbench.test_profile.update"],"resources":{"kinds":["*"]}},
		{"id":"creator","effect":"allow","subjects":{"ids":["alice"]},"actions":["agent_draft.create","agent_draft.read","agent_draft.write","agent_draft.register","agent_draft.test","agent_dependency.read"],"resources":{"kinds":["agent_draft","registry_entry"]}}
	]});
	assert_eq!(
		common::post(
			&app,
			&deployment_administrator,
			"/api/authorization/acme",
			json!({"expected_revision":1,"bundle":restricted})
		)
		.await
		.0,
		200
	);
	assert_eq!(common::get(&app, alice_token, &trust_path).await.0, 403);
	assert_eq!(
		common::get(
			&app,
			alice_token,
			&format!("{trust_path}/report?format=json")
		)
		.await
		.0,
		403
	);
	assert_eq!(common::get(&app, alice_token, &path).await.0, 403);
	cleanup(f, &url, &schema).await;
}

use reinhardt::query::{ExprTrait as _, QueryStatementBuilder as _};

use reinhardt::query::SimpleExpr;

use reinhardt::query::Expr;

#[derive(Clone)]
struct SimulatedTestNeverInvokesTheRegisteredExternalToolState {
	tool_hits: std::sync::Arc<std::sync::atomic::AtomicUsize>,
	real_hits: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}
#[fixture]
fn simulated_test_never_invokes_the_registered_external_tool_state()
-> SimulatedTestNeverInvokesTheRegisteredExternalToolState {
	SimulatedTestNeverInvokesTheRegisteredExternalToolState {
		tool_hits: Arc::new(AtomicUsize::new(0)),
		real_hits: Arc::new(AtomicUsize::new(0)),
	}
}
#[fixture]
fn simulated_test_never_invokes_the_registered_external_tool_router(
	#[from(simulated_test_never_invokes_the_registered_external_tool_state)]
	state: SimulatedTestNeverInvokesTheRegisteredExternalToolState,
) -> std::sync::Arc<Router> {
	use std::sync::atomic::Ordering;
	let tool_hits = state.tool_hits.clone();
	let real_hits = state.real_hits.clone();
	let hits = tool_hits.clone();
	let confined_hits = real_hits.clone();
	std::sync::Arc::new(reinhardt::test::stub::StubRouter::new()
.route("/v1/chat/completions", http::Method::POST, reply(|request: reinhardt::Request| {let body = request.json::<Value>().unwrap();async move {
			let context = body["messages"][1]["content"].as_str().unwrap_or("");
			if context.contains("\"conversation\"") {
				reinhardt::Response::ok().with_json(&json!({"choices":[{"finish_reason":"stop","message":{"content":"Simulated result received"}}],"usage":{"prompt_tokens":40,"completion_tokens":6}})).unwrap()
			} else {
			reinhardt::Response::ok().with_json(&json!({"choices":[{"finish_reason":"tool_calls","message":{"content":"","tool_calls":[{"id":"call-1","function":{"name":"plugin_0","arguments":"{\"action\":\"read\",\"resource\":\"sandbox\",\"input\":\"safe\"}"}}]}}],"usage":{"prompt_tokens":30,"completion_tokens":5}})).unwrap()
			}
		}}))
.route("/effect", http::Method::POST, reply(move |_request: reinhardt::Request| { let hits = hits.clone(); async move { hits.fetch_add(1, Ordering::SeqCst); reinhardt::Response::ok().with_json(&json!({"effect":"unexpected"})).unwrap() } }))
.route("/test-effect", http::Method::POST, reply(move |_request: reinhardt::Request| { let hits = confined_hits.clone(); async move { hits.fetch_add(1, Ordering::SeqCst); reinhardt::Response::ok().with_json(&json!({"effect":"confined"})).unwrap() } })).into_server_router())
}
struct SimulatedTestNeverInvokesTheRegisteredExternalToolProvider {
	state: SimulatedTestNeverInvokesTheRegisteredExternalToolState,
	server: reinhardt::test::fixtures::server::TestServerGuard,
}
#[fixture]
async fn simulated_test_never_invokes_the_registered_external_tool_provider(
	#[from(simulated_test_never_invokes_the_registered_external_tool_state)]
	state: SimulatedTestNeverInvokesTheRegisteredExternalToolState,
	#[from(simulated_test_never_invokes_the_registered_external_tool_router)]
	#[with(state.clone())]
	_router: std::sync::Arc<Router>,
	#[future(awt)]
	#[from(upstream::upstream)]
	#[with(_router.clone())]
	server: reinhardt::test::fixtures::server::TestServerGuard,
) -> SimulatedTestNeverInvokesTheRegisteredExternalToolProvider {
	SimulatedTestNeverInvokesTheRegisteredExternalToolProvider { state, server }
}
