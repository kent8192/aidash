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

fn start(state: &str, challenge: &str, uri: &str) -> Request {
	request(
		"POST",
		"/auth/desktop/start",
		json!({"state": state, "code_challenge": challenge, "redirect_uri": uri}),
		"",
	)
}

#[tokio::test]
async fn a_desktop_handoff_starts_only_for_an_app_on_this_computer() {
	let (_db, mut store, _, _) = crate::testing::workspace().await;
	let people = People::start().await;
	test_root(async |outside| {
		people.sign_in(&mut store, outside, "desktop").await;
		let state = "s".repeat(64);
		let challenge = oidc_provider::challenge(&"v".repeat(64));
		let own = "http://127.0.0.1:41234/callback";
		for (state, challenge, uri) in [
			("short", challenge.as_str(), own),
			(&state, "too-short", own),
			(&state, &"!".repeat(43), own),
			(&state, &challenge, "http://127.0.0.1:41234/other"),
			(&state, &challenge, "http://127.0.0.1/callback"),
			(&state, &challenge, "http://localhost:41234/callback"),
		] {
			assert!(
				matches!(
					auth(&store, outside, &start(state, challenge, uri)).await,
					Err(Error::Invalid(_))
				),
				"{state} {challenge} {uri}"
			);
		}
		let unknown = request("POST", "/auth/desktop/other", json!({}), "");
		assert!(matches!(
			auth(&store, outside, &unknown).await,
			Err(Error::NotFound(_))
		));
	})
	.await;
}

#[tokio::test]
async fn only_the_browser_that_saw_the_consent_page_can_agree_and_only_once() {
	let (_db, mut store, _, _) = crate::testing::workspace().await;
	let people = People::start().await;
	test_root(async |outside| {
		let (_, own) = people.sign_in(&mut store, outside, "desktop").await;
		let (_, other) = people.sign_in(&mut store, outside, "desktop").await;
		let text = |headers: &http::HeaderMap, name: &str| -> String {
			headers[name].to_str().unwrap().to_owned()
		};
		let (browser, csrf) = (text(&own, "cookie"), text(&own, "x-aidash-csrf"));
		let (stranger, foreign) = (text(&other, "cookie"), text(&other, "x-aidash-csrf"));

		let challenge = oidc_provider::challenge(&"v".repeat(64));
		let asked = start(
			&"s".repeat(64),
			&challenge,
			"http://127.0.0.1:41234/callback",
		);
		let started = body(&auth(&store, outside, &asked).await.unwrap());
		let url = started["authorization_url"].as_str().unwrap();
		let id = oidc_provider::authorization(url)["request"].clone();
		let page = |cookie: &str| {
			let mut get = request("GET", "/auth/desktop/authorize", json!({}), cookie);
			get.query.insert("request".into(), id.clone());
			get
		};
		let agree = |cookie: &str, csrf: &str| {
			let mut post = request("POST", "/auth/desktop/authorize", json!({}), cookie);
			post.body = format!("request={id}&csrf={csrf}").into();
			post
		};

		// Whoever is not signed in yet does that first and comes back to this page.
		for cookie in ["", "aidash-session=ended"] {
			let sent = auth(&store, outside, &page(cookie)).await.unwrap();
			assert_eq!(sent.status, StatusCode::SEE_OTHER);
			let location = sent.headers["location"].to_str().unwrap();
			assert!(location.starts_with(&format!("{}/authorize?", people.0.issuer())));
			let params = oidc_provider::authorization(location);
			let answer = Answer::Token(json!({"sub": "desktop"}));
			people.0.answer(answer, &params["nonce"]);
			let returned = request(
				"POST",
				"/auth/oidc/callback",
				json!({"state": params["state"], "code": "fixture-code"}),
				&super::cookie(&sent, "aidash-login="),
			);
			let back = auth(&store, outside, &returned).await.unwrap();
			assert_eq!(
				back.headers["location"].to_str().unwrap(),
				format!("/auth/desktop/authorize?request={id}")
			);
		}
		for refused in [
			agree("", &csrf),
			agree("aidash-session=ended", &csrf),
			agree(&browser, &csrf), // It never showed the page.
		] {
			assert!(matches!(
				auth(&store, outside, &refused).await,
				Err(Error::Unauthorized)
			));
		}
		let session = browser.split(';').next().unwrap();
		let forged = format!("{session}; aidash-csrf=another-proof");
		assert!(matches!(
			auth(&store, outside, &page(&forged)).await,
			Err(Error::ForbiddenBecause(_))
		));

		let shown = auth(&store, outside, &page(&browser)).await.unwrap();
		assert_eq!(shown.status, StatusCode::OK);
		for refused in [
			page(""),
			page("aidash-session=ended"),
			page(&stranger),
			agree(&stranger, &foreign),
		] {
			assert!(matches!(
				auth(&store, outside, &refused).await,
				Err(Error::Unauthorized)
			));
		}
		assert!(matches!(
			auth(&store, outside, &agree(&browser, "another-proof")).await,
			Err(Error::ForbiddenBecause(_))
		));
		let agreed = auth(&store, outside, &agree(&browser, &csrf)).await;
		assert_eq!(agreed.unwrap().status, StatusCode::SEE_OTHER);
		assert!(matches!(
			auth(&store, outside, &agree(&browser, &csrf)).await,
			Err(Error::Unauthorized)
		));
	})
	.await;
}

#[tokio::test]
async fn a_refresh_token_is_not_renewed_by_itself_and_a_desktop_does_not_end_the_browser() {
	let (_db, mut store, _, _) = crate::testing::workspace().await;
	let people = People::start().await;
	test_root(async |outside| {
		let (_, headers) = people.sign_in(&mut store, outside, "desktop").await;
		let browser = headers["cookie"].to_str().unwrap();
		let csrf = headers["x-aidash-csrf"].to_str().unwrap();
		let tokens = Box::pin(grant(&store, outside, browser, csrf)).await;
		let own = &tokens["refresh_token"];
		let next = format!("aidash_refresh_{}", "a".repeat(64));
		let unknown = format!("aidash_refresh_{}", "b".repeat(64));
		for (path, input) in [
			("refresh", json!({"refresh_token": own, "next_token": own})),
			("refresh", json!({"refresh_token": own})),
			(
				"refresh",
				json!({"refresh_token": own, "next_token": "a".repeat(64)}),
			),
			(
				"refresh",
				json!({"refresh_token": unknown, "next_token": next}),
			),
			("revoke", json!({"refresh_token": own, "next_token": next})),
			(
				"exchange",
				json!({
					"code": "short",
					"state": "s".repeat(64),
					"verifier": "v".repeat(64),
					"redirect_uri": "http://127.0.0.1:41234/callback",
				}),
			),
			("exchange", json!({"code": "without the rest"})),
		] {
			let asked = request("POST", &format!("/auth/desktop/{path}"), input, "");
			assert!(
				matches!(
					auth(&store, outside, &asked).await,
					Err(Error::Unauthorized)
				),
				"{path}"
			);
		}
		assert!(matches!(
			auth(&store, outside, &bearer(&tokens, "POST", "/auth/logout")).await,
			Err(Error::Unauthorized)
		));
		// None of this ended the grant or the browser that gave it.
		for asked in [
			bearer(&tokens, "GET", "/api/session"),
			request("GET", "/api/session", json!({}), browser),
		] {
			assert!(auth(&store, outside, &asked).await.is_ok());
		}
	})
	.await;
}
