// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

use super::*;
use axum::{
	Router,
	extract::{Query, State},
	http::{HeaderMap, StatusCode},
	response::{IntoResponse, Response},
	routing::get,
};
use jsonwebtoken::{DecodingKey, EncodingKey, Header, encode};
use rstest::rstest;
use secrecy::ExposeSecret;
use serde_json::{Value, json};
use std::{
	collections::BTreeMap,
	sync::atomic::{AtomicUsize, Ordering},
};

const SERVER: &str = "https://test.aidash.example";
const ACCOUNT: &str = "aidash-test-broker@fixture.iam.gserviceaccount.com";
const OTHER_ROLE: &str = "aidash-test-tsec@fixture.iam.gserviceaccount.com";

struct Keys;
#[async_trait]
impl SigningKeys for Keys {
	async fn key(&self, kid: &str) -> Result<DecodingKey> {
		match kid {
			"fixture" => Ok(DecodingKey::from_rsa_pem(include_bytes!(
				"../../gcip/signing-test-only-public.pem"
			))
			.unwrap()),
			_ => Err(Error::Unauthorized),
		}
	}
}

fn claims() -> Value {
	let now = Utc::now().timestamp();
	json!({
		"iss": ISSUER, "aud": format!("{SERVER}{RUN_ACTIVE}"), "sub": "1034567890", "azp": "1034567890",
		"iat": now, "exp": now + 3600, "email": ACCOUNT, "email_verified": true
	})
}

fn signed(kid: Option<&str>, claims: &Value) -> String {
	let mut header = Header::new(Algorithm::RS256);
	header.kid = kid.map(Into::into);
	let key =
		EncodingKey::from_rsa_pem(include_bytes!("../../gcip/signing-test-only.pem")).unwrap();
	encode(&header, claims, &key).unwrap()
}

fn callers() -> BrokerCallers {
	let accounts = [ACCOUNT, OTHER_ROLE].map(String::from);
	BrokerCallers::new(SERVER, accounts, Arc::new(Keys)).unwrap()
}

#[tokio::test]
async fn both_brokers_of_the_environment_may_ask() {
	for account in [ACCOUNT, OTHER_ROLE] {
		let mut claims = claims();
		claims["email"] = json!(account);
		callers()
			.verify(&signed(Some("fixture"), &claims))
			.await
			.unwrap();
	}
}

#[rstest]
#[case::issuer("iss", json!("https://issuer.example.test"))]
#[case::another_environment("aud", json!("https://other.aidash.example/internal/broker/run-active"))]
#[case::the_bare_address("aud", json!(SERVER))]
#[case::expired("exp", json!(1))]
#[case::without_expiry("exp", Value::Null)]
#[case::from_the_future("iat", json!(9_000_000_000_i64))]
#[case::another_environments_broker("email", json!("aidash-develop-broker@fixture.iam.gserviceaccount.com"))]
#[case::without_account("email", Value::Null)]
#[case::unverified_account("email_verified", json!(false))]
#[case::no_word_about_the_account("email_verified", Value::Null)]
#[tokio::test]
async fn a_signed_token_of_anybody_else_is_refused(#[case] field: &str, #[case] value: Value) {
	let mut claims = claims();
	claims[field] = value;
	if claims[field].is_null() {
		claims.as_object_mut().unwrap().remove(field);
	}
	assert!(matches!(
		callers().verify(&signed(Some("fixture"), &claims)).await,
		Err(Error::Unauthorized)
	));
}

#[tokio::test]
async fn only_googles_rsa_signature_counts() {
	let valid = signed(Some("fixture"), &claims());
	let (unsigned, _) = valid.rsplit_once('.').unwrap();
	let mut shared = Header::new(Algorithm::HS256);
	shared.kid = Some("fixture".into());
	let public = include_bytes!("../../gcip/signing-test-only-public.pem");
	let shared = encode(&shared, &claims(), &EncodingKey::from_secret(public)).unwrap();
	for token in [
		signed(None, &claims()),
		signed(Some("unknown"), &claims()),
		format!("{unsigned}."),
		format!("{unsigned}.{}", URL_SAFE_NO_PAD.encode("forged")),
		shared,
		"fixture".into(),
		String::new(),
		"x".repeat(TOKEN_LIMIT + 1),
	] {
		assert!(matches!(
			callers().verify(&token).await,
			Err(Error::Unauthorized)
		));
	}
}

#[rstest]
#[case::clear_text("http://test.aidash.example", ACCOUNT)]
#[case::no_host("https://", ACCOUNT)]
#[case::path("https://test.aidash.example/app", ACCOUNT)]
#[case::person(SERVER, "person@example.test")]
#[case::no_account(SERVER, "")]
fn a_server_without_a_public_address_or_known_brokers_does_not_start(
	#[case] server: &str,
	#[case] account: &str,
) {
	assert!(BrokerCallers::new(server, [account.to_owned()], Arc::new(Keys)).is_err());
	assert!(BrokerCallers::new(server, [], Arc::new(Keys)).is_err());
}

struct Metadata {
	lifetime: i64,
	flavor: &'static str,
	calls: AtomicUsize,
}

async fn metadata(lifetime: i64, flavor: &'static str) -> (Arc<Metadata>, MetadataIdentitySource) {
	async fn identity(
		State(metadata): State<Arc<Metadata>>,
		Query(query): Query<BTreeMap<String, String>>,
		headers: HeaderMap,
	) -> Response {
		metadata.calls.fetch_add(1, Ordering::SeqCst);
		if headers["Metadata-Flavor"] != "Google" || query["format"] != "full" {
			return StatusCode::FORBIDDEN.into_response();
		}
		let mut claims = claims();
		claims["aud"] = json!(query["audience"]);
		claims["exp"] = json!(Utc::now().timestamp() + metadata.lifetime);
		let token = signed(Some("fixture"), &claims);
		([("Metadata-Flavor", metadata.flavor)], token).into_response()
	}
	let state = Arc::new(Metadata {
		lifetime,
		flavor,
		calls: AtomicUsize::new(0),
	});
	let router = Router::new()
		.route(
			"/computeMetadata/v1/instance/service-accounts/default/identity",
			get(identity),
		)
		.with_state(state.clone());
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let base = format!("http://{}", listener.local_addr().unwrap());
	tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
	let source = MetadataIdentitySource::at(&base, &format!("{SERVER}{RUN_ACTIVE}")).unwrap();
	(state, source)
}

/// What the broker gets from Google is what the server accepts.
#[tokio::test]
async fn the_token_of_the_metadata_server_opens_the_server_and_is_kept() {
	let (metadata, source) = metadata(3600, "Google").await;
	for _ in 0..2 {
		let token = source.token().await.unwrap();
		callers().verify(token.expose_secret()).await.unwrap();
	}
	assert_eq!(metadata.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_token_that_ends_soon_is_used_once_and_an_ended_one_never() {
	let (soon, source) = metadata(MARGIN - 10, "Google").await;
	source.token().await.unwrap();
	source.token().await.unwrap();
	assert_eq!(soon.calls.load(Ordering::SeqCst), 2);
	let (_, ended) = metadata(-1, "Google").await;
	assert!(ended.token().await.is_err());
	let (_, impostor) = metadata(3600, "Other").await;
	assert!(impostor.token().await.is_err());
}
