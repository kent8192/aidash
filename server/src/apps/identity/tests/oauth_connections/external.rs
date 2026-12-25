//! One PostgreSQL-backed grant, one refresh, and two independent callers on the wire.
use super::{common, personal_credentials};
use aidash_application::{oauth_clients::Put, tenant_secrets::Ownership};
use aidash_domain::oauth_connections::OAuthProvider;
use aidash_server::database::test_root;
use aidash_server::{
	apps::execution::repositories::scope_egress::{DurableScopes, ScratchAuthority},
	federation::Home,
	tool::{PluginTool, Tool, ToolContext},
};

use reinhardt_test::msw::{MockResponse, MockServiceWorker, rest};
use serde_json::json;
use std::sync::Arc;
use uuid::Uuid;

#[path = "../../../execution/tests/support/secret_attachment.rs"]
mod secret_attachment;
// Terminate TLS in front of the msw worker so registration exercises the production
// HTTPS requirement and both callers reach the same protected resource.
async fn tls_upstream(
	mock: &MockServiceWorker,
) -> (
	String,
	reqwest::Client,
	Vec<u8>,
	tokio::task::JoinHandle<()>,
) {
	use tokio_rustls::{
		TlsAcceptor,
		rustls::{ServerConfig, pki_types::PrivatePkcs8KeyDer},
	};
	let cert = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
	let der = cert.cert.der().clone();
	let config = ServerConfig::builder_with_provider(Arc::new(
		tokio_rustls::rustls::crypto::aws_lc_rs::default_provider(),
	))
	.with_safe_default_protocol_versions()
	.unwrap()
	.with_no_client_auth()
	.with_single_cert(
		vec![der.clone()],
		PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der()).into(),
	)
	.unwrap();
	let acceptor = TlsAcceptor::from(Arc::new(config));
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let origin = format!("https://{}", listener.local_addr().unwrap());
	let upstream: std::net::SocketAddr = mock.url().trim_start_matches("http://").parse().unwrap();
	let server = tokio::spawn(async move {
		let mut jobs = tokio::task::JoinSet::new();
		loop {
			let (socket, _) = listener.accept().await.unwrap();
			let acceptor = acceptor.clone();
			jobs.spawn(async move {
				let mut secure = acceptor.accept(socket).await.unwrap();
				let mut plain = tokio::net::TcpStream::connect(upstream).await.unwrap();
				let _ = tokio::io::copy_bidirectional(&mut secure, &mut plain).await;
			});
		}
	});
	let client = reqwest::Client::builder()
		.no_proxy()
		.redirect(reqwest::redirect::Policy::none())
		.tls_certs_only([reqwest::Certificate::from_der(&der).unwrap()])
		.build()
		.unwrap();
	(origin, client, der.to_vec(), server)
}
#[rstest::rstest]
#[tokio::test]
async fn configured_oauth_refreshes_once_for_external_service_and_http_tool(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let (mut f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let mock = MockServiceWorker::new();
	mock.start().await;
	let issuer = mock.url();
	let (origin, upstream, ca, tls) = tls_upstream(&mock).await;
	let resource = format!("{origin}/api");
	mock.handle(
		rest::post("/token")
			.header("authorization", "Basic Y2xpZW50OnNlY3JldA==")
			.expect(3)
			.respond_with(|request| {
			let body = request.body.clone().unwrap_or_default();
			if body.contains("refresh_token=rotated") {
				return MockResponse::json(json!({"error":"invalid_grant"})).with_status(400);
			}
			let (token, ttl) = if body.contains("grant_type=authorization_code") {
				assert!(body.contains("code_verifier="));
				("old", 30)
			} else {
				assert!(
					body.contains("grant_type=refresh_token")
						&& body.contains("refresh_token=rotating")
				);
				("fresh", 3600)
			};
			assert!(!body.contains("resource="));
			MockResponse::json(
				json!({"token_type":"Bearer","access_token":token,"refresh_token":if token=="old" {"rotating"}else{"rotated"},"expires_in":ttl}),
			)
		}),
	);
	for (verb, route) in [("GET", "/api/service"), ("POST", "/api/tool")] {
		let handler = match verb {
			"GET" => rest::get(route),
			_ => rest::post(route),
		};
		mock.handle(
			handler
				.header("authorization", "Bearer fresh")
				.expect(1)
				.respond(MockResponse::json(json!({"ok":true}))),
		);
	}
	let (_, token, _) = common::bootstrap(&f, &app, "http://127.0.0.1:9").await;
	let handoff =
		common::start_research_handoff(&f, &token, "OAuth", "Call the service", "Call the service")
			.await;
	let run = handoff.agent_run;
	let owner = test_root(async |outside| {
		aidash_server::apps::identity::repositories::oauth_connections::owner_of_run(
			outside, &f.store, &run,
		)
		.await
	})
	.await
	.unwrap()
	.unwrap();
	personal_credentials::configure(&mut f).await;
	let oauth = Arc::new(aidash_integrations::oauth::McpOAuth::for_test().unwrap());
	aidash_server::bootstrap::configure_oauth_connections(
		&mut f.store,
		Some((oauth.clone(), oauth)),
		&serde_json::from_value(json!({})).unwrap(),
		aidash_server::bootstrap::ProcessRole::Server,
	)
	.unwrap();
	let clients = personal_credentials::clients(&f);
	aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
		clients
			.put(
				outside,
				"acme",
				&owner.subject,
				None,
				Put {
					owner: Ownership::Me,
					issuer: issuer.clone(),
					client_id: "client".into(),
					client_secret: Some("secret".into()),
					expected_revision: 0,
					provider: Some(OAuthProvider {
						authorization_endpoint: format!("{issuer}/authorize"),
						token_endpoint: format!("{issuer}/token"),
						resource: resource.clone(),
						scopes: vec!["offline.access".into()],
					}),
				},
			)
			.await
	}))
	.await
	.unwrap();
	let connection = f.store.oauth_connections.clone().unwrap();
	let node = aidash_domain::nodes::NodeName::derived("acme");
	f.store.keyless.permit_origin_of(&origin).unwrap();
	let entry = json!({"id":"fixture","kind":"external_service","version":"1.0.0","name":{"en":"Fixture"},"description":{"en":"Local HTTPS service"},"config":{"base_url":format!("{resource}/"),"methods":["GET"],"oauth_connection":resource}});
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
	let authorization = aidash_server::authorization::Authorization {
		pool: f.store.pool.clone(),
	};
	aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
		authorization
			.set_catalog(
				outside,
				"acme",
				&node,
				&aidash_domain::registry::EntityRef {
					id: "fixture".into(),
					version: "1.0.0".into(),
				},
				0,
				true,
				"deployment_administrator",
			)
			.await
	}))
	.await
	.unwrap();
	let settings = aidash_domain::scratch::ScratchSettings {
		external_services: ["fixture".to_owned()].into(),
		..Default::default()
	};
	let (status, created) = common::post(
		&app,
		&token,
		"/api/scratch-spaces",
		json!({"node":node,"name":"OAuth calls","settings":settings}),
	)
	.await;
	assert_eq!(status, 200, "{created}");
	let space: Uuid = serde_json::from_value(created["id"].clone()).unwrap();
	let grant = test_root(async |outside| {
		connection
			.begin_configured(
				outside,
				&owner,
				&issuer,
				Some(space),
				&resource,
				&[],
				&"https://aidash.example/callback".parse().unwrap(),
				"/",
			)
			.await
	})
	.await
	.unwrap();
	assert!(
		grant
			.authorization_url
			.contains("code_challenge_method=S256")
	);
	assert!(grant.authorization_url.contains("scope=offline.access"));
	assert_eq!(
		test_root(async |outside| connection
			.complete(outside, grant.pending, Some("code"), None)
			.await)
		.await
		.unwrap(),
		aidash_application::oauth_connections::Outcome::Connected
	);
	assert!(
		test_root(async |outside| connection
			.space_bearer(outside, &owner, &resource, Uuid::new_v4())
			.await)
		.await
		.is_err()
	);

	let config = json!({"transport":"http","endpoint":format!("{resource}/tool"),"replay":"idempotent","oauth_connection":resource});
	let entry = json!({
	   "id":"fixture-http","version":"1.0.0","kind":"tool","name":{"en":"Fixture"},
	   "description":{"en":"Fixture"},"schema":{"type":"object"},
	   "config":{"provider":"integration.http@1","operation":"invoke","default_alias":"fixture","tier":"integration","transport":config}
	});
	let tool = PluginTool {
		entry: serde_json::from_value(entry).unwrap(),
		alias: "fixture".into(),
		config: serde_json::from_value(config).unwrap(),
		transport: aidash_integrations::tools::HttpTools::new(
			f.store.keyless.clone(),
			f.store
				.tool_clients
				.clone()
				.with_test_client(upstream.clone()),
		),
	};
	let pool = sqlx::PgPool::connect(&common::with_login(&url, "aidash_egress"))
		.await
		.unwrap();
	let mut narrow =
		aidash_server::store::Store::from_gateway_pool(pool.into(), f.store.deployment.clone())
			.await
			.unwrap();
	narrow.keyless = f.store.keyless.clone();
	let scope_authority = ScratchAuthority::new(narrow.clone(), f.config.scratch_policy.clone());
	let credential = test_root(async |outside| {
		ScratchAuthority::new(f.store.clone(), f.config.scratch_policy.clone())
			.credential(outside, "acme", space, run.id)
			.await
	})
	.await
	.unwrap();
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let proxy = reqwest::Proxy::http(format!("http://{}", listener.local_addr().unwrap()))
		.unwrap()
		.basic_auth("aidash", &credential);
	let client = reqwest::Client::builder().proxy(proxy).build().unwrap();
	let upstreams = aidash_integrations::egress::TestUpstreams {
		roots: vec![ca],
		..Default::default()
	};
	let (settings, attacher) = secret_attachment::listen(&url, f.clone(), &upstreams).await;
	let (stop, receiver) = tokio::sync::watch::channel(false);
	let gateway = tokio::spawn(aidash_integrations::egress::serve_with_test_upstreams(
		listener,
		Arc::new(DurableScopes::new(narrow, Arc::new(scope_authority))),
		settings,
		receiver,
		upstreams,
	));
	let scope = aidash_application::tenancy::TenancyScope::tenant("acme").unwrap();
	let context = ToolContext {
		home: Home::new(f.clone(), run.clone()),
		store: f.store.clone(),
		run,
		scope,
	};
	let service = client
		.get("http://services.aidash.internal/fixture/service")
		.send()
		.await
		.unwrap();
	assert_eq!(service.status(), 200, "{}", service.text().await.unwrap());
	let tool_result =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				tool.invoke(outside, &context, json!({}), "oauth-test")
					.await
			},
		))
		.await;
	assert_eq!(
		tool_result.unwrap(),
		aidash_domain::agent_result::outside_body(json!({"ok":true}))
	);
	connection.invalidate(&owner, &resource).await.unwrap();
	let refused = client
		.get("http://services.aidash.internal/fixture/service")
		.send()
		.await
		.unwrap();
	assert_eq!(refused.status(), reqwest::StatusCode::FAILED_DEPENDENCY);
	let failure: serde_json::Value = refused.json().await.unwrap();
	let hint = aidash_domain::oauth_connections::reconnect(&resource);
	assert_eq!(
		failure,
		json!({"error":"connection_required","resource":resource,"hint":hint})
	);
	let tool_error =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				tool.invoke(outside, &context, json!({}), "oauth-reconnect")
					.await
			},
		))
		.await
		.unwrap_err();
	// The model reads a statement of Aidash, and the resource is quoted beside it (#2199).
	let shown = format!("{tool_error:?}");
	assert!(shown.contains("OauthConnectionUnusable"), "{shown}");
	assert!(shown.contains(&resource), "{shown}");
	stop.send(true).unwrap();
	gateway.await.unwrap().unwrap();
	attacher.abort();
	tls.abort();
	mock.verify();
	drop(context);
	common::cleanup(f, &url, &schema).await;
}
