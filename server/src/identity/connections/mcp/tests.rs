use super::*;
use crate::database::test_root;
use app::ports::oauth::ProtectedResource;

const HOST: &str = "service.example.test";
const ISSUER: &str = "https://auth.example.test";
const BROWSER: &str = "aidash-session=original-owner";
const CALLBACK: &str = "https://aidash.example.test/auth/connections/callback";
struct Mock;

#[async_trait]
impl OAuthDiscovery for Mock {
	async fn protected_resource(&self, resource: &str) -> app::Result<Option<ProtectedResource>> {
		assert_eq!(resource, format!("https://{HOST}"));
		Ok(Some(ProtectedResource {
			resource: resource.into(),
			authorization_servers: vec![ISSUER.into()],
			scopes_supported: None,
		}))
	}
	async fn authorization_server(&self, issuer: &str) -> app::Result<AuthorizationServer> {
		assert_eq!(issuer, ISSUER);
		Ok(AuthorizationServer {
			configured: false,
			issuer: issuer.into(),
			authorization_endpoint: Url::parse(&format!("{ISSUER}/authorize")).unwrap(),
			token_endpoint: Url::parse(&format!("{ISSUER}/token")).unwrap(),
			registration_endpoint: Some(Url::parse(&format!("{ISSUER}/register")).unwrap()),
			revocation_endpoint: None,
			scopes_supported: None,
			code_challenge_methods_supported: vec!["S256".into()],
		})
	}
	async fn register(
		&self,
		server: &AuthorizationServer,
		redirect_uri: &Url,
		_: &str,
	) -> app::Result<ClientCredentials> {
		assert_eq!(server.issuer, ISSUER);
		assert_eq!(redirect_uri.as_str(), CALLBACK);
		Ok(ClientCredentials {
			client_id: "workspace".into(),
			client_secret: Some("confidential-client".into()),
		})
	}
}

#[derive(Clone)]
struct Authorized(String);
#[async_trait]
impl OAuthTokens for Authorized {
	async fn exchange(
		&self,
		server: &AuthorizationServer,
		client: &ClientCredentials,
		code: &str,
		verifier: &SecretString,
		redirect_uri: &Url,
		resource: &str,
	) -> app::Result<Tokens> {
		assert_eq!(server.issuer, ISSUER);
		assert_eq!(
			client.client_secret.as_ref().unwrap().expose_secret(),
			"confidential-client"
		);
		assert_eq!(code, "grant");
		assert_eq!(app::provider_authorization::challenge(verifier), self.0);
		assert_eq!(redirect_uri.as_str(), CALLBACK);
		assert_eq!(resource, format!("https://{HOST}"));
		Ok(Tokens {
			access_token: "first".into(),
			refresh_token: Some("rotate".into()),
			scope: Some("read".into()),
			expires_in: Some(600),
		})
	}
	async fn refresh(
		&self,
		_: &AuthorizationServer,
		_: &ClientCredentials,
		refresh_token: &SecretString,
		resource: &str,
	) -> std::result::Result<Tokens, RefreshFailure> {
		assert_eq!(resource, format!("https://{HOST}"));
		let (access_token, next) = match refresh_token.expose_secret() {
			"rotate" => ("second", "next"),
			"next" => ("late", "last"),
			"last" => ("too late", "unused"),
			other => panic!("{other} was not issued"),
		};
		Ok(Tokens {
			access_token: access_token.into(),
			refresh_token: Some(next.into()),
			scope: None,
			expires_in: Some(600),
		})
	}
	async fn revoke(
		&self,
		_: &AuthorizationServer,
		_: &ClientCredentials,
		_: &SecretString,
	) -> app::Result<()> {
		panic!("the fixture advertises no revocation endpoint")
	}
}

fn request(browser: &'static str) -> Request {
	let mut headers = http::HeaderMap::new();
	headers.insert("cookie", HeaderValue::from_static(browser));
	Request {
		method: "GET".into(),
		path: "/auth/connections/callback".into(),
		headers,
		query: Default::default(),
		body: Default::default(),
	}
}

/// The rotation that the first call after the bearer's expiry reserves.
async fn expired(
	store: &Store,
	outside: &mut OutsideTx,
	tenant: TenantId,
	id: ConnectionId,
) -> Box<Rotation> {
	let rotation = store
		.in_tenant(outside, tenant, async |tx| {
			let now = crate::store::clock(tx).await?;
			let mut row = find_connection(tx, tenant, id).await?;
			row.access_expires_at = Some(now);
			row.put(tx).await?;
			reserve(store, tx, row, now).await
		})
		.await
		.unwrap();
	let Resolution::Refresh(rotation) = rotation else {
		panic!("expired bearer did not reserve a refresh")
	};
	rotation
}

/// People sign in here, so a browser can come back.
fn sign_in() -> Arc<login::Oidc> {
	Arc::new(login::Oidc {
		provider: aidash_integrations::oidc::Settings {
			issuer: ISSUER.into(),
			client_id: "aidash".into(),
			client_secret: "fixture".into(),
		},
		callback: Url::parse("https://aidash.example.test/auth/oidc/callback").unwrap(),
		lifetime: Duration::hours(1),
		idle: Duration::minutes(30),
	})
}

#[tokio::test]
async fn mcp_grants_bind_one_owner_browser_and_fence_a_single_rotation() {
	let (_db, mut store, ws, person) = crate::testing::workspace().await;
	store.identity.login = Some(sign_in());
	test_root(async |outside| {
		let tenant = crate::testing::tenant_of(&store, outside, ws).await;
		let new = serde_json::from_value(json!({
			"name":"search","provider":"mcp","destinations":[HOST],"operations":["GET"]
		}))
		.unwrap();
		let reply = begin(
			&store,
			outside,
			tenant,
			person,
			&new,
			&request(BROWSER),
			&Mock,
		)
		.await
		.unwrap();
		let body: Value = serde_json::from_slice(&reply.body).unwrap();
		assert_eq!(body["state"], "pending");
		let id = serde_json::from_value(body["id"].clone()).unwrap();
		assert!(!body.to_string().contains("confidential-client"));
		assert!(credential(&store, outside, tenant, id, HOST).await.is_err());
		let url = Url::parse(body["authorization_url"].as_str().unwrap()).unwrap();
		let query: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
		let provider = Authorized(query["code_challenge"].clone());
		let mut req = request("aidash-session=someone-else");
		req.query.insert("state".into(), query["state"].clone());
		req.query.insert("code".into(), "grant".into());
		assert!(
			callback(&store, outside, person, &req, &provider)
				.await
				.is_err()
		);
		req.headers
			.insert("cookie", HeaderValue::from_static(BROWSER));
		req.query
			.insert("iss".into(), "https://other.example.test".into());
		assert!(
			callback(&store, outside, person, &req, &provider)
				.await
				.is_err()
		);
		req.query.insert("iss".into(), ISSUER.into());
		callback(&store, outside, person, &req, &provider)
			.await
			.unwrap();
		assert!(
			callback(&store, outside, person, &req, &provider)
				.await
				.is_err()
		);
		assert_eq!(
			credential(&store, outside, tenant, id, HOST)
				.await
				.unwrap()
				.1
				.expose_secret(),
			"first"
		);
		assert!(
			credential(&store, outside, tenant, id, "other.example.test")
				.await
				.is_err()
		);
		let rotation = expired(&store, outside, tenant, id).await;
		assert!(credential(&store, outside, tenant, id, HOST).await.is_err());
		assert_eq!(
			rotation
				.perform(&store, outside, &provider)
				.await
				.unwrap()
				.expose_secret(),
			"second"
		);
		assert_eq!(
			credential(&store, outside, tenant, id, HOST)
				.await
				.unwrap()
				.1
				.expose_secret(),
			"second"
		);
		// The answer comes after another call has given the rotation up. It has the only token that
		// the provider still takes.
		let rotation = expired(&store, outside, tenant, id).await;
		store
			.in_tenant(outside, tenant, async |tx| {
				let now = crate::store::clock(tx).await?;
				let mut row = find_connection(tx, tenant, id).await?;
				row.refresh_lease_until = Some(now);
				row.put(tx).await
			})
			.await
			.unwrap();
		assert!(credential(&store, outside, tenant, id, HOST).await.is_err());
		rotation.perform(&store, outside, &provider).await.unwrap();
		assert_eq!(
			credential(&store, outside, tenant, id, HOST)
				.await
				.unwrap()
				.1
				.expose_secret(),
			"late"
		);
		let rotation = expired(&store, outside, tenant, id).await;
		disconnect(&store, outside, tenant, person, id)
			.await
			.unwrap();
		let late = rotation.perform(&store, outside, &provider).await;
		assert!(late.is_err(), "a late answer revived a disconnected grant");
		assert!(credential(&store, outside, tenant, id, HOST).await.is_err());
	})
	.await;
}

fn new(name: &str, hosts: &[&str]) -> New {
	serde_json::from_value(json!({
		"name": name, "provider": "mcp", "destinations": hosts, "operations": ["GET"]
	}))
	.unwrap()
}

/// What a server tells about itself before anyone signs in to it.
struct Offers {
	resource: Option<&'static str>,
	servers: Vec<String>,
	methods: Vec<String>,
}

#[async_trait]
impl OAuthDiscovery for Offers {
	async fn protected_resource(&self, _: &str) -> app::Result<Option<ProtectedResource>> {
		Ok(self.resource.map(|resource| ProtectedResource {
			resource: resource.into(),
			authorization_servers: self.servers.clone(),
			scopes_supported: None,
		}))
	}
	async fn authorization_server(&self, issuer: &str) -> app::Result<AuthorizationServer> {
		let known = Mock.authorization_server(issuer).await?;
		Ok(AuthorizationServer {
			code_challenge_methods_supported: self.methods.clone(),
			..known
		})
	}
	async fn register(
		&self,
		_: &AuthorizationServer,
		_: &Url,
		_: &str,
	) -> app::Result<ClientCredentials> {
		panic!("nothing is registered at a server that was refused")
	}
}

#[tokio::test]
async fn a_server_that_cannot_prove_the_sign_in_gets_no_connection() {
	let (_db, mut store, ws, person) = crate::testing::workspace().await;
	store.identity.login = Some(sign_in());
	test_root(async |outside| {
		let tenant = crate::testing::tenant_of(&store, outside, ws).await;
		let own = Some("https://service.example.test");
		let foreign = Some("https://other.example.test");
		for (resource, server, method, expected) in [
			(None, Some(ISSUER), "S256", 422),
			(foreign, Some(ISSUER), "S256", 403),
			(own, None, "S256", 404),
			(own, Some(ISSUER), "plain", 422),
		] {
			let offers = Offers {
				resource,
				servers: server.map(str::to_owned).into_iter().collect(),
				methods: vec![method.into()],
			};
			let new = new("search", &[HOST]);
			let asked = request(BROWSER);
			let begun = begin(&store, outside, tenant, person, &new, &asked, &offers).await;
			let Err(refused) = begun else {
				panic!("{resource:?} {server:?} {method} was accepted")
			};
			assert_eq!(refused.http_response().status.as_u16(), expected);
		}
		let rows = store
			.in_tenant(outside, tenant, async |tx| {
				Connection::rows(tx, tenant.get()).await
			})
			.await
			.unwrap();
		assert!(rows.is_empty());
	})
	.await;
}

/// Answers one exchange or one refresh as planned.
#[derive(Clone)]
struct Planned {
	exchange: Arc<std::sync::Mutex<Option<Tokens>>>,
	refresh: Arc<std::sync::Mutex<Option<std::result::Result<Tokens, RefreshFailure>>>>,
}

impl Planned {
	fn exchange(tokens: Tokens) -> Self {
		Self {
			exchange: Arc::new(std::sync::Mutex::new(Some(tokens))),
			refresh: Arc::new(std::sync::Mutex::new(None)),
		}
	}
	fn refresh(answer: std::result::Result<Tokens, RefreshFailure>) -> Self {
		Self {
			exchange: Arc::new(std::sync::Mutex::new(None)),
			refresh: Arc::new(std::sync::Mutex::new(Some(answer))),
		}
	}
}

#[async_trait]
impl OAuthTokens for Planned {
	async fn exchange(
		&self,
		_: &AuthorizationServer,
		_: &ClientCredentials,
		_: &str,
		_: &SecretString,
		_: &Url,
		_: &str,
	) -> app::Result<Tokens> {
		let planned = self.exchange.lock().unwrap().take();
		Ok(planned.expect("one exchange"))
	}
	async fn refresh(
		&self,
		_: &AuthorizationServer,
		_: &ClientCredentials,
		_: &SecretString,
		_: &str,
	) -> std::result::Result<Tokens, RefreshFailure> {
		self.refresh.lock().unwrap().take().expect("one refresh")
	}
	async fn revoke(
		&self,
		_: &AuthorizationServer,
		_: &ClientCredentials,
		_: &SecretString,
	) -> app::Result<()> {
		panic!("nobody disconnects here")
	}
}

fn tokens(access: &str, refresh: Option<&str>, scope: &str, expires_in: u64) -> Tokens {
	Tokens {
		access_token: access.into(),
		refresh_token: refresh.map(Into::into),
		scope: Some(scope.into()),
		expires_in: Some(expires_in),
	}
}

/// A Connection whose sign-in gave `first`.
async fn signed_in(
	store: &Store,
	outside: &mut OutsideTx,
	(person, tenant): (IdentityId, TenantId),
	name: &str,
	first: Tokens,
) -> ConnectionId {
	let new = new(name, &[HOST]);
	let reply = begin(
		store,
		outside,
		tenant,
		person,
		&new,
		&request(BROWSER),
		&Mock,
	)
	.await
	.unwrap();
	let body: Value = serde_json::from_slice(&reply.body).unwrap();
	let url = Url::parse(body["authorization_url"].as_str().unwrap()).unwrap();
	let mut returned = request(BROWSER);
	returned.query = url.query_pairs().into_owned().collect();
	returned.query.insert("code".into(), "grant".into());
	callback(store, outside, person, &returned, &Planned::exchange(first))
		.await
		.unwrap();
	serde_json::from_value(body["id"].clone()).unwrap()
}

/// Let the bearer of the Connection end now, and ask for it `later`.
async fn resolved(
	store: &Store,
	outside: &mut OutsideTx,
	tenant: TenantId,
	id: ConnectionId,
	later: Duration,
) -> Resolution {
	store
		.in_tenant(outside, tenant, async |tx| {
			let now = crate::store::clock(tx).await?;
			let mut row = find_connection(tx, tenant, id).await?;
			row.access_expires_at = Some(now);
			row.put(tx).await?;
			reserve(store, tx, row, now + later).await
		})
		.await
		.unwrap()
}

async fn states(
	store: &Store,
	outside: &mut OutsideTx,
	tenant: TenantId,
	id: ConnectionId,
) -> (String, String) {
	store
		.in_tenant(outside, tenant, async |tx| {
			let row = find_connection(tx, tenant, id).await?;
			Ok((row.state, row.refresh_state))
		})
		.await
		.unwrap()
}

#[tokio::test]
async fn a_rotation_that_fails_never_leaves_a_bearer_that_may_be_spent() {
	let (_db, mut store, ws, person) = crate::testing::workspace().await;
	store.identity.login = Some(sign_in());
	test_root(async |outside| {
		let tenant = crate::testing::tenant_of(&store, outside, ws).await;
		let who = (person, tenant);
		let offline = || app::Error::Unavailable("offline".into());
		for (name, answer, state, claim) in [
			(
				"rejected-for-now",
				Err(RefreshFailure::Unavailable(offline())),
				"active",
				"idle",
			),
			(
				"ended",
				Err(RefreshFailure::Terminal),
				"needs_reconnection",
				"idle",
			),
			(
				"unanswered",
				Err(RefreshFailure::Ambiguous(offline())),
				"needs_reconnection",
				"uncertain",
			),
			// The old token is spent by these. The lease ends, and nobody sends it again.
			(
				"wider",
				Ok(tokens("second", Some("next"), "read write", 600)),
				"active",
				"dispatched",
			),
			(
				"empty",
				Ok(tokens("", Some("next"), "read", 600)),
				"active",
				"dispatched",
			),
			(
				"over",
				Ok(tokens("second", Some("next"), "read", 0)),
				"active",
				"dispatched",
			),
		] {
			let first = tokens("first", Some("rotate"), "read", 600);
			let id = signed_in(&store, outside, who, name, first).await;
			let due = resolved(&store, outside, tenant, id, Duration::zero()).await;
			let Resolution::Refresh(rotation) = due else {
				panic!("{name} reserved no refresh")
			};
			let answered = rotation
				.perform(&store, outside, &Planned::refresh(answer))
				.await;
			assert!(answered.is_err(), "{name}");
			assert_eq!(
				states(&store, outside, tenant, id).await,
				(state.to_owned(), claim.to_owned()),
				"{name}"
			);
		}
	})
	.await;
}

#[tokio::test]
async fn a_bearer_without_a_successor_asks_for_a_new_sign_in() {
	let (_db, mut store, ws, person) = crate::testing::workspace().await;
	store.identity.login = Some(sign_in());
	test_root(async |outside| {
		let tenant = crate::testing::tenant_of(&store, outside, ws).await;
		let who = (person, tenant);
		let reconnect = |claim: &str| ("needs_reconnection".to_owned(), claim.to_owned());

		let id = signed_in(
			&store,
			outside,
			who,
			"no-refresh",
			tokens("only", None, "read", 600),
		)
		.await;
		let bearer = credential(&store, outside, tenant, id, HOST).await.unwrap();
		assert_eq!(bearer.1.expose_secret(), "only");
		let due = resolved(&store, outside, tenant, id, Duration::zero()).await;
		assert!(matches!(due, Resolution::Reconnect));
		assert_eq!(states(&store, outside, tenant, id).await, reconnect("idle"));

		// A worker that took longer than its lease does not install what it got.
		let first = tokens("first", Some("rotate"), "read", 600);
		let id = signed_in(&store, outside, who, "late", first).await;
		let due = resolved(&store, outside, tenant, id, Duration::zero()).await;
		let Resolution::Refresh(late) = due else {
			panic!("an ended bearer reserved no refresh")
		};
		let next = resolved(&store, outside, tenant, id, Duration::seconds(61)).await;
		assert!(matches!(next, Resolution::Reconnect));
		let answer = Planned::refresh(Ok(tokens("second", Some("next"), "read", 600)));
		assert!(late.perform(&store, outside, &answer).await.is_err());
		assert_eq!(
			states(&store, outside, tenant, id).await,
			reconnect("uncertain")
		);
		assert!(matches!(
			credential(&store, outside, tenant, id, HOST).await,
			Err(app::Error::NotFound(_))
		));
	})
	.await;
}
