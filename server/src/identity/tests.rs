use super::*;
use crate::{
	database::test_root,
	models::{CredentialStoreResources, CredentialStoreVersions, Identities, OidcExchanges},
};
use aidash_application::workspaces::WorkspaceDirectory;
use base64::Engine as _;
mod desktop;
mod events;
mod oidc_provider;
mod plan_lifecycle;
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
		let workspaces = store.identity_workspaces(outside, id).await.unwrap();
		assert_eq!(workspaces.len(), 1);
		assert_eq!(workspaces[0].0.kind, aidash_domain::WorkspaceKind::Personal);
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
		// A browser redirect returns to the same identity and Personal Workspace.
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
		assert_eq!(
			store.identity_workspaces(outside, id).await.unwrap(),
			workspaces
		);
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
async fn workspace_secrets_are_host_bound_write_only_and_purged_with_their_workspace() {
	let (db, store, ws, person) = crate::testing::workspace().await;
	let other: WorkspaceId = db.workspace("other").await.workspace().unwrap().into();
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
		let mut wrong = store.clone();
		wrong.identity.keys = Arc::new(vec![crypto::Key::parse(&"22".repeat(32).into()).unwrap()]);
		assert!(crypto::register(&wrong, outside).await.is_err());
		let path = ["secrets", name];
		let response = handle(&store, outside, &actor, ws, &path, &make(0_i64, canary))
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
			.pool
			.atomic_with(outside, &DatabaseScope::of(ws), async |tx| {
				assert_eq!(
					connections::resolve(&store, tx, ws, name, url)
						.await?
						.expose_secret(),
					canary
				);
				assert!(
					connections::resolve(&store, tx, ws, name, "https://other.example.test/")
						.await
						.unwrap_err()
						.to_string()
						.contains("secret_unavailable")
				);
				assert!(
					!serde_json::to_string(&CredentialStoreResources::rows(tx, ws.get()).await?)?
						.contains(canary)
				);
				let mut version = CredentialStoreVersions::rows(tx, ws.get())
					.await?
					.pop()
					.unwrap();
				assert!(
					!version
						.ciphertext
						.windows(canary.len())
						.any(|w| w == canary.as_bytes())
				);
				version.workspace_id = other.get();
				assert!(open(&store, &version).is_err());
				Ok(())
			})
			.await;
		check.unwrap();
		store
			.pool
			.atomic_with(outside, &DatabaseScope::of(other), async |tx| {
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
			handle(&store, outside, &actor, ws, &path, &retarget)
				.await
				.is_err()
		);
		let updated = body(
			&handle(
				&store,
				outside,
				&actor,
				ws,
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
			.pool
			.atomic_with(outside, &DatabaseScope::of(ws), async |tx| {
				assert_eq!(
					connections::resolve(&store, tx, ws, name, url)
						.await?
						.expose_secret(),
					"replacement-key-296"
				);
				let versions = CredentialStoreVersions::rows(tx, ws.get()).await?;
				assert_eq!(versions.len(), 1);
				assert_eq!(versions[0].version, 2);
				assert!(
					!serde_json::to_string(&CredentialStoreResources::rows(tx, ws.get()).await?)?
						.contains("replacement-key-296")
				);
				Ok(())
			})
			.await
			.unwrap();
		let delete = request("DELETE", "", json!({"expected_revision":2}), "");
		handle(&store, outside, &actor, ws, &path, &delete)
			.await
			.unwrap();
		let list = handle(
			&store,
			outside,
			&actor,
			ws,
			&["secrets"],
			&request("GET", "", json!({}), ""),
		)
		.await
		.unwrap();
		assert_eq!(body(&list), json!([]));
		store
			.pool
			.atomic_with(outside, &DatabaseScope::of(ws), async |tx| {
				assert!(
					connections::resolve(&store, tx, ws, name, url)
						.await
						.unwrap_err()
						.to_string()
						.contains("secret_unavailable")
				);
				assert!(
					CredentialStoreVersions::rows(tx, ws.get())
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
			ws,
			&path,
			&make(0, "second-secret-296"),
		)
		.await
		.unwrap();
		store.delete_owned(outside, ws, person).await.unwrap();
		store
			.pool
			.atomic_with(outside, &DatabaseScope::of(ws), async |tx| {
				assert!(
					CredentialStoreResources::rows(tx, ws.get())
						.await?
						.is_empty()
				);
				assert!(
					CredentialStoreVersions::rows(tx, ws.get())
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
async fn a_personal_plan_callback_is_one_use_and_unavailable_to_shared_workspaces() {
	let (_db, store, shared, person) = crate::testing::workspace().await;
	test_root(async |outside| {
		let ws = app::workspaces::first_login(outside, &store, person, Utc::now())
			.await
			.unwrap()
			.id;
		let authorize = request("PUT", "", json!({"step":"authorize","port":18920}), "");
		assert!(matches!(
			plan::handle(&store, outside, shared, person, &authorize).await,
			Err(Error::ForbiddenBecause(_))
		));

		let started = body(
			&plan::handle(&store, outside, ws, person, &authorize)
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
			plan::handle(&store, outside, ws, person, &callback("unrelated"))
				.await
				.is_err()
		);
		let valid = callback(&params["state"]);
		let completed = body(
			&plan::handle(&store, outside, ws, person, &valid)
				.await
				.unwrap(),
		);
		assert_eq!(completed, json!({"outcome":"denied","connection":null}));
		assert!(
			plan::handle(&store, outside, ws, person, &valid)
				.await
				.is_err()
		);
		store
			.pool
			.atomic_with(outside, &DatabaseScope::of(ws), async |tx| {
				assert!(
					CredentialStoreVersions::rows(tx, ws.get())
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
		assert!(matches!(
			handle(&store, outside, &other, ws, &["connections"], &create).await,
			Err(Error::ForbiddenBecause(_))
		));
		let response = handle(&store, outside, &owner, ws, &["connections"], &create)
			.await
			.unwrap();
		let record = body(&response);
		assert!(!record.to_string().contains(value));
		assert!(record.get("credential").is_none());
		let id: ConnectionId = serde_json::from_value(record["id"].clone()).unwrap();
		for host in ["one.example.test", "two.example.test"] {
			let (bound, secret) = credential(&store, outside, ws, id, host).await.unwrap();
			assert_eq!(bound, host);
			assert_eq!(secret.expose_secret(), value);
		}
		assert!(
			credential(&store, outside, ws, id, "three.example.test")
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
		let sealed = seal(&store, ws, "test", 1, &value.into()).unwrap();
		assert!(open(&brokered, &sealed).is_err());
		assert!(seal(&gateway, ws, "test", 1, &value.into()).is_err());
		assert!(matches!(
			credential(&brokered, outside, ws, id, "one.example.test").await,
			Err(app::Error::ConnectionStoreUnavailable)
		));
		for path in [["secrets"], ["connections"]] {
			assert!(matches!(
				handle(
					&brokered,
					outside,
					&owner,
					ws,
					&path,
					&request("GET", "", json!({}), "")
				)
				.await,
				Err(Error::Unavailable(_))
			));
		}
		assert!(brokered.delete_owned(outside, ws, person).await.is_err());
		assert!(
			credential(&store, outside, ws, id, "one.example.test")
				.await
				.is_ok()
		);
		let delete = request("DELETE", "", json!({}), "");
		let name = id.to_string();
		let path = ["connections", &name];
		assert!(
			handle(&store, outside, &other, ws, &path, &delete)
				.await
				.is_err()
		);
		assert_eq!(
			handle(&store, outside, &owner, ws, &path, &delete)
				.await
				.unwrap()
				.status,
			StatusCode::NO_CONTENT
		);
		assert!(
			credential(&store, outside, ws, id, "one.example.test")
				.await
				.is_err()
		);
		store
			.pool
			.atomic_with(outside, &DatabaseScope::of(ws), async |tx| {
				assert!(
					CredentialStoreResources::rows(tx, ws.get())
						.await?
						.is_empty()
				);
				assert!(
					CredentialStoreVersions::rows(tx, ws.get())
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
	pub(crate) calls: std::sync::Mutex<Vec<(WorkspaceId, ConnectionId, SecretCall)>>,
}

impl TestBroker {
	pub(crate) fn install(store: &mut Store, workspace_id: WorkspaceId, base: &str) -> Arc<Self> {
		let broker = Arc::new(Self {
			route: Some(SecretRoute {
				workspace_id,
				base: Url::parse(base).unwrap(),
				token: "managed-call-capability".into(),
			}),
			..Default::default()
		});
		store.connection_broker = Some(broker.clone());
		broker
	}
}

#[async_trait]
impl ConnectionBroker for TestBroker {
	async fn manage(
		&self,
		_: &mut OutsideTx,
		_: IdentityId,
		_: WorkspaceId,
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
		_: WorkspaceId,
		_: ConnectionId,
		_: &str,
	) -> app::Result<SecretString> {
		panic!("a managed Connection must never be asked for plaintext")
	}
	async fn forward(
		&self,
		_: &mut OutsideTx,
		workspace: WorkspaceId,
		connection: ConnectionId,
		call: SecretCall,
	) -> app::Result<SecretRoute> {
		self.calls
			.lock()
			.unwrap()
			.push((workspace, connection, call));
		self.route
			.clone()
			.ok_or(app::Error::BrokerUnavailable { correlation: None })
	}
	async fn retire(&self, _: &mut OutsideTx, _: WorkspaceId, _: IdentityId) -> Result<()> {
		Err(Error::Unavailable("offline".into()))
	}
}
