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
		assert_eq!(refresh_token.expose_secret(), "rotate");
		Ok(Tokens {
			access_token: "second".into(),
			refresh_token: Some("next".into()),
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

#[tokio::test]
async fn mcp_grants_bind_one_owner_browser_and_fence_a_single_rotation() {
	let (_db, mut store, ws, person) = crate::testing::workspace().await;
	store.identity.login = Some(Arc::new(login::Oidc {
		provider: aidash_integrations::oidc::Settings {
			issuer: ISSUER.into(),
			client_id: "aidash".into(),
			client_secret: "fixture".into(),
		},
		callback: Url::parse("https://aidash.example.test/auth/oidc/callback").unwrap(),
		lifetime: Duration::hours(1),
		idle: Duration::minutes(30),
	}));
	test_root(async |outside| {
		let row = store
			.pool
			.atomic_with(outside, &DatabaseScope::of(ws), async |tx| {
				let workspace = access(tx, ws, person, true).await?;
				prepare(
					&workspace,
					&serde_json::from_value(json!({
						"name":"search","provider":"mcp","destinations":[HOST],"operations":["GET"]
					}))?,
				)
			})
			.await
			.unwrap();
		let id = row.id.into();
		let reply = begin(&store, outside, row, &request(BROWSER), &Mock)
			.await
			.unwrap();
		let body: Value = serde_json::from_slice(&reply.body).unwrap();
		assert_eq!(body["state"], "pending");
		assert!(!body.to_string().contains("confidential-client"));
		assert!(credential(&store, outside, ws, id, HOST).await.is_err());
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
			credential(&store, outside, ws, id, HOST)
				.await
				.unwrap()
				.1
				.expose_secret(),
			"first"
		);
		assert!(
			credential(&store, outside, ws, id, "other.example.test")
				.await
				.is_err()
		);
		let rotation = store
			.pool
			.atomic_with(outside, &DatabaseScope::of(ws), async |tx| {
				let now = crate::lock_workspace(tx, ws).await?;
				let mut row = find_connection(tx, ws, id).await?;
				row.access_expires_at = Some(now);
				row.put(tx).await?;
				reserve(&store, tx, row, now).await
			})
			.await
			.unwrap();
		let Resolution::Refresh(rotation) = rotation else {
			panic!("expired bearer did not reserve a refresh")
		};
		assert!(credential(&store, outside, ws, id, HOST).await.is_err());
		assert_eq!(
			rotation
				.perform(&store, outside, &provider)
				.await
				.unwrap()
				.expose_secret(),
			"second"
		);
		assert_eq!(
			credential(&store, outside, ws, id, HOST)
				.await
				.unwrap()
				.1
				.expose_secret(),
			"second"
		);
		disconnect(&store, outside, ws, person, id).await.unwrap();
		assert!(credential(&store, outside, ws, id, HOST).await.is_err());
	})
	.await;
}
