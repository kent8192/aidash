use super::*;
use aidash_application::tenancy::TEST_FIXTURE;
use aidash_server::database::fixture::PoolFixture as _;
use reinhardt::query::Expr;
use sha2::{Digest, Sha256};

#[rstest::rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn buffered_resource_revocation_filters_without_rewinding(
	#[future(awt)]
	#[from(sse_fixture)]
	#[with(Duration::from_millis(250), Duration::from_secs(30), 128)]
	root: Arc<Fixture>,
) {
	let fixture = root;
	let ws = fixture.threads[0];
	fixture
		.f
		.store
		.message(&TEST_FIXTURE, ws, "alice", "protected message", None)
		.await
		.unwrap();
	let message = aidash_server::database::test_root(async |outside| {
		fixture.f.store.snapshot(outside, &TEST_FIXTURE, ws).await
	})
	.await
	.unwrap()
	.messages[0]
		.id;
	let (status, visible) = request(
		&fixture.app,
		&fixture.token,
		"GET",
		&format!("/api/events?thread_id={ws}"),
		Value::Null,
	)
	.await;
	assert_eq!(status, 200);
	assert!(
		visible["events"]
			.as_array()
			.unwrap()
			.iter()
			.any(|event| event["kind"] == "message.created"
				&& event["data"]["id"] == message.to_string())
	);
	let mut stream = fixture.stream(0, Some(ws), None).await;
	assert_eq!(frame(&mut stream).await.1["type"], "thread.created");
	// The first frame proves the page containing the later message has been
	// loaded. Revoke only that resource before polling the remaining page.
	let mut denied = policy(fixture.f.config.deployment.as_str());
	denied["policies"].as_array_mut().unwrap().push(json!({"id":"message-denied","effect":"deny","subjects":{"any":true},"actions":["message.read"],"resources":{"kinds":["message"],"ids":[message]}}));
	for (revision, bundle) in [
		(1, denied),
		(2, policy(fixture.f.config.deployment.as_str())),
	] {
		common::replace_policy(&fixture.f.store, "acme", bundle).await;
		let allowed = fixture.emit(ws, 100 + revision).await;
		assert_eq!(
			frame(&mut stream).await,
			(
				allowed.sequence,
				allowed.cloud_event(fixture.f.config.deployment.as_str())
			)
		);
	}
	drop(stream);
	fixture.finish().await;
}

#[rstest::rstest]
#[case::session_revoked("session", "revoked_at")]
#[case::session_expired("session", "expires_at")]
#[case::session_idle_expired("session", "last_activity_at")]
#[case::mapping_disabled("mapping", "enabled")]
#[case::identity_disabled("identity", "disabled_at")]
#[case::deployment_administrator_grant_removed("deployment_administrator", "enabled")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn browser_invalidation_closes_idle_and_unpolled_buffered_streams(
	#[case] change: &str,
	#[case] column: &str,
	#[future(awt)]
	#[from(browser_sse_fixture)]
	root: Arc<Fixture>,
) {
	let fixture = root;
	let issuer = "https://accounts.google.com";
	let identity = Uuid::new_v4();
	let session = Uuid::new_v4();
	let mapping = Uuid::new_v4();
	{
		let query_bind_1 = identity;
		let query_bind_2 = issuer;
		sqlx::query(
			&Query::insert()
				.into_table(Alias::new("dashboard_identities"))
				.columns(["id", "issuer", "subject", "last_valid_at"].map(Alias::new))
				.from_subquery(
					reinhardt::query::Query::select()
						.expr(Expr::value(query_bind_1.to_owned()))
						.expr(Expr::value(query_bind_2.to_owned()))
						.expr(Expr::val("browser-fixture"))
						.expr(Expr::cust("clock_timestamp()"))
						.to_owned(),
				)
				.to_string(PostgresQueryBuilder),
		)
		.execute(fixture.f.store.pool.fixture_driver())
		.await
	}
	.unwrap();
	{
		let query_bind_1 = session;
		let query_bind_2 = common::browser_session_digest(b"sse-browser-session");
		let query_bind_3 = Sha256::digest(b"csrf").to_vec();
		let query_bind_4 = identity;
		sqlx::query(
			&Query::insert()
				.into_table(Alias::new("dashboard_sessions"))
				.columns(
					[
						"id",
						"token_hash",
						"csrf_hash",
						"identity_id",
						"created_at",
						"last_activity_at",
						"expires_at",
					]
					.map(Alias::new),
				)
				.from_subquery(
					reinhardt::query::Query::select()
						.expr(SimpleExpr::CustomWithExpr(
							"(?)".to_owned(),
							vec![Expr::value(query_bind_1.to_owned()).into()],
						))
						.expr(SimpleExpr::CustomWithExpr(
							"(?)".to_owned(),
							vec![Expr::value(query_bind_2.to_owned()).into()],
						))
						.expr(SimpleExpr::CustomWithExpr(
							"(?)".to_owned(),
							vec![Expr::value(query_bind_3.to_owned()).into()],
						))
						.expr(SimpleExpr::CustomWithExpr(
							"(?)".to_owned(),
							vec![Expr::value(query_bind_4.to_owned()).into()],
						))
						.expr(Expr::cust("clock_timestamp()"))
						.expr(Expr::cust("clock_timestamp()"))
						.expr(Expr::cust("clock_timestamp()+interval '12 hours'"))
						.to_owned(),
				)
				.to_string(PostgresQueryBuilder),
		)
		.execute(fixture.f.store.pool.fixture_driver())
		.await
	}
	.unwrap();
	// The Mapping binds its own credential: disabling the Mapping or its
	// identity stops that credential, while the fixture's bearer below stays
	// independent of the browser state.
	let mapping_credential = uuid::Uuid::parse_str(
		common::issued_credential(&fixture.f.store, "acme", "alice").await["credential"]["id"]
			.as_str()
			.unwrap(),
	)
	.unwrap();
	{
		let query_bind_1 = mapping;
		let query_bind_2 = identity;
		let query_bind_3 = mapping_credential;
		sqlx::query(
			&Query::insert()
				.into_table(Alias::new("dashboard_mappings"))
				.columns(
					["id", "identity_id", "tenant", "subject", "credential_id"].map(Alias::new),
				)
				.from_subquery(
					reinhardt::query::Query::select()
						.expr(Expr::value(query_bind_1.to_owned()))
						.expr(Expr::value(query_bind_2.to_owned()))
						.expr(Expr::val("acme"))
						.expr(Expr::val("alice"))
						.expr(Expr::value(query_bind_3.to_owned()))
						.to_owned(),
				)
				.to_string(PostgresQueryBuilder),
		)
		.execute(fixture.f.store.pool.fixture_driver())
		.await
	}
	.unwrap();
	let selector = if change == "deployment_administrator" {
		{
			let query_bind_1 = identity;
			sqlx::query(
				&Query::insert()
					.into_table(Alias::new("dashboard_deployment_administrator_grants"))
					.columns([Alias::new("identity_id")])
					.from_subquery(
						reinhardt::query::Query::select()
							.expr(SimpleExpr::CustomWithExpr(
								"(?)".to_owned(),
								vec![Expr::value(query_bind_1.to_owned()).into()],
							))
							.to_owned(),
					)
					.to_string(PostgresQueryBuilder),
			)
			.execute(fixture.f.store.pool.fixture_driver())
			.await
		}
		.unwrap();
		"deployment_administrator".to_owned()
	} else {
		format!("mapping:acme:{mapping}")
	};
	let mut responses = Vec::new();
	for (thread, after) in [(fixture.threads[0], 0), (fixture.threads[1], -1)] {
		let response = fixture
			.app
			.clone()
			.native_oneshot(
				Request::get(format!(
					"/api/events/stream?after={after}&thread_id={thread}"
				))
				.header("cookie", "__Host-aidash-session=sse-browser-session")
				.header("x-aidash-context", &selector)
				.body(bytes::Bytes::new())
				.unwrap(),
			)
			.await
			.unwrap();
		// A Deployment Administrator context reads no Tenant Thread, so it
		// never holds a stream for the grant removal to close (#484).
		if change == "deployment_administrator" {
			assert_eq!(response.status, 403);
			fixture.finish().await;
			return;
		}
		assert_eq!(response.status, 200);
		responses.push(response);
	}
	until(|| fixture.service.snapshot().query_causes[0] == 3).await;
	let reads = fixture.service.snapshot().event_queries;
	assert_eq!(fixture.open(-1, None, None).await.status, 503);
	let (table, key, id) = match change {
		"session" => ("dashboard_sessions", "id", session),
		"mapping" => ("dashboard_mappings", "id", mapping),
		"identity" => ("dashboard_identities", "id", identity),
		"deployment_administrator" => (
			"dashboard_deployment_administrator_grants",
			"identity_id",
			identity,
		),
		_ => unreachable!(),
	};
	let value = if column == "enabled" {
		Expr::val(false)
	} else if column == "last_activity_at" {
		Expr::cust("clock_timestamp()-interval '1 day'")
	} else {
		Expr::cust("clock_timestamp()")
	};
	{
		let query_bind_1 = id;
		sqlx::query(
			&Query::update()
				.table(Alias::new(table))
				.value_expr(Alias::new(column), value)
				.and_where(Expr::col(Alias::new(key)).eq(Expr::value(query_bind_1.to_owned())))
				.to_string(PostgresQueryBuilder),
		)
		.execute(fixture.f.store.pool.fixture_driver())
		.await
	}
	.unwrap();
	// Retain both bodies unpolled past the independent browser/authority check.
	// Closed streams keep their connection admissions until the transport drops
	// the response bodies, even if no further body polling occurs.
	until(|| fixture.service.snapshot().registered_scopes == 0).await;
	assert_eq!(fixture.service.snapshot().event_queries, reads);
	assert_eq!(fixture.service.snapshot().backpressure_disconnects, 0);
	let blocked = fixture
		.app
		.clone()
		.native_oneshot(
			Request::get("/api/events/stream?after=-1")
				.header("authorization", format!("Bearer {}", fixture.token))
				.body(bytes::Bytes::new())
				.unwrap(),
		)
		.await
		.unwrap();
	assert_eq!(blocked.status, 503);
	drop(blocked);
	for mut response in responses {
		let body = tokio::time::timeout(Duration::from_secs(1), async {
			let mut bytes = bytes::BytesMut::new();
			let mut stream = response.take_stream_body().unwrap();
			while let Some(chunk) = stream.next().await {
				bytes.extend_from_slice(&chunk?);
			}
			Ok::<_, Box<dyn std::error::Error + Send + Sync>>(bytes.freeze())
		})
		.await
		.unwrap()
		.unwrap();
		assert!(!String::from_utf8_lossy(&body).contains("event: mesh"));
	}
	// The fixture credential backs the mapping, so it inherits a disabled
	// mapping or identity. A credential outside the mapping proves the closed
	// streams released their admissions.
	let replacement_token =
		common::issued_credential(&fixture.f.store, "acme", "alice").await["token"]
			.as_str()
			.unwrap()
			.to_owned();
	let replacement = fixture
		.app
		.clone()
		.native_oneshot(
			Request::get("/api/events/stream?after=-1")
				.header("authorization", format!("Bearer {replacement_token}"))
				.body(bytes::Bytes::new())
				.unwrap(),
		)
		.await
		.unwrap();
	assert_eq!(replacement.status, 200);
	drop(replacement);
	fixture.finish().await;
}

use reinhardt::query::{ExprTrait as _, QueryStatementBuilder as _};

use reinhardt::query::SimpleExpr;

#[fixture]
fn browser_sse_runtime(sse_runtime: common::RuntimeFuture) -> common::RuntimeFuture {
	async move {
		let mut runtime = sse_runtime.await;
		runtime.federation.config.oidc = Some(aidash_server::config::OidcConfig {
			issuer: "https://accounts.google.com".into(),
			client_id: "aidash".into(),
			client_secret: "fixture".into(),
			public_origin: "https://127.0.0.1:8080".into(),
			session_absolute_seconds: 43200,
			session_idle_seconds: 1800,
		});
		runtime
	}
	.boxed()
	.shared()
}
#[fixture]
fn browser_sse_fixture(
	#[from(sse_service)] service: sse::Service,
	browser_sse_runtime: common::RuntimeFuture,
	#[from(sse_fixture)]
	#[with(Duration::from_secs(60),Duration::from_secs(30),2,service.clone(),browser_sse_runtime.clone())]
	root: SseFuture,
) -> SseFuture {
	drop((service, browser_sse_runtime));
	root
}
