use super::*;
use crate::database::test_root;

const BROWSER: &str = "aidash-session=original-owner";
const HOST: &str = "openrouter.ai";
const KEY: &str = "sk-or-v1-fixture";

/// Gives a key once, to whoever proves the challenge of the consent page.
struct Page(String);

#[async_trait]
impl Exchange for Page {
	async fn exchange(
		&self,
		provider: Provider,
		code: &str,
		verifier: &SecretString,
	) -> app::Result<SecretString> {
		assert_eq!(provider, Provider::Openrouter);
		assert_eq!(code, "grant");
		assert_eq!(challenge(verifier), self.0);
		Ok(KEY.into())
	}
}

struct Refused;

#[async_trait]
impl Exchange for Refused {
	async fn exchange(&self, _: Provider, _: &str, _: &SecretString) -> app::Result<SecretString> {
		Err(app::Error::Invalid(
			"Provider Authorization was rejected".into(),
		))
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

fn at(origin: &str) -> Arc<login::Oidc> {
	Arc::new(login::Oidc {
		provider: aidash_integrations::oidc::Settings {
			issuer: "https://auth.example.test".into(),
			client_id: "aidash".into(),
			client_secret: "fixture".into(),
		},
		callback: Url::parse(&format!("{origin}/auth/oidc/callback")).unwrap(),
		lifetime: Duration::hours(1),
		idle: Duration::minutes(30),
	})
}

fn new(name: &str, more: Value) -> New {
	let mut body = json!({"name": name, "provider": "openrouter"});
	body.as_object_mut()
		.unwrap()
		.extend(more.as_object().unwrap().clone());
	serde_json::from_value(body).unwrap()
}

async fn created(
	store: &Store,
	outside: &mut OutsideTx,
	tenant: TenantId,
	person: IdentityId,
	body: &New,
) -> Value {
	let reply = begin(store, outside, tenant, person, body, &request(BROWSER))
		.await
		.unwrap();
	serde_json::from_slice(&reply.body).unwrap()
}

/// What the browser of `cookie` comes back with from the page at `url`.
fn answer(url: &Url, cookie: &'static str) -> (Request, Page) {
	let query: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
	let mut req = request(cookie);
	req.query.insert("state".into(), query["state"].clone());
	req.query.insert("code".into(), "grant".into());
	(req, Page(query["code_challenge"].clone()))
}

#[tokio::test]
async fn a_key_of_the_consent_page_connects_once_and_only_in_the_browser_that_asked() {
	let (_db, mut store, ws, person) = crate::testing::workspace().await;
	store.identity.login = Some(at("http://localhost:19461"));
	test_root(async |outside| {
		let tenant = crate::testing::tenant_of(&store, outside, ws).await;
		let body = created(
			&store,
			outside,
			tenant,
			person,
			&new("OpenRouter", json!({})),
		)
		.await;
		assert_eq!(body["state"], "pending");
		assert_eq!(body["destinations"], json!([HOST]));
		let id: ConnectionId = serde_json::from_value(body["id"].clone()).unwrap();
		let url = Url::parse(body["authorization_url"].as_str().unwrap()).unwrap();
		assert_eq!(url.host_str(), Some(HOST));
		assert!(url.query_pairs().any(|(name, value)| {
			name == "callback_url" && value == "http://localhost:19461/auth/connections/callback"
		}));
		assert!(
			credential(&store, outside, tenant, id, HOST).await.is_err(),
			"the waiting sign-in is no key"
		);

		let (other, page) = answer(&url, "aidash-session=someone-else");
		assert!(
			finish(&store, outside, person, &other, &page)
				.await
				.is_err()
		);
		let (own, page) = answer(&url, BROWSER);
		finish(&store, outside, person, &own, &page).await.unwrap();
		let (host, key) = credential(&store, outside, tenant, id, HOST).await.unwrap();
		assert_eq!((host.as_str(), key.expose_secret()), (HOST, KEY));
		assert!(
			finish(&store, outside, person, &own, &page).await.is_err(),
			"the answer was spent"
		);
	})
	.await;
}

#[tokio::test]
async fn a_refused_code_leaves_a_connection_that_still_takes_a_pasted_key() {
	let (_db, mut store, ws, person) = crate::testing::workspace().await;
	store.identity.login = Some(at("https://aidash.example.test"));
	test_root(async |outside| {
		let tenant = crate::testing::tenant_of(&store, outside, ws).await;
		let body = created(
			&store,
			outside,
			tenant,
			person,
			&new("OpenRouter", json!({})),
		)
		.await;
		let id: ConnectionId = serde_json::from_value(body["id"].clone()).unwrap();
		let url = Url::parse(body["authorization_url"].as_str().unwrap()).unwrap();
		let (own, page) = answer(&url, BROWSER);
		assert!(
			finish(&store, outside, person, &own, &Refused)
				.await
				.is_err()
		);
		assert!(finish(&store, outside, person, &own, &page).await.is_err());

		let mut pasted = request(BROWSER);
		pasted.body = serde_json::to_vec(&json!({"credential": KEY}))
			.unwrap()
			.into();
		give_key(&store, outside, tenant, person, id, &pasted)
			.await
			.unwrap();
		let (_, key) = credential(&store, outside, tenant, id, HOST).await.unwrap();
		assert_eq!(key.expose_secret(), KEY);
	})
	.await;
}

/// OpenRouter does not send a browser back over plain HTTP, and its key is for its own host only.
#[tokio::test]
async fn no_page_is_offered_that_could_not_come_back() {
	let (_db, mut store, ws, person) = crate::testing::workspace().await;
	test_root(async |outside| {
		let tenant = crate::testing::tenant_of(&store, outside, ws).await;
		let no_login = created(&store, outside, tenant, person, &new("One", json!({}))).await;
		assert_eq!(no_login.get("authorization_url"), None);
		store.identity.login = Some(at("http://127.0.0.1:19461"));
		let plain = created(&store, outside, tenant, person, &new("Two", json!({}))).await;
		assert_eq!(plain.get("authorization_url"), None);
		assert_eq!(plain["state"], "pending");
		store.identity.login = Some(at("https://aidash.example.test"));
		let hosts = json!({"destinations": [HOST, "other.example.test"]});
		let more = created(&store, outside, tenant, person, &new("Three", hosts)).await;
		assert_eq!(more.get("authorization_url"), None);
		let direct = serde_json::from_value(json!({"name": "Four", "provider": "anthropic"}));
		let direct = created(&store, outside, tenant, person, &direct.unwrap()).await;
		assert_eq!(direct.get("authorization_url"), None);
	})
	.await;
}
