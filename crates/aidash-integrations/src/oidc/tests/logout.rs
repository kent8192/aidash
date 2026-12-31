//! Back-channel logout tokens arrive from outside, so nothing in them is trusted before the
//! provider's key verifies them.
use super::*;
use axum::{http::StatusCode, response::IntoResponse};
use rstest::rstest;
use std::sync::{
	Arc,
	atomic::{AtomicUsize, Ordering},
};

const KEYS: &str = include_str!("../../jwks/signing-test-only.jwks.json");

/// A provider of its own for each test, because the caches of this module outlive a test.
struct Provider {
	issuer: String,
	key_requests: Arc<AtomicUsize>,
}

impl Provider {
	/// Discovery reads the key set first. `later` answers the second request, and every other
	/// one gets the real keys.
	async fn start(later: Option<(StatusCode, &'static str)>) -> Self {
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let issuer = format!("http://{}", listener.local_addr().unwrap());
		let metadata = json!({
			"issuer": issuer,
			"authorization_endpoint": format!("{issuer}/authorize"),
			"token_endpoint": format!("{issuer}/token"),
			"jwks_uri": format!("{issuer}/keys"),
			"response_types_supported": ["code"],
			"subject_types_supported": ["public"],
			"id_token_signing_alg_values_supported": ["RS256"]
		});
		let key_requests = Arc::new(AtomicUsize::new(0));
		let requests = key_requests.clone();
		let app = Router::new()
			.route(
				"/.well-known/openid-configuration",
				get(move || async move { Json(metadata) }),
			)
			.route(
				"/keys",
				get(move || async move {
					let earlier = requests.fetch_add(1, Ordering::SeqCst);
					let (status, body) = later
						.filter(|_| earlier == 1)
						.unwrap_or((StatusCode::OK, KEYS));
					(status, [("content-type", "application/json")], body).into_response()
				}),
			);
		tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
		Self {
			issuer,
			key_requests,
		}
	}

	fn claims(&self) -> Value {
		let now = Utc::now().timestamp();
		json!({
			"iss": self.issuer, "aud": "client", "iat": now, "exp": now + 60,
			"sid": "provider-session"
		})
	}

	async fn verify(&self, token: &str) -> Result<Value> {
		verified_logout(&reqwest::Client::new(), &self.issuer, "client", token).await
	}

	fn key_requests(&self) -> usize {
		self.key_requests.load(Ordering::SeqCst)
	}
}

fn signed(kid: Option<&str>, claims: &Value) -> String {
	let mut header = Header::new(Algorithm::RS256);
	header.kid = kid.map(str::to_owned);
	let key =
		EncodingKey::from_rsa_pem(include_bytes!("../../jwks/signing-test-only.pem")).unwrap();
	encode(&header, claims, &key).unwrap()
}

fn refusal(answer: Result<Value>) -> String {
	match answer {
		Err(Error::Invalid(message)) => message,
		other => panic!("the token was not refused as invalid: {other:?}"),
	}
}

#[tokio::test]
async fn a_providers_keys_are_read_once_and_an_unknown_key_cannot_make_it_read_again() {
	let provider = Provider::start(None).await;
	let token = signed(Some("fixture"), &provider.claims());
	assert_eq!(
		provider.verify(&token).await.unwrap()["sid"],
		"provider-session"
	);
	let read = provider.key_requests();

	assert_eq!(
		refusal(
			provider
				.verify(&signed(Some("other"), &provider.claims()))
				.await
		),
		"unknown logout signing key"
	);
	provider.verify(&token).await.unwrap();
	assert_eq!(provider.key_requests(), read);
}

#[tokio::test]
async fn a_key_that_the_provider_does_not_publish_verifies_nothing() {
	let provider = Provider::start(None).await;
	let token = signed(Some("other"), &provider.claims());
	assert_eq!(
		refusal(provider.verify(&token).await),
		"invalid logout signing key"
	);
}

fn shared_secret_token() -> String {
	let key = EncodingKey::from_secret(b"secret");
	encode(&Header::new(Algorithm::HS256), &json!({}), &key).unwrap()
}

/// What the envelope already shows as wrong costs the provider no request.
#[rstest]
#[case::overlong("a".repeat(16_385), "invalid logout token")]
#[case::no_jwt("not-a-token".into(), "invalid logout token")]
#[case::shared_secret(shared_secret_token(), "unsupported logout signing algorithm")]
#[case::unnamed_key(signed(None, &json!({})), "logout token is missing a key ID")]
#[case::empty_key_name(signed(Some(""), &json!({})), "invalid logout key ID")]
#[case::overlong_key_name(signed(Some(&"k".repeat(257)), &json!({})), "invalid logout key ID")]
#[tokio::test]
async fn a_malformed_envelope_is_refused_without_asking_the_provider(
	#[case] token: String,
	#[case] message: &str,
) {
	let provider = Provider::start(None).await;
	assert_eq!(refusal(provider.verify(&token).await), message);
	assert_eq!(provider.key_requests(), 0);
}

#[rstest]
#[case::another_client("aud", json!("other"))]
#[case::another_issuer("iss", json!("https://other.example"))]
#[case::expired("exp", json!(Utc::now().timestamp() - 120))]
#[case::no_expiry("exp", Value::Null)]
#[tokio::test]
async fn a_signed_token_for_something_else_logs_nobody_out(
	#[case] field: &str,
	#[case] value: Value,
) {
	let provider = Provider::start(None).await;
	let mut claims = provider.claims();
	if value.is_null() {
		claims.as_object_mut().unwrap().remove(field);
	} else {
		claims[field] = value;
	}
	assert_eq!(
		refusal(provider.verify(&signed(Some("fixture"), &claims)).await),
		"invalid logout token"
	);
}

/// An outage is the provider's failure, not a bad token, and it is not remembered.
#[rstest]
#[case::failure(StatusCode::SERVICE_UNAVAILABLE, "")]
#[case::no_key_set(StatusCode::OK, "<html>maintenance</html>")]
#[tokio::test]
async fn an_unreadable_key_set_is_an_outage_that_the_next_logout_gets_over(
	#[case] status: StatusCode,
	#[case] body: &'static str,
) {
	let provider = Provider::start(Some((status, body))).await;
	let token = signed(Some("fixture"), &provider.claims());
	let failure = provider.verify(&token).await.unwrap_err();
	assert!(matches!(failure, Error::Upstream(_)), "{failure:?}");
	assert_eq!(failure.to_string(), "OIDC key set unavailable");
	provider.verify(&token).await.unwrap();
}

#[tokio::test]
async fn an_unreachable_key_set_is_an_outage() {
	let provider = Provider::start(None).await;
	let token = signed(Some("fixture"), &provider.claims());
	let unreachable = reqwest::Client::builder()
		.proxy(reqwest::Proxy::all("http://127.0.0.1:1").unwrap())
		.build()
		.unwrap();
	let failure = verified_logout(&unreachable, &provider.issuer, "client", &token)
		.await
		.unwrap_err();
	assert!(matches!(failure, Error::Upstream(_)), "{failure:?}");
	assert_eq!(failure.to_string(), "OIDC key set unavailable");
}

#[tokio::test]
async fn an_issuer_without_discovery_verifies_nothing() {
	let failure = provider_metadata("http://127.0.0.1:1").await.unwrap_err();
	assert!(matches!(failure, Error::Upstream(_)), "{failure:?}");
	assert_eq!(failure.to_string(), "OIDC discovery unavailable");
	assert!(matches!(
		provider_metadata("no url").await,
		Err(Error::Invalid(message)) if message == "invalid OIDC issuer"
	));
}
