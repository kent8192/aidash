use super::*;
use crate::{
	database::{scope::DatabaseScope, test_root},
	models::{CredentialStoreResources, CredentialStoreVersions, Identities, OidcExchanges},
	testing::tenant_of,
};
use aidash_application::tenants::TenantDirectory;
use base64::Engine as _;
use reinhardt_test::msw::{MockResponse, MockServiceWorker, rest};
mod configuration;
mod connection_routes;
mod desktop;
mod events;
mod oidc_provider;
mod plan_failures;
mod plan_lifecycle;
mod plan_repository;
mod plan_use;
mod sessions;
use oidc_provider::{Answer, Provider};

const ORIGIN: &str = "https://aidash.example.test";
fn request(method: &str, path: &str, body: Value, cookie: &str) -> Request {
	let mut headers = http::HeaderMap::new();
	headers.insert("origin", HeaderValue::from_static(ORIGIN));
	headers.insert("cookie", HeaderValue::from_str(cookie).unwrap());
	Request {
		method: method.into(),
		path: path.into(),
		headers,
		body: serde_json::to_vec(&body).unwrap().into(),
		query: Default::default(),
	}
}
fn body(r: &Reply) -> Value {
	serde_json::from_slice(&r.body).unwrap()
}

fn cookie(r: &Reply, name: &str) -> String {
	r.headers
		.get_all("set-cookie")
		.iter()
		.map(|h| h.to_str().unwrap())
		.find(|s| s.starts_with(name))
		.unwrap()
		.split(';')
		.next()
		.unwrap()
		.to_owned()
}

struct Login {
	callback: Request,
	challenge: String,
}

async fn begin(
	store: &mut Store,
	outside: &mut OutsideTx,
	provider: &Provider,
	answer: Answer,
) -> Login {
	store.identity.login = Some(Arc::new(login::Oidc {
		provider: aidash_integrations::oidc::Settings {
			issuer: provider.issuer(),
			client_id: oidc_provider::CLIENT_ID.into(),
			client_secret: oidc_provider::CLIENT_SECRET.into(),
		},
		callback: Url::parse(&format!("{ORIGIN}/auth/oidc/callback")).unwrap(),
		lifetime: Duration::hours(1),
		idle: Duration::minutes(30),
	}));
	let start = auth(
		store,
		outside,
		&request(
			"POST",
			"/auth/oidc/start",
			json!({"return_to":"/tasks"}),
			"",
		),
	)
	.await
	.unwrap();
	let params = oidc_provider::authorization(body(&start)["authorization_url"].as_str().unwrap());
	assert_eq!(params["client_id"], oidc_provider::CLIENT_ID);
	assert_eq!(params["code_challenge_method"], "S256");
	assert_eq!(
		params["redirect_uri"],
		format!("{ORIGIN}/auth/oidc/callback")
	);
	provider.answer(answer, &params["nonce"]);
	let callback = request(
		"POST",
		"/auth/oidc/callback",
		json!({"state":params["state"],"code":"fixture-code"}),
		&cookie(&start, "aidash-login="),
	);
	Login {
		callback,
		challenge: params["code_challenge"].clone(),
	}
}

/// Signs people in to a Store the way a browser does.
pub(crate) struct People(Provider);

impl People {
	pub(crate) async fn start() -> Self {
		Self(Provider::start().await)
	}

	/// The person, and the headers of every later request of their browser.
	pub(crate) async fn sign_in(
		&self,
		store: &mut Store,
		outside: &mut OutsideTx,
		subject: &str,
	) -> (IdentityId, http::HeaderMap) {
		let claims = json!({
			"sub": subject,
			"email": format!("{subject}@example.test"),
			"email_verified": true,
			"name": subject,
		});
		let login = begin(store, outside, &self.0, Answer::Token(claims)).await;
		let signed = auth(store, outside, &login.callback).await.unwrap();
		let session = cookie(&signed, "aidash-session=");
		let csrf = cookie(&signed, "aidash-csrf=");
		let mut headers = http::HeaderMap::new();
		let mut set = |name: &'static str, value: &str| {
			headers.insert(name, HeaderValue::from_str(value).unwrap());
		};
		set("origin", ORIGIN);
		set("cookie", &format!("{session}; {csrf}"));
		set("x-aidash-csrf", csrf.split_once('=').unwrap().1);
		let profile = Request {
			headers: headers.clone(),
			..request("GET", "/api/session", json!({}), "")
		};
		let profile = body(&auth(store, outside, &profile).await.unwrap());
		let person = serde_json::from_value(profile["identity_id"].clone()).unwrap();
		(person, headers)
	}
}

#[tokio::test]
async fn a_token_the_provider_signed_for_this_login_starts_a_session() {
	let (_db, mut store, _, _) = crate::testing::workspace().await;
	let provider = Provider::start().await;
	test_root(async |outside| {
		let mut login = begin(
			&mut store,
			outside,
			&provider,
			Answer::Token(json!({
				"sub": "flow-user",
				"sid": "provider-session",
				"email": "flow@example.test",
				"email_verified": true,
				"name": "Flow User"
			})),
		)
		.await;
		let correct = login.callback.headers.remove("cookie").unwrap();
		assert!(matches!(
			auth(&store, outside, &login.callback).await,
			Err(Error::Unauthorized)
		));
		login.callback.headers.insert(
			"cookie",
			HeaderValue::from_static("aidash-login=another-browser"),
		);
		assert!(matches!(
			auth(&store, outside, &login.callback).await,
			Err(Error::Unauthorized)
		));
		login.callback.headers.insert("cookie", correct);
		assert!(provider.token_requests().is_empty());
		let response = auth(&store, outside, &login.callback).await.unwrap();
		assert_eq!(response.status, StatusCode::SEE_OTHER);
		assert_eq!(response.headers["location"], "/tasks");
		let request_log = provider.token_requests();
		assert_eq!(request_log.len(), 1);
		let form = oidc_provider::form(&request_log[0]);
		assert_eq!(form["code"], "fixture-code");
		assert_eq!(form["grant_type"], "authorization_code");
		assert_eq!(form["redirect_uri"], format!("{ORIGIN}/auth/oidc/callback"));
		assert_eq!(
			oidc_provider::challenge(&form["code_verifier"]),
			login.challenge
		);
		let client = base64::engine::general_purpose::STANDARD.encode(format!(
			"{}:{}",
			oidc_provider::CLIENT_ID,
			oidc_provider::CLIENT_SECRET
		));
		assert_eq!(
			request_log[0].headers.get("authorization"),
			Some(&format!("Basic {client}"))
		);
		let session = cookie(&response, "aidash-session=");
		let lookup = request("GET", "/api/session", json!({}), &session);
		let profile = body(&auth(&store, outside, &lookup).await.unwrap());
		assert_eq!(profile["email"], "flow@example.test");
		assert_eq!(profile["display_name"], "Flow User");
		let id: IdentityId = serde_json::from_value(profile["identity_id"].clone()).unwrap();
		store
			.pool
			.atomic_with(outside, &Global, async |tx| {
				let who = Identities::rows(tx)
					.await?
					.into_iter()
					.find(|row| row.id == id.get())
					.unwrap();
				assert_eq!(who.issuer, provider.issuer());
				assert_eq!(who.subject, "flow-user");
				let spent = OidcExchanges::rows(tx)
					.await?
					.into_iter()
					.find(|row| row.identity_id == Some(who.id))
					.unwrap();
				assert_eq!(spent.provider_session.as_deref(), Some("provider-session"));
				assert!(spent.consumed_at.is_some() && spent.pkce_verifier.is_empty());
				Ok(())
			})
			.await
			.unwrap();
		let tenants = store.identity_tenants(outside, id).await.unwrap();
		assert_eq!(tenants.len(), 1);
		assert_eq!(tenants[0].0.kind, aidash_domain::TenantKind::Personal);
		assert_eq!(profile["default_tenant_id"], json!(tenants[0].0.id));
		let first = store.open_workspaces(outside, id).await.unwrap();
		assert_eq!(first.len(), 1);
		assert_eq!(profile["default_workspace_id"], json!(first[0]));
		assert!(matches!(
			auth(&store, outside, &login.callback).await,
			Err(Error::Unauthorized)
		));
		assert_eq!(provider.token_requests().len(), 1);
		let mut logout = request("POST", "/auth/logout", json!({}), &session);
		assert!(matches!(
			auth(&store, outside, &logout).await,
			Err(Error::Unauthorized)
		));
		let csrf = cookie(&response, "aidash-csrf=");
		logout.headers.insert(
			"x-aidash-csrf",
			HeaderValue::from_str(csrf.split_once('=').unwrap().1).unwrap(),
		);
		assert_eq!(
			auth(&store, outside, &logout).await.unwrap().status,
			StatusCode::NO_CONTENT
		);
		assert!(matches!(
			auth(&store, outside, &lookup).await,
			Err(Error::Unauthorized)
		));
		// A browser redirect returns to the same identity and Personal Tenant.
		let mut repeat = begin(
			&mut store,
			outside,
			&provider,
			Answer::Token(json!({"sub":"flow-user","email":"unverified@example.test"})),
		)
		.await
		.callback;
		repeat.method = "GET".into();
		repeat.query = serde_json::from_slice(&repeat.body).unwrap();
		repeat.body = Default::default();
		repeat.headers.remove("origin");
		let redirect = auth(&store, outside, &repeat).await.unwrap();
		assert_eq!(redirect.status, StatusCode::SEE_OTHER);
		assert_eq!(redirect.headers["location"], "/tasks");
		let session = cookie(&redirect, "aidash-session=");
		let lookup = request("GET", "/api/session", json!({}), &session);
		let profile = body(&auth(&store, outside, &lookup).await.unwrap());
		assert_eq!(profile["identity_id"], json!(id));
		assert!(profile["email"].is_null());
		assert_eq!(store.identity_tenants(outside, id).await.unwrap(), tenants);
	})
	.await;
}

#[tokio::test]
async fn a_token_that_is_not_this_providers_for_this_login_signs_nobody_in() {
	let (_db, mut store, _, _) = crate::testing::workspace().await;
	let provider = Provider::start().await;
	test_root(async |outside| {
		for (index, answer) in [
			Answer::Token(json!({"sub":"flow-user","iss":"https://issuer.invalid"})),
			Answer::Token(json!({"sub":"flow-user","aud":"another-client"})),
			Answer::Token(json!({"sub":"flow-user","iat":1000000000,"exp":1000000600})),
			Answer::Token(json!({"sub":"flow-user","nonce":"another-login"})),
			Answer::Forged(json!({"sub":"flow-user"})),
			Answer::Refuse,
		]
		.into_iter()
		.enumerate()
		{
			let login = begin(&mut store, outside, &provider, answer).await;
			assert!(matches!(
				auth(&store, outside, &login.callback).await,
				Err(Error::Unauthorized)
			));
			assert_eq!(provider.token_requests().len(), index + 1);
		}
		store
			.pool
			.atomic_with(outside, &Global, async |tx| {
				assert!(
					!Identities::rows(tx)
						.await?
						.iter()
						.any(|r| r.issuer == provider.issuer())
				);
				assert!(
					OidcExchanges::rows(tx)
						.await?
						.iter()
						.all(|r| r.session_token_hash.is_none())
				);
				Ok(())
			})
			.await
			.unwrap();
	})
	.await;
}

#[tokio::test]
async fn tenant_secrets_are_host_bound_write_only_and_purged_with_their_tenant() {
	let (db, store, ws, person) = crate::testing::workspace().await;
	let other: TenantId = db.workspace("other").await.tenant().unwrap().into();
	let actor = Actor {
		person,
		subject: "owner".into(),
		email: None,
		run: None,
		script: None,
	};
	let name = "image-key";
	let url = "https://api.example.test/upload";
	let canary = "workspace-secret-canary-never-in-output-296";
	let make = |expected_revision, value: &str| {
		request(
			"PUT",
			"",
			json!({"expected_revision":expected_revision,"value":value,"hosts":["api.example.test"]}),
			"",
		)
	};
	test_root(async |outside| {
		let tenant = tenant_of(&store, outside, ws).await;
		let mut wrong = store.clone();
		wrong.identity.keys = Arc::new(vec![crypto::Key::parse(&"22".repeat(32).into()).unwrap()]);
		assert!(crypto::register(&wrong, outside).await.is_err());
		let path = ["secrets", name];
		let response = handle(&store, outside, &actor, tenant, &path, &make(0_i64, canary))
			.await
			.unwrap();
		let created = body(&response);
		assert_eq!(created["last4"], "-296");
		assert!(
			created.get("value").is_none()
				&& created.get("resource").is_none()
				&& created.get("secret_resource").is_none()
		);
		assert!(!created.to_string().contains(canary));
		let check = store
			.in_tenant(outside, tenant, async |tx| {
				assert_eq!(
					connections::resolve(&store, tx, tenant, name, url)
						.await?
						.expose_secret(),
					canary
				);
				assert!(
					connections::resolve(&store, tx, tenant, name, "https://other.example.test/")
						.await
						.unwrap_err()
						.to_string()
						.contains("secret_unavailable")
				);
				assert!(
					!serde_json::to_string(
						&CredentialStoreResources::rows(tx, tenant.get()).await?
					)?
					.contains(canary)
				);
				let mut version = CredentialStoreVersions::rows(tx, tenant.get())
					.await?
					.pop()
					.unwrap();
				assert!(
					!version
						.ciphertext
						.windows(canary.len())
						.any(|w| w == canary.as_bytes())
				);
				version.tenant_id = other.get();
				assert!(open(&store, &version).is_err());
				Ok(())
			})
			.await;
		check.unwrap();
		store
			.in_tenant(outside, other, async |tx| {
				assert!(
					connections::resolve(&store, tx, other, name, url)
						.await
						.unwrap_err()
						.to_string()
						.contains("secret_unavailable")
				);
				Ok(())
			})
			.await
			.unwrap();
		let retarget = request(
			"PUT",
			"",
			json!({"expected_revision":1,"hosts":["new.example.test"]}),
			"",
		);
		assert!(
			handle(&store, outside, &actor, tenant, &path, &retarget)
				.await
				.is_err()
		);
		let updated = body(
			&handle(
				&store,
				outside,
				&actor,
				tenant,
				&path,
				&request(
					"PUT",
					"",
					json!({"expected_revision":1,"value":"replacement-key-296"}),
					"",
				),
			)
			.await
			.unwrap(),
		);
		assert_ne!(updated["fingerprint"], created["fingerprint"]);
		store
			.in_tenant(outside, tenant, async |tx| {
				assert_eq!(
					connections::resolve(&store, tx, tenant, name, url)
						.await?
						.expose_secret(),
					"replacement-key-296"
				);
				let versions = CredentialStoreVersions::rows(tx, tenant.get()).await?;
				assert_eq!(versions.len(), 1);
				assert_eq!(versions[0].version, 2);
				assert!(
					!serde_json::to_string(
						&CredentialStoreResources::rows(tx, tenant.get()).await?
					)?
					.contains("replacement-key-296")
				);
				Ok(())
			})
			.await
			.unwrap();
		let delete = request("DELETE", "", json!({"expected_revision":2}), "");
		handle(&store, outside, &actor, tenant, &path, &delete)
			.await
			.unwrap();
		let list = handle(
			&store,
			outside,
			&actor,
			tenant,
			&["secrets"],
			&request("GET", "", json!({}), ""),
		)
		.await
		.unwrap();
		assert_eq!(body(&list), json!([]));
		store
			.in_tenant(outside, tenant, async |tx| {
				assert!(
					connections::resolve(&store, tx, tenant, name, url)
						.await
						.unwrap_err()
						.to_string()
						.contains("secret_unavailable")
				);
				assert!(
					CredentialStoreVersions::rows(tx, tenant.get())
						.await?
						.is_empty()
				);
				Ok(())
			})
			.await
			.unwrap();
		handle(
			&store,
			outside,
			&actor,
			tenant,
			&path,
			&make(0, "second-secret-296"),
		)
		.await
		.unwrap();
		store.delete_tenant(outside, tenant, person).await.unwrap();
		store
			.pool
			.atomic_with(outside, &DatabaseScope::Tenant(tenant.get()), async |tx| {
				assert!(
					CredentialStoreResources::rows(tx, tenant.get())
						.await?
						.is_empty()
				);
				assert!(
					CredentialStoreVersions::rows(tx, tenant.get())
						.await?
						.is_empty()
				);
				Ok(())
			})
			.await
			.unwrap();
	})
	.await;
}

#[tokio::test]
async fn a_personal_plan_callback_is_one_use_and_unavailable_to_shared_tenants() {
	let (_db, store, shared, person) = crate::testing::workspace().await;
	test_root(async |outside| {
		let shared = tenant_of(&store, outside, shared).await;
		let (personal, _) = app::tenants::first_login(outside, &store, person, Utc::now())
			.await
			.unwrap();
		let tenant = personal.id;
		let authorize = request("PUT", "", json!({"step":"authorize","port":18920}), "");
		assert!(matches!(
			plan::handle(&store, outside, shared, person, &authorize).await,
			Err(Error::ForbiddenBecause(_))
		));

		let started = body(
			&plan::handle(&store, outside, tenant, person, &authorize)
				.await
				.unwrap(),
		);
		let params = oidc_provider::authorization(started["authorization_url"].as_str().unwrap());
		assert_eq!(params["code_challenge_method"], "S256");
		assert_eq!(
			params["redirect_uri"],
			"http://127.0.0.1:18920/auth/callback"
		);
		let callback = |state: &str| {
			request(
				"PUT",
				"",
				json!({"step":"complete","attempt_id":started["attempt_id"],
            "callback_url":format!("{}?state={state}&error=access_denied",params["redirect_uri"])}),
				"",
			)
		};
		assert!(
			plan::handle(&store, outside, tenant, person, &callback("unrelated"))
				.await
				.is_err()
		);
		let valid = callback(&params["state"]);
		let completed = body(
			&plan::handle(&store, outside, tenant, person, &valid)
				.await
				.unwrap(),
		);
		assert_eq!(completed, json!({"outcome":"denied","connection":null}));
		assert!(
			plan::handle(&store, outside, tenant, person, &valid)
				.await
				.is_err()
		);
		store
			.in_tenant(outside, tenant, async |tx| {
				assert!(
					CredentialStoreVersions::rows(tx, tenant.get())
						.await?
						.is_empty()
				);
				Ok(())
			})
			.await
			.unwrap();
	})
	.await
}

#[tokio::test]
async fn connection_resolution_checks_each_requested_host_and_stops_on_revocation() {
	let (_db, store, ws, person) = crate::testing::workspace().await;
	let owner = Actor {
		person,
		subject: "owner".into(),
		email: None,
		run: None,
		script: None,
	};
	let other = Actor {
		person: Uuid::new_v4().into(),
		subject: "other".into(),
		email: None,
		run: None,
		script: None,
	};
	let value = "private-connection-key";
	let create = request(
		"POST",
		"",
		json!({
			"name": "provider",
			"provider": "http",
			"destinations": ["one.example.test:443","two.example.test"],
			"operations": ["POST"],
			"credential": value,
		}),
		"",
	);
	test_root(async |outside| {
		let tenant = tenant_of(&store, outside, ws).await;
		assert!(matches!(
			handle(&store, outside, &other, tenant, &["connections"], &create).await,
			Err(Error::ForbiddenBecause(_))
		));
		let response = handle(&store, outside, &owner, tenant, &["connections"], &create)
			.await
			.unwrap();
		let record = body(&response);
		assert!(!record.to_string().contains(value));
		assert!(record.get("credential").is_none());
		let id: ConnectionId = serde_json::from_value(record["id"].clone()).unwrap();
		// Nobody else learns from the refusal which names and Connections there are.
		let rename = request("PATCH", "", json!({"name": "provider"}), "");
		let absent = Uuid::new_v4().to_string();
		for (path, request) in [
			(&["connections"][..], &create),
			(&["connections", &id.to_string()], &rename),
			(&["connections", &absent], &rename),
		] {
			assert!(matches!(
				handle(&store, outside, &other, tenant, path, request).await,
				Err(Error::ForbiddenBecause(_))
			));
		}
		for host in ["one.example.test", "two.example.test"] {
			let (bound, secret) = credential(&store, outside, tenant, id, host).await.unwrap();
			assert_eq!(bound, host);
			assert_eq!(secret.expose_secret(), value);
		}
		assert!(
			credential(&store, outside, tenant, id, "three.example.test")
				.await
				.is_err()
		);
		let mut brokered = store.clone();
		let settings = json!({"store":{"kind":"secret_manager"}});
		let signing = SecretString::from("a-shared-managed-fingerprint-key-at-least-32-bytes");
		assert!(configure_store(&mut brokered, Some(&settings), Some(signing.clone())).is_err());
		brokered.connection_broker = Some(Arc::new(TestBroker::default()));
		assert!(
			configure_store(
				&mut brokered,
				Some(&json!({"store":{"kind":"postgres"}})),
				None
			)
			.is_err()
		);
		configure_store(&mut brokered, Some(&settings), None).unwrap();
		assert!(brokered.identity.signing_key().is_err());
		configure_store(&mut brokered, Some(&settings), Some(signing.clone())).unwrap();
		let key = brokered.identity.signing_key().unwrap();
		assert_ne!(key, store.identity.signing_key().unwrap());
		let mut gateway = store.clone();
		gateway.connection_broker = Some(Arc::new(TestBroker::default()));
		configure_store(&mut gateway, Some(&settings), Some(signing)).unwrap();
		assert_eq!(key, gateway.identity.signing_key().unwrap());
		let sealed = seal(&store, tenant, "test", 1, &value.into()).unwrap();
		assert!(open(&brokered, &sealed).is_err());
		assert!(seal(&gateway, tenant, "test", 1, &value.into()).is_err());
		assert!(matches!(
			credential(&brokered, outside, tenant, id, "one.example.test").await,
			Err(app::Error::ConnectionStoreUnavailable)
		));
		// The broker owns the secrets. What Connections there are is told without it.
		let read = request("GET", "", json!({}), "");
		let secrets = handle(&brokered, outside, &owner, tenant, &["secrets"], &read).await;
		assert!(matches!(secrets, Err(Error::Unavailable(_))));
		let connections = handle(&brokered, outside, &owner, tenant, &["connections"], &read)
			.await
			.unwrap();
		assert!(!body(&connections).as_array().unwrap().is_empty());
		assert!(
			brokered
				.delete_tenant(outside, tenant, person)
				.await
				.is_err()
		);
		assert!(
			credential(&store, outside, tenant, id, "one.example.test")
				.await
				.is_ok()
		);
		let delete = request("DELETE", "", json!({}), "");
		let name = id.to_string();
		let path = ["connections", &name];
		assert!(
			handle(&store, outside, &other, tenant, &path, &delete)
				.await
				.is_err()
		);
		assert_eq!(
			handle(&store, outside, &owner, tenant, &path, &delete)
				.await
				.unwrap()
				.status,
			StatusCode::NO_CONTENT
		);
		assert!(
			credential(&store, outside, tenant, id, "one.example.test")
				.await
				.is_err()
		);
		store
			.in_tenant(outside, tenant, async |tx| {
				assert!(
					CredentialStoreResources::rows(tx, tenant.get())
						.await?
						.is_empty()
				);
				assert!(
					CredentialStoreVersions::rows(tx, tenant.get())
						.await?
						.is_empty()
				);
				Ok(())
			})
			.await
			.unwrap();
	})
	.await
}

#[tokio::test]
async fn provider_logout_redeems_one_signed_receipt_and_ends_only_the_named_session() {
	let (_db, mut store, _, _) = crate::testing::workspace().await;
	let provider = Provider::start().await;
	test_root(async |outside| {
		let mut sessions = Vec::new();
		for sid in ["first", "other"] {
			let started = begin(
				&mut store,
				outside,
				&provider,
				Answer::Token(json!({"sub":"logout-user","sid":sid})),
			)
			.await;
			let signed = auth(&store, outside, &started.callback).await.unwrap();
			sessions.push(request(
				"GET",
				"/api/session",
				json!({}),
				&cookie(&signed, "aidash-session="),
			));
		}
		let now = Utc::now().timestamp();
		let claims = json!({
			"iss":provider.issuer(),"aud":oidc_provider::CLIENT_ID,
			"sub":"logout-user","sid":"first","iat":now,"exp":now+600,
			"jti":Uuid::new_v4(),"events":{"http://schemas.openid.net/event/backchannel-logout":{}}
		});
		let mut logout = request("POST", "/auth/backchannel-logout", json!({}), "");
		logout.headers.insert(
			"content-type",
			HeaderValue::from_static("application/x-www-form-urlencoded"),
		);
		logout.body = format!("logout_token={}", oidc_provider::sign(&claims)).into();
		assert_eq!(
			auth(&store, outside, &logout).await.unwrap().status,
			StatusCode::OK
		);
		assert!(auth(&store, outside, &logout).await.is_err());
		assert!(auth(&store, outside, &sessions[0]).await.is_err());
		assert!(auth(&store, outside, &sessions[1]).await.is_ok());
	})
	.await
}

#[derive(Default)]
pub(crate) struct TestBroker {
	route: Option<SecretRoute>,
	pub(crate) calls: std::sync::Mutex<Vec<(TenantId, ConnectionId, SecretCall)>>,
}

impl TestBroker {
	pub(crate) fn install(store: &mut Store, tenant_id: TenantId, base: &str) -> Arc<Self> {
		let broker = Arc::new(Self {
			route: Some(SecretRoute {
				tenant_id,
				base: Url::parse(base).unwrap(),
				token: "managed-call-capability".into(),
			}),
			..Default::default()
		});
		store.connection_broker = Some(broker.clone());
		broker
	}
}

/// Anthropic behind a broker that adds the key. It answers one call after the other as it was told.
pub(crate) struct BrokeredAnthropic {
	pub(crate) broker: Arc<TestBroker>,
	pub(crate) server: MockServiceWorker,
}

impl BrokeredAnthropic {
	/// Each answer is one content block, and says why the model stopped.
	pub(crate) async fn install(
		store: &mut Store,
		tenant: TenantId,
		answers: Vec<(Value, &'static str)>,
	) -> Self {
		let server = MockServiceWorker::new();
		let answers = std::sync::Mutex::new(answers.into_iter());
		let messages = regex::Regex::new("/v1/forward/messages$").unwrap();
		server.handle(rest::post(messages).respond_with(move |_| {
			let (mut block, stop) = answers.lock().unwrap().next().expect("a planned answer");
			let input = block.get_mut("input").map(Value::take);
			let mut events = vec![
				json!({"type": "message_start", "message": {"id": "msg", "model": "claude-opus-5-6",
					"usage": {"input_tokens": 20, "output_tokens": 1}}}),
				json!({"type": "content_block_start", "index": 0, "content_block": block}),
			];
			// The input of a tool follows its block, as text.
			events.extend(input.map(|input| {
				json!({"type": "content_block_delta", "index": 0,
					"delta": {"type": "input_json_delta", "partial_json": input.to_string()}})
			}));
			events.extend([
				json!({"type": "content_block_stop", "index": 0}),
				json!({"type": "message_delta", "delta": {"stop_reason": stop},
					"usage": {"output_tokens": 10}}),
				json!({"type": "message_stop"}),
			]);
			let body: String = events
				.iter()
				.map(|event| format!("data: {event}\n\n"))
				.collect();
			MockResponse::text(body).with_header("content-type", "text/event-stream")
		}));
		server.start().await;
		let broker = TestBroker::install(store, tenant, &format!("{}/v1/forward", server.url()));
		Self { broker, server }
	}

	/// The broker was asked once per call, for `connection` and in the name of `subject`, and every
	/// call told it so and carried no key.
	pub(crate) fn assert_forwarded(
		&self,
		tenant: TenantId,
		connection: ConnectionId,
		count: usize,
		subject: impl Fn(&SecretSubject) -> bool,
	) {
		let asked = self.broker.calls.lock().unwrap();
		assert_eq!(asked.len(), count);
		for (of, paid_by, call) in asked.iter() {
			assert_eq!((*of, *paid_by), (tenant, connection));
			assert_eq!(call.destination.origin, "https://api.anthropic.com");
			assert_eq!(call.destination.path_prefix, "/v1/");
			assert_eq!(call.methods, ["POST"]);
			assert_eq!(call.attach.header(), "x-api-key");
			assert!(subject(&call.subject));
		}
		let sent = self.server.all_calls();
		assert_eq!(sent.len(), count);
		for call in sent {
			assert_eq!(
				call.headers["x-aidash-secret-call"],
				"managed-call-capability"
			);
			for name in ["x-api-key", "authorization"] {
				assert!(!call.headers.contains_key(name), "{name}");
			}
		}
	}
}

#[async_trait]
impl ConnectionBroker for TestBroker {
	async fn manage(
		&self,
		_: &mut OutsideTx,
		_: IdentityId,
		_: TenantId,
		_: &[&str],
		_: &Request,
	) -> Result<Reply> {
		Err(Error::Unavailable("offline".into()))
	}
	async fn callback(&self, _: &mut OutsideTx, _: IdentityId, _: &Request) -> Result<Reply> {
		Err(Error::Unavailable("offline".into()))
	}
	async fn credential(
		&self,
		_: &mut OutsideTx,
		_: TenantId,
		_: ConnectionId,
		_: &str,
	) -> app::Result<SecretString> {
		panic!("a managed Connection must never be asked for plaintext")
	}
	async fn forward(
		&self,
		_: &mut OutsideTx,
		tenant: TenantId,
		connection: ConnectionId,
		call: SecretCall,
	) -> app::Result<SecretRoute> {
		self.calls.lock().unwrap().push((tenant, connection, call));
		self.route
			.clone()
			.ok_or(app::Error::BrokerUnavailable { correlation: None })
	}
	async fn retire(&self, _: &mut OutsideTx, _: TenantId, _: IdentityId) -> Result<()> {
		Err(Error::Unavailable("offline".into()))
	}
}
