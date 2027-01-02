use super::*;
use aidash_application::{
	provider_authorization::challenge, sign_in::Binding, tenants::token_hash,
};
use axum::{
	Form, Json, Router,
	routing::{get, post},
};
use chrono::{Duration, Utc};
use jsonwebtoken::{EncodingKey, Header, encode};
use serde_json::json;
use uuid::Uuid;

mod google;
mod logout;

const CALLBACK: &str = "https://dashboard.example/auth/oidc/callback";

async fn token(mut claims: Value, form: HashMap<String, String>) -> Json<Value> {
	assert_eq!(form["code_verifier"], "v".repeat(64));
	assert_eq!(form["redirect_uri"], CALLBACK);
	match form["code"].as_str() {
		"other-login" => claims["nonce"] = json!("other"),
		"other-provider" => claims["iss"] = json!("https://other.example"),
		"other-client" => claims["aud"] = json!("other"),
		"expired" => claims["exp"] = json!(1000000000),
		_ => {}
	}
	let mut header = Header::new(Algorithm::RS256);
	header.kid = Some("fixture".into());
	let key = EncodingKey::from_rsa_pem(include_bytes!("../jwks/signing-test-only.pem")).unwrap();
	let mut jwt = encode(&header, &claims, &key).unwrap();
	if form["code"] == "tampered" {
		let index = jwt.rfind('.').unwrap() + 1;
		let changed = if jwt.as_bytes()[index] == b'A' {
			"B"
		} else {
			"A"
		};
		jwt.replace_range(index..index + 1, changed);
	}
	Json(json!({"access_token":"unused","token_type":"Bearer","id_token":jwt}))
}

/// Discovery, S256 exchange and RS256 verification. The application tests
/// separately cover origin, browser cookie and replay.
#[tokio::test]
async fn only_the_issuers_signature_for_this_login_yields_a_session_identity() {
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let issuer = format!("http://{}", listener.local_addr().unwrap());
	let metadata = json!({
		"issuer": issuer,
		"authorization_endpoint": format!("{issuer}/authorize"),
		"token_endpoint": format!("{issuer}/token"),
		"jwks_uri": format!("{issuer}/keys"),
		"response_types_supported":["code"],
		"subject_types_supported":["public"],
		"id_token_signing_alg_values_supported":["RS256"]
	});
	let settings = Settings {
		issuer: issuer.clone(),
		client_id: "client".into(),
		client_secret: "secret".into(),
	};
	let now = Utc::now();
	let at = now.timestamp();
	let signed = json!({
		"iss": issuer, "sub":"user", "sid":"provider-session", "aud":"client",
		"iat":at, "auth_time": at-3, "exp":at+600, "nonce":"login-nonce",
		"email":"unverified@example.org", "email_verified":false
	});
	let app = Router::new()
		.route(
			"/.well-known/openid-configuration",
			get(move || async move { Json(metadata) }),
		)
		.route(
			"/keys",
			get(|| async {
				Json(
					serde_json::from_str::<Value>(include_str!(
						"../jwks/signing-test-only.jwks.json"
					))
					.unwrap(),
				)
			}),
		)
		.route(
			"/token",
			post(move |Form(form): Form<HashMap<String, String>>| token(signed.clone(), form)),
		);
	let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
	let verifier = SecretString::from("v".repeat(64));
	let start = Started {
		state: SecretString::from("login-state"),
		browser: SecretString::from("browser-only"),
		nonce: SecretString::from("login-nonce"),
		pkce_challenge: challenge(&verifier),
	};
	let pending = Pending {
		id: Uuid::now_v7(),
		binding: Binding {
			state_hash: token_hash(&start.state),
			browser_hash: token_hash(&start.browser),
		},
		issuer,
		nonce: start.nonce.clone(),
		pkce_verifier: verifier,
		callback_uri: CALLBACK.parse().unwrap(),
		return_to: "/".into(),
		created_at: now,
		expires_at: now + Duration::minutes(10),
	};
	let url = settings
		.authorization_url(&pending.callback_uri, &start)
		.await
		.unwrap();
	let params: HashMap<_, _> = url.query_pairs().collect();
	assert_eq!(params["nonce"], "login-nonce");
	assert_eq!(params["state"], "login-state");
	assert_eq!(params["max_age"], "0");
	assert_eq!(params["code_challenge_method"], "S256");
	assert_eq!(params["code_challenge"], start.pkce_challenge);
	assert!(!url.as_str().contains("browser-only"));
	assert!(!url.as_str().contains(pending.pkce_verifier.expose_secret()));
	OutsideTx::test_root(async |outside| {
		let identity = settings
			.verify(outside, &pending, &SecretString::from("ok"))
			.await
			.unwrap();
		assert_eq!(identity.sign_in.subject, "user");
		assert_eq!(identity.sign_in.auth_time.timestamp(), at - 3);
		assert!(identity.sign_in.verified_email.is_none());
		assert_eq!(
			identity.provider_session.as_deref(),
			Some("provider-session")
		);
		for code in [
			"other-login",
			"other-provider",
			"other-client",
			"expired",
			"tampered",
		] {
			assert!(
				matches!(
					settings
						.verify(outside, &pending, &SecretString::from(code))
						.await,
					Err(Error::Unauthorized)
				),
				"{code}"
			);
		}
	})
	.await;
	server.abort();
}
