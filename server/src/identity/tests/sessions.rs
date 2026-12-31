//! What a browser cannot do without its own session, and a provider without its own signature.
use super::*;

fn oidc(issuer: String, origin: &str) -> Arc<login::Oidc> {
	Arc::new(login::Oidc {
		provider: aidash_integrations::oidc::Settings {
			issuer,
			client_id: oidc_provider::CLIENT_ID.into(),
			client_secret: oidc_provider::CLIENT_SECRET.into(),
		},
		callback: Url::parse(&format!("{origin}/auth/oidc/callback")).unwrap(),
		lifetime: Duration::hours(1),
		idle: Duration::minutes(30),
	})
}

fn with(headers: &http::HeaderMap, method: &str, path: &str) -> Request {
	Request {
		headers: headers.clone(),
		..request(method, path, json!({}), "")
	}
}

#[tokio::test]
async fn the_sign_in_page_learns_which_provider_there_is() {
	let (_db, mut store, _, _) = crate::testing::workspace().await;
	let provider = Provider::start().await;
	test_root(async |outside| {
		let config = request("GET", "/auth/config", json!({}), "");
		let absent = body(&auth(&store, outside, &config).await.unwrap());
		assert_eq!(
			(&absent["enabled"], &absent["provider"]),
			(&json!(false), &Value::Null)
		);
		let session = request("GET", "/api/session", json!({}), "");
		assert!(matches!(
			auth(&store, outside, &session).await,
			Err(Error::Unavailable(_))
		));
		store.identity.login = Some(oidc("https://accounts.google.com".into(), ORIGIN));
		let google = body(&auth(&store, outside, &config).await.unwrap());
		assert_eq!(google["provider"], "google");
		let unknown = request("GET", "/auth/no-such-page", json!({}), "");
		assert!(matches!(
			auth(&store, outside, &unknown).await,
			Err(Error::NotFound(_))
		));

		// Only somebody who runs Aidash on their own computer has no HTTPS.
		for (origin, secure) in [(ORIGIN, true), ("http://127.0.0.1:18080", false)] {
			store.identity.login = Some(oidc(provider.issuer(), origin));
			let mut start = request("POST", "/auth/oidc/start", json!({"return_to": "/"}), "");
			let own = HeaderValue::from_str(origin).unwrap();
			start.headers.insert("origin", own);
			let started = auth(&store, outside, &start).await.unwrap();
			let set = started.headers["set-cookie"].to_str().unwrap();
			assert!(set.starts_with("aidash-login=") && set.contains("; HttpOnly"));
			assert_eq!(set.contains("; Secure"), secure, "{origin}");

			let foreign = HeaderValue::from_static("https://evil.example.test");
			start.headers.insert("origin", foreign);
			assert!(matches!(
				auth(&store, outside, &start).await,
				Err(Error::Unauthorized)
			));
		}
		store.identity.login = Some(oidc(provider.issuer(), ORIGIN));
		let elsewhere = json!({"return_to": "//evil.example.test"});
		assert!(matches!(
			auth(
				&store,
				outside,
				&request("POST", "/auth/oidc/start", elsewhere, "")
			)
			.await,
			Err(Error::Invalid(_))
		));
	})
	.await;
}

#[tokio::test]
async fn a_session_acts_only_with_its_own_proof_and_while_it_is_used() {
	let (_db, mut store, _, _) = crate::testing::workspace().await;
	let people = People::start().await;
	test_root(async |outside| {
		let (_, headers) = people.sign_in(&mut store, outside, "someone").await;
		let activity = with(&headers, "POST", "/auth/activity");
		assert_eq!(
			auth(&store, outside, &activity).await.unwrap().status,
			StatusCode::NO_CONTENT
		);
		let mut forged = with(&headers, "POST", "/auth/activity");
		let other = HeaderValue::from_static("another-proof");
		forged.headers.insert("x-aidash-csrf", other);
		assert!(matches!(
			auth(&store, outside, &forged).await,
			Err(Error::Unauthorized)
		));
		forged.headers.remove("x-aidash-csrf");
		assert!(matches!(
			auth(&store, outside, &forged).await,
			Err(Error::Unauthorized)
		));

		// A bearer of somebody else does not fall back to the cookie beside it.
		let session = with(&headers, "GET", "/api/session");
		let mut bearer = with(&headers, "GET", "/api/session");
		let foreign = HeaderValue::from_static("Bearer another-service");
		bearer.headers.insert("authorization", foreign);
		assert!(matches!(
			auth(&store, outside, &bearer).await,
			Err(Error::Unauthorized)
		));
		assert!(auth(&store, outside, &session).await.is_ok());

		let mut strict = oidc(people.0.issuer(), ORIGIN);
		Arc::get_mut(&mut strict).unwrap().idle = Duration::zero();
		store.identity.login = Some(strict);
		assert!(matches!(
			auth(&store, outside, &session).await,
			Err(Error::Unauthorized)
		));
		store.identity.login = Some(oidc("https://another.example.test".into(), ORIGIN));
		assert!(
			matches!(
				auth(&store, outside, &session).await,
				Err(Error::Unauthorized)
			),
			"a Deployment with another provider does not know these people"
		);
	})
	.await;
}

#[tokio::test]
async fn a_provider_logout_that_names_nobody_here_ends_no_session() {
	let (_db, mut store, _, _) = crate::testing::workspace().await;
	let people = People::start().await;
	test_root(async |outside| {
		let (_, headers) = people.sign_in(&mut store, outside, "someone").await;
		let now = Utc::now().timestamp();
		let signed = oidc_provider::sign(&json!({
			"iss": people.0.issuer(), "aud": oidc_provider::CLIENT_ID,
			"sub": "nobody", "iat": now, "exp": now + 600, "jti": Uuid::new_v4(),
			"events": {"http://schemas.openid.net/event/backchannel-logout": {}},
		}));
		let logout = |kind: &'static str, form: String| {
			let mut asked = request("POST", "/auth/backchannel-logout", json!({}), "");
			asked
				.headers
				.insert("content-type", HeaderValue::from_static(kind));
			asked.body = form.into();
			asked
		};
		const FORM: &str = "application/x-www-form-urlencoded";
		let one = format!("logout_token={signed}");
		assert!(matches!(
			auth(&store, outside, &logout("application/json", one.clone())).await,
			Err(Error::Invalid(_))
		));
		for form in [String::new(), format!("{one}&{one}")] {
			assert!(matches!(
				auth(&store, outside, &logout(FORM, form)).await,
				Err(Error::Unauthorized)
			));
		}
		// The provider is told that all is done, and nothing about who is known here.
		assert_eq!(
			auth(&store, outside, &logout(FORM, one))
				.await
				.unwrap()
				.status,
			StatusCode::OK
		);
		let session = with(&headers, "GET", "/api/session");
		assert!(auth(&store, outside, &session).await.is_ok());
	})
	.await;
}
