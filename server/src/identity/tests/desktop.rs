use super::*;

fn bearer(value: &Value, method: &str, path: &str) -> Request {
	let mut req = request(method, path, json!({}), "");
	let access = value["access_token"].as_str().unwrap();
	req.headers.insert(
		"authorization",
		HeaderValue::from_str(&format!("Bearer {access}")).unwrap(),
	);
	req
}

async fn grant(store: &Store, outside: &mut OutsideTx, browser: &str, csrf: &str) -> Value {
	let verifier = "v".repeat(64);
	let state = "s".repeat(64);
	let redirect = "http://127.0.0.1:41234/callback";
	let challenge = oidc_provider::challenge(&verifier);
	let start = |uri: &str| {
		request(
			"POST",
			"/auth/desktop/start",
			json!({
				"state":state, "code_challenge":challenge, "redirect_uri":uri,
			}),
			"",
		)
	};
	assert!(
		auth(store, outside, &start("https://example.test/callback"))
			.await
			.is_err()
	);
	let started = body(&auth(store, outside, &start(redirect)).await.unwrap());
	let authorize = Url::parse(started["authorization_url"].as_str().unwrap()).unwrap();
	assert_eq!(authorize.origin().ascii_serialization(), ORIGIN);
	let mut get = request("GET", authorize.path(), json!({}), browser);
	get.query = authorize.query_pairs().into_owned().collect();
	let page = auth(store, outside, &get).await.unwrap();
	assert_eq!(page.status, StatusCode::OK);
	assert!(
		page.headers["content-security-policy"]
			.to_str()
			.unwrap()
			.contains("frame-ancestors 'none'")
	);
	let mut post = request("POST", authorize.path(), json!({}), browser);
	post.body = format!("request={}&csrf={}", get.query["request"], csrf).into();
	post.headers.remove("origin");
	assert!(auth(store, outside, &post).await.is_err());
	post.headers
		.insert("origin", HeaderValue::from_static(ORIGIN));
	let approved = auth(store, outside, &post).await.unwrap();
	assert_eq!(approved.status, StatusCode::SEE_OTHER);
	let callback = approved.headers["location"].to_str().unwrap();
	assert!(callback.starts_with(redirect));
	let fields = oidc_provider::authorization(callback);
	assert_eq!(fields["state"], state);
	let exchange = |verifier: &str| {
		request(
			"POST",
			"/auth/desktop/exchange",
			json!({
				"code":fields["code"],"redirect_uri":redirect,"state":state,"verifier":verifier
			}),
			"",
		)
	};
	assert!(
		auth(store, outside, &exchange(&"w".repeat(64)))
			.await
			.is_err()
	);
	let grant = body(&auth(store, outside, &exchange(&verifier)).await.unwrap());
	assert_eq!(grant["expires_in"], 300);
	assert!(auth(store, outside, &exchange(&verifier)).await.is_err());
	grant
}

#[tokio::test]
async fn desktop_handoffs_bind_browser_and_pkce_then_recover_only_the_prepared_successor() {
	let (_db, mut store, _, _) = crate::testing::workspace().await;
	let provider = Provider::start().await;
	test_root(async |outside| {
		let login = begin(
			&mut store,
			outside,
			&provider,
			Answer::Token(json!({"sub":"desktop"})),
		)
		.await;
		let config = body(
			&auth(
				&store,
				outside,
				&request("GET", "/auth/config", json!({}), ""),
			)
			.await
			.unwrap(),
		);
		assert_eq!(config["desktop_protocol"], 2);
		let signed = auth(&store, outside, &login.callback).await.unwrap();
		let csrf = cookie(&signed, "aidash-csrf=");
		let browser = format!("{}; {csrf}", cookie(&signed, "aidash-session="));
		let value = csrf.split_once('=').unwrap().1;
		let tokens = Box::pin(grant(&store, outside, &browser, value)).await;
		let touch = bearer(&tokens, "POST", "/auth/activity");
		assert_eq!(
			auth(&store, outside, &touch).await.unwrap().status,
			StatusCode::NO_CONTENT
		);
		let refresh = |next: &str| {
			request(
				"POST",
				"/auth/desktop/refresh",
				json!({
					"refresh_token":tokens["refresh_token"],"next_token":format!("aidash_refresh_{next}")
				}),
				"",
			)
		};
		let prepared = refresh(&"a".repeat(64));
		let rotated = body(&auth(&store, outside, &prepared).await.unwrap());
		let recovered = body(&auth(&store, outside, &prepared).await.unwrap());
		assert_eq!(recovered["refresh_token"], rotated["refresh_token"]);
		assert!(auth(&store, outside, &touch).await.is_err());
		let native = bearer(&recovered, "GET", "/api/session");
		assert!(auth(&store, outside, &native).await.is_ok());
		assert!(
			auth(&store, outside, &refresh(&"b".repeat(64)))
				.await
				.is_err()
		);
		assert!(auth(&store, outside, &native).await.is_err());
		let tokens = Box::pin(grant(&store, outside, &browser, value)).await;
		let revoke = request(
			"POST",
			"/auth/desktop/revoke",
			json!({"refresh_token":tokens["refresh_token"]}),
			"",
		);
		assert_eq!(
			auth(&store, outside, &revoke).await.unwrap().status,
			StatusCode::NO_CONTENT
		);
		assert!(
			auth(&store, outside, &bearer(&tokens, "GET", "/api/session"))
				.await
				.is_err()
		);
		let tokens = Box::pin(grant(&store, outside, &browser, value)).await;
		let logout = bearer(&tokens, "POST", "/auth/logout-all");
		assert_eq!(
			auth(&store, outside, &logout).await.unwrap().status,
			StatusCode::NO_CONTENT
		);
		assert!(
			auth(
				&store,
				outside,
				&request("GET", "/api/session", json!({}), &browser)
			)
			.await
			.is_err()
		);
		assert!(
			auth(&store, outside, &bearer(&tokens, "GET", "/api/session"))
				.await
				.is_err()
		);
	})
	.await
}
