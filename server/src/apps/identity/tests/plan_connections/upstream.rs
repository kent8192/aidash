use super::*;
use aidash_integrations::chatgpt::{ChatgptAuthorization, ISSUER};
use openidconnect::{
	JsonWebKeyId, PrivateSigningKey,
	core::{CoreJsonWebKeySet, CoreRsaPrivateSigningKey},
};
use reinhardt_test::msw::{MockResponse, MockServiceWorker, rest};
use std::sync::atomic::{AtomicUsize, Ordering};

fn form(body: &str) -> BTreeMap<String, String> {
	reqwest::Url::parse(&format!("http://localhost/?{body}"))
		.unwrap()
		.query_pairs()
		.into_owned()
		.collect()
}

#[rstest::rstest]
#[tokio::test]
async fn chatgpt_plan_models_refresh_once_and_disconnect_revokes_the_rotated_grant(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let upstream = MockServiceWorker::new();
	upstream.start().await;
	let base = upstream.url();
	upstream.handle(
		rest::get("/discovery")
			.once()
			.respond(MockResponse::json(json!({
				"issuer": ISSUER,
				"token_endpoint": format!("{base}/token"),
				"jwks_uri": format!("{base}/keys"),
				"revocation_endpoint": format!("{base}/revoke")
			}))),
	);
	let pem = include_str!("../../../execution/tests/fixtures/oidc/signing-test-only.pem");
	let signing =
		CoreRsaPrivateSigningKey::from_pem(pem, Some(JsonWebKeyId::new("plan".into()))).unwrap();
	upstream.handle(rest::get("/keys").once().respond(MockResponse::json(json!(
		CoreJsonWebKeySet::new(vec![signing.as_verification_key()])
	))));

	let parts = Parts {
		authorization: Some(Arc::new(ChatgptAuthorization::at(
			reqwest::Client::new(),
			format!("{base}/discovery"),
			base,
		))),
		..Parts::default()
	};
	let owner = plan_runtime(parts.clone(), runtime).await;
	let (f, url, schema) = owner.parts();
	let fixture = Fixture {
		app: common::application(f.clone()).await,
		f,
		openai: parts.openai,
		store: parts.store,
		url,
		schema,
	};
	let (status, context) = map(&fixture, "browser-a", "alice").await;
	assert_eq!(status, 200);

	let started = send(
		&fixture,
		"browser-a",
		&context,
		"POST",
		&format!("{PLAN}/authorizations"),
		json!({}),
	)
	.await;
	assert_eq!(started.status(), 200);
	let started = json_body(&started);
	let params: BTreeMap<_, _> =
		reqwest::Url::parse(started["authorization_url"].as_str().unwrap())
			.unwrap()
			.query_pairs()
			.into_owned()
			.collect();
	let client = "oaiapp_wire_fixture";
	let now = chrono::Utc::now().timestamp();
	let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::RS256);
	header.kid = Some("plan".into());
	let id_token = jsonwebtoken::encode(
		&header,
		&json!({"iss":ISSUER,"aud":client,"sub":"upstream-user","nonce":params["nonce"],"exp":now+300}),
		&jsonwebtoken::EncodingKey::from_rsa_pem(pem.as_bytes()).unwrap(),
	)
	.unwrap();
	upstream.handle(
		rest::post("/token")
			.body_contains("grant_type=authorization_code")
			.once()
			.respond(MockResponse::json(json!({
				"access_token":"wire-access-one","refresh_token":"wire-refresh-one",
				"id_token":id_token,"expires_in":3600,"scope":SCOPES
			}))),
	);
	upstream.handle(
		rest::post("/token")
			.body_contains("grant_type=refresh_token")
			.once()
			.respond(MockResponse::json(json!({
				"access_token":"wire-access-two","refresh_token":"wire-refresh-two",
				"expires_in":3600,"scope":SCOPES
			}))),
	);
	upstream.handle(
		rest::get("/models")
			.header("authorization", "Bearer wire-access-one")
			.once()
			.respond(
				MockResponse::json(json!({"error":{"message":"private upstream detail"}}))
					.with_status(401),
			),
	);
	upstream.handle(
		rest::get("/models")
			.header("authorization", "Bearer wire-access-two")
			.once()
			.respond(MockResponse::json(json!({"models":[
				{"slug":"internal-model","visibility":"hidden"},
				{"slug":"gpt-wire","visibility":"list","display_name":" ",
				 "context_window":4096,"max_output_tokens":8192},
				{"slug":"gpt-default","visibility":"list"}
			]}))),
	);
	let revocations = AtomicUsize::new(0);
	upstream.handle(rest::post("/revoke").expect(2).respond_with(move |_| {
		if revocations.fetch_add(1, Ordering::SeqCst) == 0 {
			MockResponse::text("private upstream outage").with_status(503)
		} else {
			MockResponse::text("")
		}
	}));

	let callback = format!(
		"{}?code=wire-code&state={}&client_id={client}",
		params["redirect_uri"], params["state"]
	);
	let connected = complete(&fixture, "browser-a", &context, &callback).await;
	assert_eq!(connected.status(), 200, "{}", connected.text());
	assert_eq!(json_body(&connected)["connection"]["state"], "active");
	for secret in ["wire-access-one", "wire-refresh-one", client, &id_token] {
		assert!(!connected.text().contains(secret));
	}
	let models = send(
		&fixture,
		"browser-a",
		&context,
		"GET",
		&format!("{PLAN}/models"),
		Value::Null,
	)
	.await;
	assert_eq!(models.status(), 200, "{}", models.text());
	// The provider's reported output maximum is kept as is, and a model that
	// reports none is not offered (#1210).
	assert_eq!(
		json_body(&models)["models"],
		json!([
			{"slug":"gpt-wire","display_name":"gpt-wire","context_window":4096,"max_output_tokens":8192,"defaulted":false}
		])
	);
	let token_calls = upstream.calls_to("/token").all();
	assert_eq!(token_calls.len(), 2);
	let exchange = form(token_calls[0].body.as_deref().unwrap());
	assert_eq!(exchange["code"], "wire-code");
	assert_eq!(exchange["client_id"], client);
	assert_eq!(exchange["redirect_uri"], params["redirect_uri"]);
	assert_eq!(exchange["resource"], "https://api.openai.com/v1");
	assert_eq!(
		URL_SAFE_NO_PAD.encode(Sha256::digest(exchange["code_verifier"].as_bytes())),
		params["code_challenge"]
	);
	let refresh = form(token_calls[1].body.as_deref().unwrap());
	assert_eq!(refresh["refresh_token"], "wire-refresh-one");
	assert_eq!(refresh["client_id"], client);

	let current = send(&fixture, "browser-a", &context, "GET", PLAN, Value::Null).await;
	assert_eq!(current.status(), 200);
	let disconnected = send(
		&fixture,
		"browser-a",
		&context,
		"DELETE",
		PLAN,
		json!({"expected_revision":json_body(&current)["connection"]["revision"]}),
	)
	.await;
	assert_eq!(disconnected.status(), 200, "{}", disconnected.text());
	assert_eq!(json_body(&disconnected), json!({"revoked":true}));
	for request in upstream.calls_to("/revoke").all() {
		let revocation = form(request.body.as_deref().unwrap());
		assert_eq!(revocation["token"], "wire-refresh-two");
		assert_eq!(revocation["token_type_hint"], "refresh_token");
		assert_eq!(revocation["client_id"], client);
	}
	assert!(fixture.store.plaintexts().is_empty());
	upstream.verify();
	upstream.stop().await;
	fixture.cleanup().await;
}
