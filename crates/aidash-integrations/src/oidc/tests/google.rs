//! Google signs in through its own exchange, because it may name itself without a scheme.
use super::*;
use aidash_domain::identity::dashboard::SignIn;
use axum::{extract::State, http::StatusCode, response::IntoResponse};
use openidconnect::core::CoreJsonWebKeySet;
use rstest::rstest;
use std::sync::Arc;

const GOOGLE: &str = "https://accounts.google.com";

fn settings() -> Settings {
	Settings {
		issuer: GOOGLE.into(),
		client_id: "client".into(),
		client_secret: "secret".into(),
	}
}

fn login() -> PendingLogin<'static> {
	PendingLogin {
		callback_uri: CALLBACK,
		pkce_verifier: "the-verifier",
		nonce: "login-nonce",
	}
}

/// What Google's discovery document says, with a token endpoint of this test.
fn metadata(token_endpoint: Option<String>) -> CoreProviderMetadata {
	let keys: CoreJsonWebKeySet =
		serde_json::from_str(include_str!("../../jwks/signing-test-only.jwks.json")).unwrap();
	let mut document = json!({
		"issuer": GOOGLE,
		"authorization_endpoint": "https://accounts.google.com/o/oauth2/v2/auth",
		"jwks_uri": "https://www.googleapis.com/oauth2/v3/certs",
		"response_types_supported": ["code"],
		"subject_types_supported": ["public"],
		"id_token_signing_alg_values_supported": ["RS256"]
	});
	if let Some(endpoint) = token_endpoint {
		document["token_endpoint"] = json!(endpoint);
	}
	serde_json::from_value::<CoreProviderMetadata>(document)
		.unwrap()
		.set_jwks(keys)
}

fn claims() -> Value {
	let now = Utc::now().timestamp();
	json!({
		"iss": GOOGLE, "aud": "client", "sub": "google-user", "sid": "google-session",
		"iat": now, "auth_time": now - 3, "exp": now + 600, "nonce": "login-nonce",
		"email": "person@example.org", "email_verified": true, "name": "A Person"
	})
}

fn signed(kid: Option<&str>, claims: &Value) -> String {
	let mut header = Header::new(Algorithm::RS256);
	header.kid = kid.map(str::to_owned);
	let key =
		EncodingKey::from_rsa_pem(include_bytes!("../../jwks/signing-test-only.pem")).unwrap();
	encode(&header, claims, &key).unwrap()
}

type Forms = Arc<std::sync::Mutex<Vec<HashMap<String, String>>>>;

/// A token endpoint that gives every caller `status` and `body`.
async fn token_endpoint(status: StatusCode, body: String) -> (String, Forms) {
	let forms = Forms::default();
	let app = Router::new()
		.route(
			"/token",
			post(
				move |State(forms): State<Forms>, Form(form): Form<HashMap<String, String>>| async move {
					forms.lock().unwrap().push(form);
					(status, body).into_response()
				},
			),
		)
		.with_state(forms.clone());
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let url = format!("http://{}/token", listener.local_addr().unwrap());
	tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
	(url, forms)
}

async fn exchange(id_token: &str) -> Result<(SignIn, Option<String>)> {
	let body = json!({ "id_token": id_token }).to_string();
	let (url, _) = token_endpoint(StatusCode::OK, body).await;
	exchange_identity(&settings(), metadata(Some(url)), &login(), "code".into()).await
}

#[rstest]
#[case::full_url(GOOGLE)]
#[case::bare_host("accounts.google.com")]
#[tokio::test]
async fn both_names_of_google_sign_the_same_person_in(#[case] issuer: &str) {
	let mut claims = claims();
	claims["iss"] = json!(issuer);
	let body = json!({ "id_token": signed(Some("fixture"), &claims) }).to_string();
	let (url, forms) = token_endpoint(StatusCode::OK, body).await;

	let (person, session) = exchange_identity(
		&settings(),
		metadata(Some(url)),
		&login(),
		"one-time".into(),
	)
	.await
	.unwrap();

	assert_eq!(person.issuer, GOOGLE);
	assert_eq!(person.subject, "google-user");
	assert_eq!(
		Some(person.auth_time.timestamp()),
		claims["auth_time"].as_i64()
	);
	assert_eq!(person.verified_email.as_deref(), Some("person@example.org"));
	assert_eq!(person.display_name.as_deref(), Some("A Person"));
	assert_eq!(session.as_deref(), Some("google-session"));
	let sent = [
		("grant_type", "authorization_code"),
		("code", "one-time"),
		("client_id", "client"),
		("client_secret", "secret"),
		("redirect_uri", CALLBACK),
		("code_verifier", "the-verifier"),
	]
	.map(|(name, value)| (name.to_owned(), value.to_owned()));
	assert_eq!(*forms.lock().unwrap(), [HashMap::from(sent)]);
}

/// Only what Google vouches for reaches the account, within the size the account keeps.
#[rstest]
#[case::unverified_email(json!({"email_verified": false}), None, Some("A Person"))]
#[case::unstated_verification(json!({"email_verified": null}), None, Some("A Person"))]
#[case::empty_values(json!({"email": "", "name": ""}), None, None)]
#[case::overlong_values(json!({"email": "e".repeat(321), "name": "n".repeat(513)}), None, None)]
#[tokio::test]
async fn doubtful_display_attributes_are_left_out(
	#[case] changes: Value,
	#[case] email: Option<&str>,
	#[case] name: Option<&str>,
) {
	let mut claims = claims();
	for (field, value) in changes.as_object().unwrap() {
		if value.is_null() {
			claims.as_object_mut().unwrap().remove(field);
		} else {
			claims[field] = value.clone();
		}
	}
	let (person, _) = exchange(&signed(Some("fixture"), &claims)).await.unwrap();
	assert_eq!(person.verified_email.as_deref(), email);
	assert_eq!(person.display_name.as_deref(), name);
}

#[tokio::test]
async fn a_token_without_an_authentication_time_counts_from_its_issue() {
	let mut claims = claims();
	claims.as_object_mut().unwrap().remove("auth_time");
	claims.as_object_mut().unwrap().remove("sid");
	let (person, session) = exchange(&signed(Some("fixture"), &claims)).await.unwrap();
	assert_eq!(Some(person.auth_time.timestamp()), claims["iat"].as_i64());
	assert_eq!(session, None);
}

#[rstest]
#[case::another_login("nonce", json!("other"))]
#[case::another_client("aud", json!("other"))]
#[case::another_issuer("iss", json!("https://accounts.google.com.example"))]
#[case::just_expired("exp", json!(Utc::now().timestamp() - 5))]
#[case::no_subject("sub", Value::Null)]
#[case::impossible_time("auth_time", json!(i64::MAX))]
#[tokio::test]
async fn a_signed_token_for_something_else_is_refused(#[case] field: &str, #[case] value: Value) {
	let mut claims = claims();
	claims[field] = value;
	let answer = exchange(&signed(Some("fixture"), &claims)).await;
	assert!(matches!(answer, Err(Error::Unauthorized)));
}

#[rstest]
#[case::unknown_key(signed(Some("other"), &claims()))]
#[case::unnamed_key(signed(None, &claims()))]
#[case::no_jwt("not-a-token".into())]
#[tokio::test]
async fn a_token_that_no_google_key_signed_is_refused(#[case] id_token: String) {
	assert!(matches!(
		exchange(&id_token).await,
		Err(Error::Unauthorized)
	));
}

#[rstest]
#[case::failure(StatusCode::BAD_REQUEST, r#"{"error":"invalid_grant"}"#)]
#[case::no_id_token(StatusCode::OK, r#"{"access_token":"unused"}"#)]
#[tokio::test]
async fn an_answer_without_an_id_token_signs_nobody_in(
	#[case] status: StatusCode,
	#[case] body: &str,
) {
	let (url, _) = token_endpoint(status, body.into()).await;
	let answer = exchange_identity(&settings(), metadata(Some(url)), &login(), "code".into()).await;
	assert!(matches!(answer, Err(Error::Unauthorized)));
}

#[tokio::test]
async fn an_unreachable_or_missing_token_endpoint_signs_nobody_in() {
	for endpoint in [None, Some("http://127.0.0.1:1/token".to_owned())] {
		let answer =
			exchange_identity(&settings(), metadata(endpoint), &login(), "code".into()).await;
		assert!(matches!(answer, Err(Error::Unauthorized)));
	}
}

/// Discovery of another issuer must not decide who signs in to this one.
#[tokio::test]
async fn metadata_of_another_issuer_is_refused_before_the_code_is_sent() {
	let (url, forms) = token_endpoint(StatusCode::OK, String::new()).await;
	let config = Settings {
		issuer: "https://login.example".into(),
		..settings()
	};
	let answer = exchange_identity(&config, metadata(Some(url)), &login(), "code".into()).await;
	assert!(matches!(answer, Err(Error::Unauthorized)));
	assert!(forms.lock().unwrap().is_empty());
}
