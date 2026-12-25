//! Authorization endpoint regressions against the native route and database fixtures.
use crate::endpoint::{EndpointFixture, endpoint};
use aidash_application::tenancy::TEST_FIXTURE;
use aidash_server::apps::identity::models::{
	AuthorizationCredential, AuthorizationDecision, AuthorizationRevision,
};
use aidash_server::database::fixture::PoolFixture as _;
use aidash_server::database::test_root;
use aidash_server::{
	authorization::{
		Authorization,
		policy::{Evaluation, PolicyBundle},
	},
	store::Store,
};
use reinhardt::db::orm::Model;
use reinhardt::http::Handler;
use reinhardt::query::{
	Alias, Expr, ExprTrait, IntoIden, PostgresQueryBuilder, Query, QueryStatementBuilder,
	SimpleExpr,
};
use reinhardt::test::TestResponse;
use reinhardt::{Request, Response};
use serde_json::{Value, json};
use std::sync::Arc;
use uuid::Uuid;

#[rstest::rstest]
#[tokio::test]
async fn duty_policy_migration_renames_actions_without_enlarging_an_edited_policy(
	#[future]
	#[from(crate::native_database::database)]
	database: crate::native_database::DatabaseFixture,
) {
	let fixture = database.await;
	let directory = tempfile::tempdir().unwrap();
	let migrations = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations");
	let check = tokio::process::Command::new(env!("CARGO_BIN_EXE_manage"))
		.args(["migrationseeds", "--check", "--migration-dir"])
		.arg(migrations)
		.env_clear()
		.env("TOKIO_WORKER_THREADS", "2")
		.env("REINHARDT_SETTINGS_DIR", directory.path())
		.current_dir(directory.path())
		.kill_on_drop(true)
		.output()
		.await
		.unwrap();
	assert!(
		check.status.success(),
		"{}",
		String::from_utf8_lossy(&check.stderr)
	);

	let tenant = "edited-schedule-policy";
	fixture.tenant(tenant).await;
	let owner = fixture.owner_connection.clone().into_postgres().unwrap();
	let original = json!({
		"tenant": tenant,
		"groups": {"members": {}},
		"subjects": {"alice":{"kind":"user","groups":["members"]}},
		"policies": [
			{"id":"members","effect":"allow","subjects":{"groups":["members"]},
			 "actions":["schedule.create","thread.read"],"resources":{"kinds":["thread"]}},
			{"id":"no-administration","effect":"deny","subjects":{"groups":["members"]},
			 "actions":["schedule.administer"],"resources":{"kinds":["*"]}}
		]
	});
	let mut upgraded = original.clone();
	upgraded["policies"][0]["actions"][0] = json!("duty.create");
	upgraded["policies"][1]["actions"][0] = json!("duty.administer");
	let mut tx = owner.begin().await.unwrap();
	sqlx::query("SET LOCAL aidash.scope = 'deployment'")
		.execute(&mut *tx)
		.await
		.unwrap();
	sqlx::query(
		"INSERT INTO authorization_bundles (tenant, revision, document) VALUES ($1, 1, $2)",
	)
	.bind(tenant)
	.bind(&original)
	.execute(&mut *tx)
	.await
	.unwrap();
	sqlx::query("INSERT INTO authorization_revisions (tenant, revision, document, actor) VALUES ($1, 1, $2, 'fixture')")
		.bind(tenant)
		.bind(&original)
		.execute(&mut *tx)
		.await
		.unwrap();
	tx.commit().await.unwrap();

	for (sql, expected_revision, expected) in [
		(
			include_str!("../../../../migrations/identity/sql/forward/0098_duty_member_policy.sql"),
			2,
			&upgraded,
		),
		(
			include_str!(
				"../../../../migrations/identity/sql/backward/0098_duty_member_policy.sql"
			),
			3,
			&original,
		),
	] {
		let mut tx = owner.begin().await.unwrap();
		sqlx::raw_sql(sql).execute(&mut *tx).await.unwrap();
		let (revision, document): (i64, Value) = sqlx::query_as(
			"SELECT revision, document FROM authorization_bundles WHERE tenant = $1",
		)
		.bind(tenant)
		.fetch_one(&mut *tx)
		.await
		.unwrap();
		assert_eq!(revision, expected_revision);
		assert_eq!(&document, expected);
		tx.commit().await.unwrap();
	}
	let mut tx = owner.begin().await.unwrap();
	sqlx::query("SET LOCAL aidash.scope = 'deployment'")
		.execute(&mut *tx)
		.await
		.unwrap();
	let history: Vec<(i64, Value)> = sqlx::query_as(
		"SELECT revision, document FROM authorization_revisions WHERE tenant = $1 ORDER BY revision",
	)
	.bind(tenant)
	.fetch_all(&mut *tx)
	.await
	.unwrap();
	assert_eq!(
		history,
		[(1, original.clone()), (2, upgraded), (3, original)]
	);
	tx.commit().await.unwrap();
}

fn decoded(response: TestResponse) -> (u16, Value) {
	assert_eq!(
		response.content_type(),
		Some("application/json"),
		"{}",
		response.text()
	);
	(
		response.status_code(),
		response.json_value().expect("JSON endpoint response"),
	)
}

async fn request(
	app: &EndpointFixture,
	path: &str,
	body: Value,
	authenticated: bool,
) -> (u16, Value) {
	let client = if authenticated {
		&app.deployment_administrator
	} else {
		&app.anonymous
	};
	decoded(client.post(path, &body, "json").await.unwrap())
}

/// Revokes a credential through the same service the Tenant route calls: a
/// Deployment Administrator may not revoke a Tenant's credentials over HTTP (#484).
async fn revoke_credential(app: &EndpointFixture, tenant: &str, id: &str) {
	test_root(async |outside| {
		Authorization {
			pool: app.runtime.store.pool.clone(),
		}
		.revoke_credential(outside, tenant, Uuid::parse_str(id).unwrap())
		.await
	})
	.await
	.unwrap();
}

async fn get(app: &EndpointFixture, path: &str) -> (u16, Value) {
	decoded(app.deployment_administrator.get(path).await.unwrap())
}

async fn scoped_request(
	app: &EndpointFixture,
	token: &str,
	method: &str,
	path: &str,
	body: Value,
) -> (u16, Value) {
	assert!(
		matches!(method, "GET" | "POST" | "PATCH"),
		"unsupported test method: {method}"
	);
	let mut request = app
		.anonymous
		.request(method.parse().unwrap(), path)
		.header("Authorization", format!("Bearer {token}"));
	if method != "GET" {
		request = request.json(&body);
	}
	decoded(request.send().await.unwrap())
}

async fn stream_response(app: &EndpointFixture, path: &str, token: &str) -> Response {
	// APIClient buffers complete responses. Dispatch through the same production
	// fixture-owned production router to pause exactly between server-side SSE frames.
	app.router
		.handle(
			Request::builder()
				.uri(path)
				.header("authorization", format!("Bearer {token}"))
				.build()
				.unwrap(),
		)
		.await
		.unwrap()
}

fn bundle() -> Value {
	json!({
		"tenant":"acme",
		"subjects":{
			"alice":{"kind":"user","roles":["editor"],"groups":["research"],"attributes":{"department":"research"}},
			"agent":{"kind":"agent", "node": aidash_domain::nodes::NodeName::derived("acme"),"roles":["editor"],"attributes":{"department":"research"},"delegated_by":"alice"}
		},
		"groups":{"research":{"roles":["reader"]}},
		"roles":{"reader":{},"editor":{"inherits":["reader"]}},
		"policies":[{
			"id":"department-reader","effect":"allow","subjects":{"roles":["reader"]},
			"actions":["thread.read"],"resources":{"kinds":["thread"]},
			"condition":{"op":"eq","left":{"source":"subject","path":"/department"},
				"right":{"source":"resource","path":"/department"}}
		}]
	})
}

fn evaluation() -> Value {
	json!({"subject":"alice","action":"thread.read","resource":{
        "tenant":"acme","kind":"thread","id":"research-thread","attributes":{"department":"research"}},
        "environment":{"network":"internal"}})
}

fn thread_policy(tenant: &str) -> Value {
	json!({"tenant":tenant,"subjects":{"alice":{"kind":"user"},"bob":{"kind":"user"}},
        "policies":[{"id":"thread-owner","effect":"allow","subjects":{"ids":["alice"]},
            "actions":["thread.create","thread.read","thread.update","task.create","message.create","thread.events"],
            "resources":{"kinds":["thread"]},
            "condition":{"op":"eq","left":{"source":"resource","path":"/owner"},
                "right":{"source":"literal","value":"alice"}}},
            {"id":"node-use","effect":"allow","subjects":{"ids":["alice"]},"actions":["node.use"],"resources":{"kinds":["node"]}},
            {"id":"conversation","effect":"allow","subjects":{"ids":["alice"]},"actions":["conversation.create","conversation.read"],"resources":{"kinds":["conversation"]}},
            {"id":"thread-content","effect":"allow","subjects":{"ids":["alice"]},"actions":["task.read","message.read"],"resources":{"kinds":["task","message"]},"condition":{"op":"eq","left":{"source":"resource","path":"/owner"},"right":{"source":"literal","value":"alice"}}}]})
}

#[rstest::rstest]
#[tokio::test]
async fn subject_credentials_enforce_thread_isolation_and_live_revocation(
	#[future] endpoint: EndpointFixture,
) {
	let app = Arc::new(endpoint.await);
	let store = app.runtime.store.clone();
	let mut tokens = vec![];
	for tenant in ["acme", "other"] {
		crate::endpoint::tenant_root(&app.runtime, tenant).await;
		assert_eq!(
			request(
				&app,
				&format!("/api/authorization/{tenant}"),
				json!({"expected_revision":0,"bundle":thread_policy(tenant)}),
				true
			)
			.await
			.0,
			200
		);
		tokens.push(crate::endpoint::issued_credential(&app.runtime.store, tenant, "alice").await);
	}
	let token = tokens[0]["token"].as_str().unwrap();
	let other = tokens[1]["token"].as_str().unwrap();
	let thread_body = json!({"title":"private","request":"private-description","target_kind":"node","target":{"id":aidash_domain::nodes::NodeName::derived("acme"),"version":"1"}});
	let (status, thread) =
		scoped_request(&app, token, "POST", "/api/threads", thread_body.clone()).await;
	assert_eq!(status, 200, "thread creation: {thread}");
	let id = thread["id"].as_str().unwrap();
	let path = format!("/api/threads/{id}");
	assert_eq!(
		scoped_request(
			&app,
			other,
			"GET",
			&format!("{path}/executions?live=true"),
			Value::Null
		)
		.await
		.0,
		403
	);
	assert_eq!(
		scoped_request(&app, token, "GET", &path, Value::Null)
			.await
			.0,
		200
	);
	assert_eq!(
		scoped_request(&app, other, "GET", &path, Value::Null)
			.await
			.0,
		403
	);
	assert_eq!(
		scoped_request(
			&app,
			other,
			"PATCH",
			&path,
			json!({"revision":0,"title":"Stolen"})
		)
		.await
		.0,
		403
	);
	assert_eq!(
		scoped_request(
			&app,
			token,
			"PATCH",
			&path,
			json!({"revision":0,"title":"Tenant"})
		)
		.await
		.0,
		200
	);
	// Caller-controlled state must not replace the persisted owner used by ABAC.
	assert_eq!(
		scoped_request(&app, token, "GET", &path, Value::Null)
			.await
			.0,
		200
	);
	assert_eq!(
		scoped_request(
			&app,
			token,
			"POST",
			"/api/threads",
			json!({"title":"forged","tenant":"other","owner":"alice"})
		)
		.await
		.0,
		422 // Unknown JSON fields preserve the existing request contract.
	);
	let task = &thread["task"];
	assert_eq!(task["created_by"], "alice");
	let stored_task = aidash_server::database::test_root(async |outside| {
		store
			.task(
				outside,
				&TEST_FIXTURE,
				Uuid::parse_str(task["id"].as_str().unwrap()).unwrap(),
			)
			.await
	})
	.await
	.unwrap();
	let (status, _) = request(
		&app,
		&format!("/api/tasks/{}/delegate", stored_task.id),
		json!({"node_id":"aidash://untrusted","agent":{"id":"agent","version":"1.0.0"}}),
		true,
	)
	.await;
	assert_eq!(
		status, 403,
		"Deployment Administrator must not bypass missing execution authority"
	);
	assert_eq!(
		scoped_request(
			&app,
			token,
			"POST",
			&format!("{path}/channel-messages"),
			json!({"content":"private-message","idempotency_key":uuid::Uuid::new_v4()})
		)
		.await
		.0,
		200
	);
	let (status, own_state) = scoped_request(&app, token, "GET", "/api/state", Value::Null).await;
	assert_eq!(status, 200);
	assert_eq!(own_state["threads"].as_array().unwrap().len(), 1);
	assert_eq!(own_state["tasks"][0]["id"], task["id"]);
	assert_eq!(own_state["registry"], json!([]));
	assert_eq!(own_state["offering"], "self-hosted");
	let (status, administrator_state) = get(&app, "/api/state").await;
	assert_eq!(status, 200);
	assert_eq!(administrator_state["offering"], "self-hosted");
	assert_eq!(
		administrator_state["access"]["kind"],
		"deployment_administrator"
	);
	assert_eq!(administrator_state["registry"], json!([]));
	let (_, other_state) = scoped_request(&app, other, "GET", "/api/state", Value::Null).await;
	for key in [
		"threads",
		"tasks",
		"events",
		"runs",
		"conversations",
		"human_requests",
	] {
		assert_eq!(other_state[key], json!([]), "leaked {key}");
	}
	assert_eq!(
		scoped_request(&app, other, "GET", "/api/events", Value::Null).await,
		(
			200,
			json!({"cursor": 0, "partial": false, "events": [], "unconfirmed": []})
		)
	);
	assert_eq!(
		scoped_request(
			&app,
			other,
			"GET",
			&format!("/api/events?thread_id={id}"),
			Value::Null
		)
		.await
		.0,
		403
	);
	for path in [
		"/api/marketplace/administration?tenant=acme",
		"/api/transactions/participants",
		"/api/authorization/acme",
	] {
		assert_eq!(
			scoped_request(&app, token, "GET", path, Value::Null)
				.await
				.0,
			403,
			"unscoped path {path}"
		);
	}
	// A Deployment Administrator holds no Tenant authority: the credential list
	// is refused without a body that names a credential or token (#484).
	let (status, refused) = get(&app, "/api/authorization/acme/credentials").await;
	assert_eq!(status, 403, "{refused}");
	assert!(!refused.to_string().contains(token));
	assert!(!refused.to_string().contains("token_hash"));
	let credentials = serde_json::to_value(
		test_root(async |outside| {
			Authorization {
				pool: store.pool.clone(),
			}
			.credentials(outside, "acme")
			.await
		})
		.await
		.unwrap(),
	)
	.unwrap();
	assert!(!credentials.to_string().contains(token));
	assert!(!credentials.to_string().contains("token_hash"));
	assert_eq!(credentials[0]["id"], tokens[0]["credential"]["id"]);
	let credentials = app
		.database
		.fixture(async |tx| {
			Ok(AuthorizationCredential::objects()
				.all()
				.all_with_db(tx)
				.await?)
		})
		.await;
	let count = credentials
		.iter()
		.filter(|record| record.token_hash == token.as_bytes())
		.count();
	assert_eq!(count, 0, "plaintext token was stored as a digest");
	let mut changed = thread_policy("acme");
	changed["policies"] = json!([]);
	assert_eq!(
		request(
			&app,
			"/api/authorization/acme",
			json!({"expected_revision":1,"bundle":changed}),
			true
		)
		.await
		.0,
		200
	);
	assert_eq!(
		scoped_request(&app, token, "GET", &path, Value::Null)
			.await
			.0,
		403
	);
	assert_eq!(
		scoped_request(&app, token, "POST", "/api/threads", thread_body)
			.await
			.0,
		403
	);
	let (_, hidden) = scoped_request(&app, token, "GET", "/api/state", Value::Null).await;
	assert_eq!(hidden["threads"], json!([]));
	let credential_id = tokens[0]["credential"]["id"].as_str().unwrap();
	let revoke = format!("/api/authorization/acme/credentials/{credential_id}/revoke");
	// Revoking a Tenant's credential is Tenant authority, not Deployment administration.
	assert_eq!(request(&app, &revoke, json!({}), true).await.0, 403);
	revoke_credential(&app, "acme", credential_id).await;
	revoke_credential(&app, "acme", credential_id).await;
	assert_eq!(
		scoped_request(&app, token, "GET", "/api/state", Value::Null)
			.await
			.0,
		401
	);
	assert_eq!(
		scoped_request(
			&app,
			"invalid-subject-token",
			"GET",
			"/api/state",
			Value::Null
		)
		.await
		.0,
		401
	);
}

async fn subject_fixture(endpoint: EndpointFixture) -> (Arc<EndpointFixture>, Store, Value, Value) {
	let app = Arc::new(endpoint);
	let store = app.runtime.store.clone();
	crate::endpoint::tenant_root(&app.runtime, "acme").await;
	assert_eq!(
		request(
			&app,
			"/api/authorization/acme",
			json!({"expected_revision":0,"bundle":thread_policy("acme")}),
			true
		)
		.await
		.0,
		200
	);
	let credential = crate::endpoint::issued_credential(&app.runtime.store, "acme", "alice").await;
	let scope = aidash_application::tenancy::TenancyScope::tenant("acme").unwrap();
	let thread = json!(
		store
			.create_thread(&scope, "alice", "stream")
			.await
			.unwrap()
	);
	(app, store, credential, thread)
}

#[rstest::rstest]
#[tokio::test]
async fn a_large_scoped_response_retains_every_authorization_decision(
	#[future] endpoint: EndpointFixture,
) {
	// Arrange: visibility and event checks for 55 Threads cross an audit batch.
	let (app, store, credential, thread) = subject_fixture(endpoint.await).await;
	let scope = aidash_application::tenancy::TenancyScope::tenant("acme").unwrap();
	let mut ids = vec![thread["id"].as_str().unwrap().to_owned()];
	for index in 1..55 {
		let thread = store
			.create_thread(&scope, "alice", &format!("Audit {index}"))
			.await
			.unwrap();
		ids.push(thread.id.to_string());
	}
	let authorization = Authorization {
		pool: store.pool.clone(),
	};
	let cursor = test_root(async |outside| authorization.decisions(outside, "acme", 0, 200).await)
		.await
		.unwrap()
		.last()
		.map_or(0, |row| row["sequence"].as_i64().unwrap());
	// Act: the real HTTP boundary commits every pending decision with its response.
	let (status, state) = scoped_request(
		&app,
		credential["token"].as_str().unwrap(),
		"GET",
		"/api/state",
		Value::Null,
	)
	.await;
	// Assert: batching preserves the allowed decisions, their identities and order.
	assert_eq!(status, 200, "{state}");
	// The Thread list is the newest-50 window (#664 decision 1); the event
	// window still checks all 55 Threads, which crosses the audit batch.
	assert_eq!(state["threads"].as_array().unwrap().len(), 50);
	assert!(state["next_cursors"]["threads"].is_string(), "{state}");
	let audit =
		test_root(async |outside| authorization.decisions(outside, "acme", cursor, 200).await)
			.await
			.unwrap();
	assert!(audit.len() > 100, "the response must cross an audit batch");
	for id in ids {
		for action in ["thread.read", "thread.events"] {
			let decisions = audit
				.iter()
				.filter(|row| row["resource_id"] == id && row["action"] == action)
				.collect::<Vec<_>>();
			assert_eq!(decisions.len(), 1, "{action} for {id}");
			let row = decisions[0];
			assert_eq!(row["tenant"], "acme");
			assert_eq!(row["subject"], "alice");
			assert_eq!(row["revision"], 1);
			assert_eq!(row["decision"]["allowed"], true);
		}
	}
	assert!(
		audit
			.windows(2)
			.all(|pair| pair[0]["sequence"].as_i64().unwrap()
				< pair[1]["sequence"].as_i64().unwrap())
	);
}

#[rstest::rstest]
#[tokio::test]
async fn subject_receives_the_event_of_a_message_posted_into_a_visible_thread(
	#[future] endpoint: EndpointFixture,
) {
	use futures_util::StreamExt;
	use std::time::Duration;

	let (app, store, credential, thread) = subject_fixture(endpoint.await).await;
	let token = credential["token"].as_str().unwrap();
	let thread_id = Uuid::parse_str(thread["id"].as_str().unwrap()).unwrap();
	let cursor = test_root(async |outside| {
		store
			.events(outside, &TEST_FIXTURE, 0, Some(thread_id), 100)
			.await
	})
	.await
	.unwrap()
	.last()
	.unwrap()
	.sequence;
	let stream_path = format!("/api/events/stream?thread_id={thread_id}&after={cursor}");
	let mut response = stream_response(&app, &stream_path, token).await;
	assert_eq!(response.status, 200);
	let mut stream = response
		.take_stream_body()
		.expect("native streaming response");
	// Messages are flat (#1008): posting one is a `message.created` event of
	// the Thread itself, not a reply thread opened on a root message.
	let (status, posted) = scoped_request(
		&app,
		token,
		"POST",
		&format!("/api/threads/{thread_id}/channel-messages"),
		json!({"content":"Visible message","idempotency_key":Uuid::new_v4()}),
	)
	.await;
	assert_eq!(status, 200, "{posted}");
	let message_id = posted["message"]["id"].as_str().unwrap().to_owned();
	// This router fixture has no broker supervisor; exercise canonical fallback.
	let frame = tokio::time::timeout(Duration::from_secs(6), stream.next())
		.await
		.unwrap()
		.unwrap()
		.unwrap();
	let frame = String::from_utf8_lossy(&frame);
	assert!(frame.contains("message.created"), "{frame}");
	assert!(frame.contains(&message_id), "{frame}");
	let (status, events) = scoped_request(
		&app,
		token,
		"GET",
		&format!("/api/events?thread_id={thread_id}"),
		Value::Null,
	)
	.await;
	assert_eq!(status, 200, "{events}");
	assert!(events["events"].as_array().unwrap().iter().any(|event| {
		event["kind"] == "message.created"
			&& event["data"]["id"].as_str() == Some(message_id.as_str())
	}));
	assert!(
		!events.to_string().contains("message.thread_opened"),
		"no reply thread is opened: {events}"
	);
}

#[rstest::rstest]
#[tokio::test]
async fn subject_streams_recheck_buffered_frames_after_policy_and_credential_revocation(
	#[future] endpoint: EndpointFixture,
) {
	use futures_util::StreamExt;
	use std::time::Duration;
	let (app, store, credential, thread) = subject_fixture(endpoint.await).await;
	let token = credential["token"].as_str().unwrap();
	let thread_id = Uuid::parse_str(thread["id"].as_str().unwrap()).unwrap();
	store
		.message(
			&TEST_FIXTURE,
			thread_id,
			"alice",
			"must not escape a revoked stream",
			None,
		)
		.await
		.unwrap();
	let stream_path = format!("/api/events/stream?thread_id={thread_id}");
	for revoke_policy in [true, false] {
		let mut response = stream_response(&app, &stream_path, token).await;
		assert_eq!(response.status, 200);
		assert_eq!(response.headers["cache-control"], "no-store");
		let mut stream = response
			.take_stream_body()
			.expect("native streaming response");
		let first = tokio::time::timeout(Duration::from_secs(2), stream.next())
			.await
			.unwrap()
			.unwrap()
			.unwrap();
		assert!(String::from_utf8_lossy(&first).contains("event: mesh"));
		// The first poll buffered both thread.created and message.created.
		if revoke_policy {
			let mut denied = thread_policy("acme");
			denied["policies"] = json!([]);
			assert_eq!(
				request(
					&app,
					"/api/authorization/acme",
					json!({"expected_revision":1,"bundle":denied}),
					true
				)
				.await
				.0,
				200
			);
		} else {
			let id = credential["credential"]["id"].as_str().unwrap();
			revoke_credential(&app, "acme", id).await;
		}
		let next = tokio::time::timeout(Duration::from_secs(2), stream.next())
			.await
			.unwrap()
			.unwrap()
			.unwrap();
		let frame = String::from_utf8_lossy(&next);
		assert!(frame.contains("event: error"), "{frame}");
		assert!(!frame.contains("must not escape"));
		assert!(
			tokio::time::timeout(Duration::from_secs(2), stream.next())
				.await
				.unwrap()
				.is_none()
		);
		if revoke_policy {
			let response = stream_response(&app, &stream_path, token).await;
			assert_eq!(
				response.status, 403,
				"reconnecting must reevaluate authority before HTTP 200"
			);
			assert_eq!(
				request(
					&app,
					"/api/authorization/acme",
					json!({"expected_revision":2,"bundle":thread_policy("acme")}),
					true
				)
				.await
				.0,
				200
			);
		}
	}
}

#[rstest::rstest]
#[tokio::test]
async fn credential_revocation_serializes_with_thread_mutation(
	#[future] endpoint: EndpointFixture,
) {
	use std::time::Duration;
	let (app, store, credential, thread) = subject_fixture(endpoint.await).await;
	let token = credential["token"].as_str().unwrap().to_owned();
	let credential_id = Uuid::parse_str(credential["credential"]["id"].as_str().unwrap()).unwrap();
	let path = format!("/api/threads/{}", thread["id"].as_str().unwrap());
	// Pause at the durable event boundary, after the authorized UPDATE and
	// before commit, to test the actual HTTP mutation rather than a dry run.
	let mut barrier = app.database.connection.begin().await.unwrap();
	// Fixture-only LOCK TABLE pauses both event writer policies before publication.
	barrier
		.execute("LOCK TABLE public.events IN SHARE MODE", vec![])
		.await
		.unwrap();
	let patch = tokio::spawn({
		let app = app.clone();
		let token = token.clone();
		let path = path.clone();
		async move {
			scoped_request(
				&app,
				&token,
				"PATCH",
				&path,
				json!({"revision":0,"title":"Committed"}),
			)
			.await
		}
	});
	let waiting_query = Query::select()
		.column(Alias::new("pid"))
		.from(Alias::new("pg_stat_activity"))
		.and_where(
			Expr::col(Alias::new("datname")).eq(SimpleExpr::FunctionCall(
				"current_database".into_iden(),
				vec![],
			)),
		)
		.and_where(Expr::col(Alias::new("wait_event")).eq("relation"))
        .and_where(Expr::cust("pid IN (SELECT pid FROM pg_locks WHERE NOT granted AND mode = 'RowExclusiveLock' AND relation = 'public.events'::regclass)"))
		.limit(1)
		.to_string(PostgresQueryBuilder);
	tokio::time::timeout(Duration::from_secs(5), async {
		loop {
			if !app
				.database
				.connection
				.fetch_all(&waiting_query, vec![])
				.await
				.unwrap()
				.is_empty()
			{
				break;
			}
			tokio::time::sleep(Duration::from_millis(10)).await;
		}
	})
	.await
	.expect("mutation did not reach its event boundary");
	for statement in [
		Query::update()
			.table(Alias::new("authorization_credentials"))
			.value_expr(Alias::new("revoked_at"), Expr::value(chrono::Utc::now()))
			.and_where(Expr::col(Alias::new("id")).eq(Expr::value(credential_id)))
			.to_string(PostgresQueryBuilder),
		Query::update()
			.table(Alias::new("authorization_bundles"))
			.value_expr(Alias::new("updated_at"), Expr::value(chrono::Utc::now()))
			.and_where(Expr::col(Alias::new("tenant")).eq("acme"))
			.to_string(PostgresQueryBuilder),
	] {
		let mut attempt = app.database.begin_fixture().await;
		attempt.execute(&lock_timeout_sql(), vec![]).await.unwrap();
		let error = attempt.execute(&statement, vec![]).await.unwrap_err();
		assert_eq!(
			error.database_error().and_then(|error| error.code()),
			Some("55P03")
		);
		attempt.rollback().await.unwrap();
	}
	barrier.rollback().await.unwrap();
	assert_eq!(patch.await.unwrap().0, 200);
	revoke_credential(&app, "acme", &credential_id.to_string()).await;
	assert_eq!(
		scoped_request(
			&app,
			&token,
			"PATCH",
			&path,
			json!({"revision":1,"title":"Renamed"})
		)
		.await
		.0,
		401
	);
	let id = Uuid::parse_str(thread["id"].as_str().unwrap()).unwrap();
	assert_eq!(
		aidash_server::database::test_root(async |outside| store
			.thread(outside, &TEST_FIXTURE, id)
			.await)
		.await
		.unwrap()
		.title,
		"Committed"
	);
}

#[rstest::rstest]
#[tokio::test]
async fn credential_issuance_validates_subjects_lifetime_and_tenant_revocation(
	#[future] endpoint: EndpointFixture,
) {
	let (app, _, credential, _) = subject_fixture(endpoint.await).await;
	for body in [
		json!({"subject":"missing"}),
		json!({"subject":"alice","expires_in_seconds":0}),
		json!({"subject":"alice","expires_in_seconds":2592001}),
	] {
		// The Tenant-only route refuses the Administrator before it validates the body.
		assert_eq!(
			request(
				&app,
				"/api/authorization/acme/credentials",
				body.clone(),
				true
			)
			.await
			.0,
			403
		);
		// The host-side issuance validates the same inputs.
		let lifetime = body["expires_in_seconds"].as_i64().unwrap_or(3600);
		let subject = body["subject"].as_str().unwrap();
		assert!(
			test_root(async |outside| {
				aidash_server::apps::identity::services::subject_credential_command::issue(
					outside,
					&app.runtime.store.pool,
					"acme",
					subject,
					lifetime,
					"host_access",
				)
				.await
			})
			.await
			.is_err(),
			"{body}"
		);
	}
	let token = credential["token"].as_str().unwrap();
	assert_eq!(
		scoped_request(
			&app,
			token,
			"POST",
			"/api/authorization/acme/credentials",
			json!({"subject":"bob"})
		)
		.await
		.0,
		403
	);
	let id = credential["credential"]["id"].as_str().unwrap();
	assert_eq!(
		request(
			&app,
			&format!("/api/authorization/other/credentials/{id}/revoke"),
			json!({}),
			true
		)
		.await
		.0,
		403
	);
	assert!(
		test_root(async |outside| Authorization {
			pool: app.runtime.store.pool.clone(),
		}
		.revoke_credential(outside, "other", Uuid::parse_str(id).unwrap())
		.await)
		.await
		.is_err(),
		"another Tenant's credential is not found"
	);
	assert_eq!(
		scoped_request(&app, token, "GET", "/api/state", Value::Null)
			.await
			.0,
		200
	);
	let mut disabled = thread_policy("acme");
	disabled["subjects"]["alice"]["enabled"] = json!(false);
	assert_eq!(
		request(
			&app,
			"/api/authorization/acme",
			json!({"expected_revision":1,"bundle":disabled}),
			true
		)
		.await
		.0,
		200
	);
	assert!(
		test_root(async |outside| {
			aidash_server::apps::identity::services::subject_credential_command::issue(
				outside,
				&app.runtime.store.pool,
				"acme",
				"alice",
				3600,
				"host_access",
			)
			.await
		})
		.await
		.is_err(),
		"a disabled subject receives no credential"
	);
	assert_eq!(
		scoped_request(&app, token, "GET", "/api/state", Value::Null)
			.await
			.0,
		403
	);
	let id = Uuid::parse_str(id).unwrap();
	app.database
		.fixture(async |tx| {
			let mut expired = AuthorizationCredential::objects()
				.filter(AuthorizationCredential::field_id().eq(id))
				.get_with_db(tx)
				.await?;
			expired.created_at = chrono::Utc::now() - chrono::Duration::hours(2);
			expired.expires_at = chrono::Utc::now() - chrono::Duration::hours(1);
			AuthorizationCredential::objects()
				.update_with_conn(tx, &expired)
				.await?;
			Ok(())
		})
		.await;
	assert_eq!(
		scoped_request(&app, token, "GET", "/api/state", Value::Null)
			.await
			.0,
		401
	);
}

#[rstest::rstest]
#[case::read("thread.read", None)]
#[case::update("thread.update", Some("thread.read"))]
#[tokio::test]
async fn denied_thread_permissions_prevent_updates_and_preserve_audit(
	#[future] endpoint: EndpointFixture,
	#[case] denied_action: &str,
	#[case] earlier_allowed: Option<&str>,
) {
	let (app, store, credential, thread) = subject_fixture(endpoint.await).await;
	let mut policy = thread_policy("acme");
	policy["policies"].as_array_mut().unwrap().push(json!({
		"id":"thread-denied","effect":"deny","subjects":{"any":true},
		"actions":[denied_action],"resources":{"kinds":["thread"]}
	}));
	assert_eq!(
		request(
			&app,
			"/api/authorization/acme",
			json!({"expected_revision":1,"bundle":policy}),
			true
		)
		.await
		.0,
		200
	);
	let id = Uuid::parse_str(thread["id"].as_str().unwrap()).unwrap();
	let token = credential["token"].as_str().unwrap();
	assert_eq!(
		scoped_request(
			&app,
			token,
			"PATCH",
			&format!("/api/threads/{id}"),
			json!({"revision":0,"title":"Probe"})
		)
		.await
		.0,
		403
	);
	let unchanged = aidash_server::database::test_root(async |outside| {
		store.thread(outside, &TEST_FIXTURE, id).await
	})
	.await
	.unwrap();
	assert_eq!(unchanged.revision, 0);
	assert_ne!(unchanged.title, "Probe");
	let decisions = app
		.database
		.fixture(async |tx| {
			Ok(AuthorizationDecision::objects()
				.filter(AuthorizationDecision::field_resource_id().eq(id.to_string()))
				.filter(AuthorizationDecision::field_revision().eq(2))
				.all_with_db(tx)
				.await?)
		})
		.await;
	let rejected = decisions
		.iter()
		.filter(|record| record.decision.0["reason"] == "explicit_deny")
		.count();
	assert_eq!(
		rejected, 1,
		"denied request must remain in the audit without committing a mutation"
	);
	assert!(
		decisions
			.iter()
			.any(|record| record.action == denied_action && record.decision.0["allowed"] == false)
	);
	if let Some(action) = earlier_allowed {
		assert!(
			decisions
				.iter()
				.any(|record| record.action == action && record.decision.0["allowed"] == true),
			"the denied boundary retains earlier allowed checks too"
		);
	}
}

#[rstest::rstest]
#[tokio::test]
async fn authorization_api_enforces_policy_revision_revocation_and_audit(
	#[future] endpoint: EndpointFixture,
) {
	let app = Arc::new(endpoint.await);
	crate::endpoint::tenant_root(&app.runtime, "acme").await;
	let mut policy = bundle();
	let update = json!({"expected_revision":0,"bundle":policy});
	assert_eq!(
		request(&app, "/api/authorization/acme", update.clone(), false)
			.await
			.0,
		401
	);
	let (status, created) = request(&app, "/api/authorization/acme", update.clone(), true).await;
	assert_eq!(status, 200, "policy creation: {created}");
	assert_eq!(created["revision"], 1);
	assert_eq!(
		request(&app, "/api/authorization/acme", update, true)
			.await
			.0,
		409
	);
	let path = "/api/authorization/acme/evaluate";
	let (status, allowed) = request(&app, path, evaluation(), true).await;
	assert_eq!(status, 200);
	assert_eq!(allowed["allowed"], true);
	assert_eq!(allowed["revision"], 1);
	assert_eq!(allowed["matched_policies"], json!(["department-reader"]));

	let mut foreign = evaluation();
	foreign["resource"]["tenant"] = json!("other");
	assert_eq!(request(&app, path, foreign, true).await.1["allowed"], false);
	let mut absent = evaluation();
	absent["resource"]["attributes"] = json!({});
	assert_eq!(request(&app, path, absent, true).await.1["allowed"], false);
	let decisions = async || {
		app.database
			.fixture(async |tx| Ok(AuthorizationDecision::objects().count_with_conn(tx).await?))
			.await
	};
	let count = decisions().await;
	// Simulation reads Tenant policy effects: a Deployment Administrator is refused
	// and the dry run neither answers nor audits (#484).
	let (status, refused) =
		request(&app, "/api/authorization/acme/simulate", evaluation(), true).await;
	assert_eq!(status, 403, "{refused}");
	assert!(refused.get("allowed").is_none(), "{refused}");
	let service = Authorization {
		pool: app.runtime.store.pool.clone(),
	};
	let input: Evaluation = serde_json::from_value(evaluation()).unwrap();
	assert!(service.simulate("acme", &input).await.unwrap().allowed);
	let after = decisions().await;
	assert_eq!(count, after, "dry-run must not add an audit record");

	policy["policies"].as_array_mut().unwrap().push(json!({
		"id":"suspended","effect":"deny","subjects":{"ids":["alice"]},
		"actions":["*"],"resources":{"kinds":["*"]}
	}));
	let (status, _) = request(
		&app,
		"/api/authorization/acme",
		json!({"expected_revision":1,"bundle":policy}),
		true,
	)
	.await;
	assert_eq!(status, 200);
	let denied = request(&app, path, evaluation(), true).await.1;
	assert_eq!(denied["allowed"], false);
	assert_eq!(denied["reason"], "explicit_deny");
	assert_eq!(denied["revision"], 2);
	let mut delegated = evaluation();
	delegated["subject"] = json!("agent");
	let denied = request(&app, path, delegated.clone(), true).await.1;
	assert_eq!(
		denied["allowed"], false,
		"agent must not exceed its delegator's authority"
	);
	assert_eq!(denied["reason"], "delegation_denied");

	policy["policies"].as_array_mut().unwrap().pop();
	policy["subjects"]["alice"]["enabled"] = json!(false);
	assert_eq!(
		request(
			&app,
			"/api/authorization/acme",
			json!({"expected_revision":2,"bundle":policy}),
			true
		)
		.await
		.0,
		200
	);
	assert_eq!(
		request(&app, path, delegated, true).await.1["allowed"],
		false
	);
	assert_eq!(
		request(&app, path, evaluation(), true).await.1["reason"],
		"subject_disabled"
	);
	let history = app
		.database
		.fixture(async |tx| Ok(AuthorizationRevision::objects().count_with_conn(tx).await?))
		.await;
	assert_eq!(history, 3);
	let (status, snapshot) = get(&app, "/api/authorization/acme").await;
	assert_eq!(status, 200);
	assert_eq!(snapshot["revision"], 3);
	assert_eq!(snapshot["bundle"]["subjects"]["alice"]["enabled"], false);
	// The revision history and the decision audit are Tenant content: refused to
	// a Deployment Administrator without carrying any of it.
	for path in [
		"/api/authorization/acme/revisions?after=1&limit=1",
		"/api/authorization/acme/decisions?limit=1",
		"/api/authorization/acme/decisions?limit=1&include_counts=true",
		"/api/authorization/unknown/decisions",
	] {
		let (status, refused) = get(&app, path).await;
		assert_eq!(status, 403, "{path}: {refused}");
		assert!(!refused.to_string().contains("deployment_administrator"));
		assert!(refused.get("decision").is_none(), "{refused}");
	}
	let history = test_root(async |outside| service.revisions(outside, "acme", 1, 1).await)
		.await
		.unwrap();
	assert_eq!(history.len(), 1);
	assert_eq!(history[0]["revision"], 2);
	let administrator = crate::endpoint::administrator_identity(&app.runtime.store.pool).await;
	assert_eq!(
		history[0]["actor"],
		format!("deployment_administrator:oidc:{administrator}")
	);
	let decisions = test_root(async |outside| service.decisions(outside, "acme", 0, 1).await)
		.await
		.unwrap();
	assert_eq!(decisions.len(), 1);
	assert_eq!(decisions[0]["decision"]["allowed"], true);
	assert!(decisions[0].get("attributes").is_none());
}

#[rstest::rstest]
#[tokio::test]
async fn authorization_transaction_blocks_revocation_and_concurrent_updates_keep_history_consistent(
	#[future] endpoint: EndpointFixture,
) {
	let app = endpoint.await;
	let store = app.runtime.store.clone();
	let service = Authorization {
		pool: store.pool.clone(),
	};
	let policy: PolicyBundle = serde_json::from_value(bundle()).unwrap();
	crate::endpoint::tenant_root_in(store.pool.fixture_driver(), "acme").await;
	service
		.replace("acme", 0, policy.clone(), "deployment_administrator")
		.await
		.unwrap();
	let input: Evaluation = serde_json::from_value(evaluation()).unwrap();
	let mut tx = store.pool.begin(&TEST_FIXTURE).await.unwrap();
	let decision = Authorization::evaluate_in_transaction(&mut tx, "acme", &input)
		.await
		.unwrap();
	assert!(decision.allowed);
	let mut concurrent = app.database.begin_fixture().await;
	concurrent
		.execute(&lock_timeout_sql(), vec![])
		.await
		.unwrap();
	let update = Query::update()
		.table(Alias::new("authorization_bundles"))
		.value_expr(
			Alias::new("revision"),
			Expr::col(Alias::new("revision")).add(1_i64),
		)
		.and_where(Expr::col(Alias::new("tenant")).eq("acme"))
		.to_string(PostgresQueryBuilder);
	let error = concurrent.execute(&update, vec![]).await.unwrap_err();
	assert_eq!(
		error.database_error().and_then(|error| error.code()),
		Some("55P03")
	);
	concurrent.rollback().await.unwrap();
	tx.commit().await.unwrap();
	let mut revoked = policy.clone();
	revoked.subjects.get_mut("alice").unwrap().enabled = false;
	let (one, two) = tokio::join!(
		service.replace("acme", 1, revoked, "deployment_administrator"),
		service.replace("acme", 1, policy, "deployment_administrator")
	);
	assert_ne!(one.is_ok(), two.is_ok());
	let error = one.err().or_else(|| two.err()).unwrap();
	assert!(matches!(error, aidash_server::Error::Conflict(_)));
	let snapshot =
		aidash_server::database::test_root(async |outside| service.snapshot(outside, "acme").await)
			.await
			.unwrap();
	let revisions = test_root(async |outside| service.revisions(outside, "acme", 0, 100).await)
		.await
		.unwrap();
	assert_eq!(snapshot.revision, 2);
	assert_eq!(revisions.len(), 2);
	assert_eq!(
		revisions[1]["document"],
		serde_json::to_value(snapshot.bundle).unwrap()
	);
	assert!(
		service
			.replace(
				"other",
				0,
				serde_json::from_value(bundle()).unwrap(),
				"deployment_administrator"
			)
			.await
			.is_err()
	);
	assert!(matches!(
		test_root(async |outside| service.revisions(outside, "other", 0, 100).await).await,
		Err(aidash_server::Error::NotFound(_))
	));
}

fn lock_timeout_sql() -> String {
	Query::select()
		.expr(SimpleExpr::FunctionCall(
			"set_config".into_iden(),
			vec![
				Expr::value("lock_timeout").into(),
				Expr::value("100ms").into(),
				Expr::value(true).into(),
			],
		))
		.to_string(PostgresQueryBuilder)
}

/// A replacement that keeps no group able to administer the Tenant is saved,
/// and says so (#1170); one that keeps the Initial Policy's groups says nothing.
#[rstest::rstest]
#[tokio::test]
async fn a_replacement_without_an_administrator_group_is_saved_with_a_warning(
	#[future] endpoint: EndpointFixture,
) {
	let app = endpoint.await;
	let tenant = "acme";
	crate::endpoint::tenant_root(&app.runtime, tenant).await;
	let (status, saved) = request(
		&app,
		&format!("/api/authorization/{tenant}"),
		json!({"expected_revision":0,"bundle":thread_policy(tenant)}),
		true,
	)
	.await;
	assert_eq!(status, 200, "{saved}");
	assert_eq!(
		saved["warnings"],
		json!([{
			"code": "no_administrator_group",
			"message": saved["warnings"][0]["message"],
		}])
	);
	let revision = saved["revision"].as_i64().unwrap();
	let initial = aidash_domain::identity::tenancy::initial_policy(tenant, false).unwrap();
	let (status, saved) = request(
		&app,
		&format!("/api/authorization/{tenant}"),
		json!({"expected_revision":revision,"bundle":initial}),
		true,
	)
	.await;
	assert_eq!(status, 200, "{saved}");
	assert_eq!(saved["warnings"], json!([]));
}
