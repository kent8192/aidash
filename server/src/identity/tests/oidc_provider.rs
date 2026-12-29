//! An msw OpenID Provider: discovery, JWKS and a token endpoint that signs
//! ID tokens with the repository's test-only RSA key (Issue #1127). It
//! replaces the Python `scripts/oidc_fixture.py` for Rust tests.
//!
//! Each provider listens on its own port, so its issuer is unique and never
//! meets another test's entry in the process-wide discovery and JWKS caches.
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use openidconnect::core::{CoreJsonWebKeySet, CoreRsaPrivateSigningKey};
use openidconnect::{JsonWebKeyId, PrivateSigningKey as _};
use reinhardt_test::msw::{MockResponse, MockServiceWorker, RecordedRequest, rest};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::sync::{Arc, Mutex};

pub const CLIENT_ID: &str = "aidash-fixture";
pub const CLIENT_SECRET: &str = "fixture-secret";
pub const KID: &str = "fixture-key";
const PEM: &str = include_str!(concat!(
	env!("CARGO_MANIFEST_DIR"),
	"/../tests/fixtures/oidc/signing-test-only.pem"
));

/// What the token endpoint answers next.
#[derive(Clone)]
pub enum Answer {
	/// A signed ID token with these claims, completed with `iss`, `aud`,
	/// `iat`, `exp` and the login's `nonce` unless the claims name them.
	Token(Value),
	/// A token whose payload was changed after signing.
	Forged(Value),
	/// An OAuth error response.
	Refuse,
}

pub struct Provider {
	pub worker: MockServiceWorker,
	answer: Arc<Mutex<(Answer, String)>>,
}

impl Provider {
	pub async fn start() -> Self {
		let worker = MockServiceWorker::new();
		worker.start().await;
		let issuer = worker.url();
		let metadata = json!({
			"issuer": issuer,
			"authorization_endpoint": format!("{issuer}/authorize"),
			"token_endpoint": format!("{issuer}/token"),
			"jwks_uri": format!("{issuer}/jwks"),
			"response_types_supported": ["code"],
			"subject_types_supported": ["public"],
			"id_token_signing_alg_values_supported": ["RS256"],
		});
		worker.handle(
			rest::get("/.well-known/openid-configuration").respond(MockResponse::json(metadata)),
		);
		let signing =
			CoreRsaPrivateSigningKey::from_pem(PEM, Some(JsonWebKeyId::new(KID.into()))).unwrap();
		let keys =
			serde_json::to_value(CoreJsonWebKeySet::new(vec![signing.as_verification_key()]))
				.unwrap();
		worker.handle(rest::get("/jwks").respond(MockResponse::json(keys)));
		let answer = Arc::new(Mutex::new((Answer::Refuse, String::new())));
		let state = answer.clone();
		let token_issuer = issuer.clone();
		worker.handle(rest::post("/token").respond_with(move |_request| {
			let (answer, nonce) = state.lock().unwrap().clone();
			let complete = |claims: Value| {
				let now = chrono::Utc::now().timestamp();
				let mut full = json!({
					"iss": token_issuer, "aud": CLIENT_ID, "iat": now, "exp": now + 600,
					"nonce": nonce,
				});
				for (key, value) in claims.as_object().unwrap() {
					full[key] = value.clone();
				}
				full
			};
			let id_token = match answer {
				Answer::Refuse => {
					return MockResponse::json(json!({"error": "invalid_grant"})).with_status(400);
				}
				Answer::Token(claims) => sign(&complete(claims)),
				Answer::Forged(claims) => {
					let signed = sign(&complete(json!({"sub": "someone-else"})));
					let mut parts: Vec<String> = signed.split('.').map(str::to_owned).collect();
					parts[1] = URL_SAFE_NO_PAD.encode(complete(claims).to_string());
					parts.join(".")
				}
			};
			MockResponse::json(json!({
				"access_token": "fixture-access-token",
				"token_type": "Bearer",
				"expires_in": 600,
				"id_token": id_token,
			}))
		}));
		Self { worker, answer }
	}

	pub fn issuer(&self) -> String {
		self.worker.url()
	}

	/// Set the next token answer for the login whose authorization request
	/// carried `nonce`.
	pub fn answer(&self, answer: Answer, nonce: &str) {
		*self.answer.lock().unwrap() = (answer, nonce.to_owned());
	}

	pub fn token_requests(&self) -> Vec<RecordedRequest> {
		self.worker.calls_to("/token").all()
	}
}

pub fn sign(claims: &Value) -> String {
	let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::RS256);
	header.kid = Some(KID.into());
	jsonwebtoken::encode(
		&header,
		claims,
		&jsonwebtoken::EncodingKey::from_rsa_pem(PEM.as_bytes()).unwrap(),
	)
	.unwrap()
}

/// The PKCE S256 challenge of `verifier`.
pub fn challenge(verifier: &str) -> String {
	URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

/// The query parameters of the authorization request the dashboard sent the
/// browser to.
pub fn authorization(location: &str) -> std::collections::HashMap<String, String> {
	reqwest::Url::parse(location)
		.unwrap()
		.query_pairs()
		.into_owned()
		.collect()
}

/// The decoded `application/x-www-form-urlencoded` body of `request`.
pub fn form(request: &RecordedRequest) -> std::collections::HashMap<String, String> {
	reqwest::Url::parse(&format!(
		"http://form.invalid/?{}",
		request.body.as_deref().unwrap_or_default()
	))
	.unwrap()
	.query_pairs()
	.into_owned()
	.collect()
}
