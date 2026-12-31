//! What an administrator can do with the Connections and named Secrets of a Tenant, and to which
//! hosts their keys go then.
use super::*;

fn owner(person: IdentityId) -> Actor {
	Actor {
		person,
		subject: "owner".into(),
		email: None,
		run: None,
		script: None,
	}
}

async fn ask(
	store: &Store,
	outside: &mut OutsideTx,
	(person, tenant): (IdentityId, TenantId),
	method: &str,
	path: &[&str],
	input: Value,
) -> Result<Value> {
	let asked = request(method, "", input, "");
	let reply = Box::pin(handle(store, outside, &owner(person), tenant, path, &asked)).await?;
	assert_eq!(reply.headers["cache-control"], "no-store");
	Ok(if reply.body.is_empty() {
		Value::Null
	} else {
		body(&reply)
	})
}

fn id_of(connection: &Value) -> ConnectionId {
	serde_json::from_value(connection["id"].clone()).unwrap()
}

#[tokio::test]
async fn a_connection_pays_with_a_named_secret_only_where_the_secret_may_go() {
	let (_db, store, ws, person) = crate::testing::workspace().await;
	test_root(async |outside| {
		let who = (person, tenant_of(&store, outside, ws).await);
		let secret =
			json!({"expected_revision": 0, "value": "abcd", "hosts": ["api.example.test"]});
		let path = ["secrets", "api-key"];
		let stored = ask(&store, outside, who, "PUT", &path, secret.clone())
			.await
			.unwrap();
		assert_eq!(stored["last4"], "****", "a short value is not shown at all");
		assert!(matches!(
			ask(&store, outside, who, "PUT", &path, secret).await,
			Err(Error::Conflict(_))
		));
		assert!(matches!(
			ask(&store, outside, who, "POST", &["secrets"], json!({})).await,
			Err(Error::NotFound(_))
		));

		let new = |more: Value| {
			let mut input = json!({
				"name": "receipts",
				"provider": "http",
				"destinations": ["api.example.test"],
				"operations": ["POST"],
			});
			let more = more.as_object().unwrap().clone();
			input.as_object_mut().unwrap().extend(more);
			input
		};
		for refused in [
			json!({"secret": "api-key", "destinations": ["other.example.test"]}),
			json!({"secret": "api-key", "credential": "a key of its own"}),
			json!({"secret": "api-key", "name": "two words"}),
			json!({"secret": "api-key", "destinations": ["api.example.test:0"]}),
			json!({"credential": " padded"}),
			json!({"credential": ""}),
			json!({"credential": "k".repeat(4097)}),
		] {
			let input = new(refused.clone());
			let answer = ask(&store, outside, who, "POST", &["connections"], input).await;
			assert!(
				matches!(answer, Err(Error::Invalid(_))),
				"{refused} {answer:?}"
			);
		}
		let unknown = new(json!({"secret": "another-key"}));
		assert!(matches!(
			ask(&store, outside, who, "POST", &["connections"], unknown).await,
			Err(Error::NotFound(_))
		));
		assert_eq!(
			ask(&store, outside, who, "GET", &["connections"], json!({}))
				.await
				.unwrap(),
			json!([]),
			"a refused Connection leaves nothing behind"
		);

		let input = new(json!({"secret": "api-key"}));
		let made = ask(
			&store,
			outside,
			who,
			"POST",
			&["connections"],
			input.clone(),
		)
		.await
		.unwrap();
		assert_eq!(made["state"], "active");
		assert!(matches!(
			ask(&store, outside, who, "POST", &["connections"], input).await,
			Err(Error::Conflict(_))
		));
		let (tenant, id) = (who.1, id_of(&made));
		let (_, key) = credential(&store, outside, tenant, id, "api.example.test")
			.await
			.unwrap();
		assert_eq!(key.expose_secret(), "abcd");

		// The Connection never had a copy, so it cannot pay without the Secret.
		let gone = json!({"expected_revision": stored["revision"]});
		ask(&store, outside, who, "DELETE", &path, gone)
			.await
			.unwrap();
		assert!(matches!(
			credential(&store, outside, tenant, id, "api.example.test").await,
			Err(app::Error::NotFound(_))
		));
		let again = json!({"expected_revision": 0});
		assert!(matches!(
			ask(&store, outside, who, "DELETE", &path, again).await,
			Err(Error::NotFound(_))
		));
	})
	.await;
}

#[tokio::test]
async fn a_connection_with_other_hosts_waits_until_a_person_gives_the_key_for_them() {
	let (_db, store, ws, person) = crate::testing::workspace().await;
	test_root(async |outside| {
		let who = (person, tenant_of(&store, outside, ws).await);
		let tenant = who.1;
		let mut made = Vec::new();
		for name in ["first", "second"] {
			let input = json!({
				"name": name,
				"provider": "http",
				"destinations": ["old.example.test"],
				"operations": ["GET"],
				"credential": "first-key",
			});
			let one = ask(&store, outside, who, "POST", &["connections"], input);
			made.push(id_of(&one.await.unwrap()));
		}
		let id = made[0];
		let name = id.to_string();
		let path = ["connections", name.as_str()];
		let patched = ask(
			&store,
			outside,
			who,
			"PATCH",
			&path,
			json!({
				"name": "renamed",
				"operations": ["GET", "POST"],
				"destinations": ["OLD.example.test:443"],
				"workspace_scope": {"kind": "all"},
			}),
		)
		.await;
		let patched = patched.unwrap();
		assert_eq!(patched["name"], "renamed");
		assert_eq!(patched["operations"], json!(["GET", "POST"]));
		assert_eq!(patched["state"], "active", "these are the hosts it had");
		assert!(matches!(
			ask(
				&store,
				outside,
				who,
				"PATCH",
				&path,
				json!({"name": "second"})
			)
			.await,
			Err(Error::Conflict(_))
		));

		let moved = json!({"destinations": ["new.example.test"]});
		let moved = ask(&store, outside, who, "PATCH", &path, moved)
			.await
			.unwrap();
		assert_eq!(moved["state"], "pending");
		for host in ["old.example.test", "new.example.test"] {
			assert!(
				matches!(
					credential(&store, outside, tenant, id, host).await,
					Err(app::Error::NotFound(_))
				),
				"the key was not given for {host}"
			);
		}

		let path = ["connections", name.as_str(), "secret"];
		let nowhere = json!({"credential": "second-key", "destinations": []});
		assert!(matches!(
			ask(&store, outside, who, "POST", &path, nowhere).await,
			Err(Error::Invalid(_))
		));
		let given = json!({"credential": "second-key", "destinations": ["new.example.test:8443"]});
		let given = ask(&store, outside, who, "POST", &path, given)
			.await
			.unwrap();
		assert_eq!(given["state"], "active");
		assert_eq!(given["destinations"], json!(["new.example.test:8443"]));
		assert!(!given.to_string().contains("second-key"));
		let (_, key) = credential(&store, outside, tenant, id, "new.example.test:8443")
			.await
			.unwrap();
		assert_eq!(key.expose_secret(), "second-key");
		assert!(matches!(
			credential(&store, outside, tenant, id, "new.example.test").await,
			Err(app::Error::NotFound(_))
		));
		let (_, key) = credential(&store, outside, tenant, made[1], "old.example.test")
			.await
			.unwrap();
		assert_eq!(key.expose_secret(), "first-key");
	})
	.await;
}

#[tokio::test]
async fn neither_a_script_nor_a_sign_in_for_two_hosts_adds_a_connection() {
	let (_db, store, ws, person) = crate::testing::workspace().await;
	test_root(async |outside| {
		let tenant = tenant_of(&store, outside, ws).await;
		let session = "aidash-session=owner";
		let input = json!({
			"name": "search",
			"provider": "mcp",
			"destinations": ["one.example.test", "two.example.test"],
			"operations": ["GET"],
		});
		let asked = request("POST", "", input, session);
		let script = Actor {
			script: Some(Uuid::new_v4()),
			..owner(person)
		};
		let path = ["connections"];
		assert!(matches!(
			handle(&store, outside, &script, tenant, &path, &asked).await,
			Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope))
		));
		assert!(matches!(
			handle(&store, outside, &owner(person), tenant, &path, &asked).await,
			Err(Error::Invalid(_))
		));
		assert_eq!(
			ask(&store, outside, (person, tenant), "GET", &path, json!({}))
				.await
				.unwrap(),
			json!([])
		);
	})
	.await;
}

/// A distribution that keeps the secrets itself and answers every request about them.
#[derive(Default)]
struct Keeper(std::sync::Mutex<Vec<String>>);

impl Keeper {
	fn note(&self, asked: String) {
		self.0.lock().unwrap().push(asked);
	}
	fn asked(&self) -> Vec<String> {
		std::mem::take(&mut *self.0.lock().unwrap())
	}
}

#[async_trait]
impl ConnectionBroker for Keeper {
	async fn manage(
		&self,
		_: &mut OutsideTx,
		_: IdentityId,
		_: TenantId,
		path: &[&str],
		request: &Request,
	) -> Result<Reply> {
		self.note(format!("{} {}", request.method, path.join("/")));
		Reply::json(json!({"kept": true}))
	}
	async fn callback(
		&self,
		_: &mut OutsideTx,
		person: IdentityId,
		request: &Request,
	) -> Result<Reply> {
		self.note(format!("{person} {}", request.query["code"]));
		Reply::json(json!({"signed_in": true}))
	}
	async fn credential(
		&self,
		_: &mut OutsideTx,
		_: TenantId,
		_: ConnectionId,
		_: &str,
	) -> app::Result<SecretString> {
		Err(app::Error::ConnectionStoreUnavailable)
	}
	async fn forward(
		&self,
		_: &mut OutsideTx,
		_: TenantId,
		_: ConnectionId,
		_: SecretCall,
	) -> app::Result<SecretRoute> {
		Err(app::Error::ConnectionStoreUnavailable)
	}
	async fn retire(&self, _: &mut OutsideTx, _: TenantId, _: IdentityId) -> Result<()> {
		Ok(())
	}
}

#[tokio::test]
async fn a_broker_answers_for_the_secrets_it_keeps_but_only_to_administrators() {
	let (_db, mut store, ws, person) = crate::testing::workspace().await;
	let people = People::start().await;
	let keeper = Arc::new(Keeper::default());
	store.connection_broker = Some(keeper.clone());
	test_root(async |outside| {
		let (member, headers) = people.sign_in(&mut store, outside, "someone").await;
		let who = (person, tenant_of(&store, outside, ws).await);
		let kept = json!({"kept": true});
		for (method, path) in [
			("GET", &["secrets"][..]),
			("PUT", &["secrets", "api-key"]),
			("POST", &["connections"]),
		] {
			let stranger = (member, who.1);
			assert!(matches!(
				ask(&store, outside, stranger, method, path, json!({})).await,
				Err(Error::ForbiddenBecause(_))
			));
			assert!(keeper.asked().is_empty());
			assert_eq!(
				ask(&store, outside, who, method, path, json!({}))
					.await
					.unwrap(),
				kept
			);
			assert_eq!(keeper.asked(), [format!("{method} {}", path.join("/"))]);
		}

		let mut returned = request("GET", "/auth/connections/callback", json!({}), "");
		returned.query.insert("code".into(), "granted".into());
		assert!(matches!(
			auth(&store, outside, &returned).await,
			Err(Error::Unauthorized)
		));
		assert!(keeper.asked().is_empty());
		returned.headers = headers;
		let reply = auth(&store, outside, &returned).await.unwrap();
		assert_eq!(body(&reply), json!({"signed_in": true}));
		assert_eq!(keeper.asked(), [format!("{member} granted")]);
	})
	.await;
}

#[tokio::test]
async fn a_model_call_gets_a_key_only_for_the_providers_own_address() {
	let (_db, store, ws, person) = crate::testing::workspace().await;
	test_root(async |outside| {
		let who = (person, tenant_of(&store, outside, ws).await);
		let tenant = who.1;
		let input = json!({"name": "claude", "provider": "anthropic", "credential": "model-key"});
		let made = ask(&store, outside, who, "POST", &["connections"], input)
			.await
			.unwrap();
		assert_eq!(made["destinations"], json!(["api.anthropic.com"]));
		let id = id_of(&made);
		let subject = || SecretSubject::Operation {
			operation: Uuid::now_v7(),
			tenant_id: tenant,
		};
		let endpoint = "https://api.anthropic.com/v1";
		let access = model_access(
			&store,
			outside,
			tenant,
			id,
			"anthropic",
			endpoint,
			subject(),
		)
		.await
		.unwrap();
		assert_eq!(access.endpoint, endpoint);
		assert_eq!(access.bearer.expose_secret(), "model-key");
		assert!(!access.forwarded);
		for elsewhere in [
			"http://api.anthropic.com/v1",
			"https://api.anthropic.com:8443/v1",
			"api.anthropic.com",
		] {
			let refused = model_access(
				&store,
				outside,
				tenant,
				id,
				"anthropic",
				elsewhere,
				subject(),
			);
			assert!(
				matches!(
					refused.await,
					Err(app::Error::ForbiddenBecause(
						ForbiddenReason::AuthorityChanged
					))
				),
				"{elsewhere}"
			);
		}

		// A broker that answers for another Tenant is not believed.
		let mut brokered = store.clone();
		let base = "https://broker.example.test/v1/forward";
		let broker = TestBroker::install(&mut brokered, Uuid::now_v7().into(), base);
		assert!(matches!(
			model_access(
				&brokered,
				outside,
				tenant,
				id,
				"anthropic",
				endpoint,
				subject()
			)
			.await,
			Err(app::Error::ConnectionStoreUnavailable)
		));
		assert_eq!(broker.calls.lock().unwrap().len(), 1);
	})
	.await;
}

#[tokio::test]
async fn a_provider_page_ends_only_the_sign_in_that_this_browser_began() {
	let (_db, mut store, _, _) = crate::testing::workspace().await;
	let people = People::start().await;
	test_root(async |outside| {
		let (person, browser) = people.sign_in(&mut store, outside, "someone").await;
		let (_, other) = people.sign_in(&mut store, outside, "someone").await;
		let (tenant, _) = app::tenants::first_login(outside, &store, person, Utc::now())
			.await
			.unwrap();
		let who = (person, tenant.id);
		let mut asked = request(
			"POST",
			"",
			json!({"name": "router", "provider": "openrouter"}),
			"",
		);
		asked.headers = browser.clone();
		let path = ["connections"];
		let begun = handle(&store, outside, &owner(person), tenant.id, &path, &asked)
			.await
			.unwrap();
		let begun = body(&begun);
		assert_eq!(begun["state"], "pending");
		let page = oidc_provider::authorization(begun["authorization_url"].as_str().unwrap());
		let state = page["state"].clone();
		let input = json!({
			"name": "receipts",
			"provider": "http",
			"destinations": ["api.example.test"],
			"operations": ["GET"],
			"credential": "a-key",
		});
		let made = ask(&store, outside, who, "POST", &path, input)
			.await
			.unwrap();
		// This one has its key, so no page has anything to say about it.
		let keyed = format!("{}.{}.any", tenant.id, id_of(&made));

		let forged = format!("{state}x");
		for (headers, query) in [
			(&other, vec![("state", &state), ("code", &state)]),
			(&browser, vec![("state", &forged), ("code", &state)]),
			(&browser, vec![("state", &state)]),
			(&browser, vec![("code", &state)]),
			(&browser, vec![("state", &keyed), ("code", &state)]),
		] {
			let mut returned = request("GET", "/auth/connections/callback", json!({}), "");
			returned.headers = headers.clone();
			returned.query = query
				.iter()
				.map(|(name, value)| ((*name).to_owned(), (*value).clone()))
				.collect();
			let answer = auth(&store, outside, &returned).await;
			assert!(matches!(answer, Err(Error::Unauthorized)), "{query:?}");
		}
		let listed = ask(&store, outside, who, "GET", &path, json!({}))
			.await
			.unwrap();
		let mut listed = listed.as_array().unwrap().iter();
		let waiting = listed.find(|one| one["id"] == begun["id"]).unwrap();
		assert_eq!(waiting["state"], "pending", "no attempt spent it");
	})
	.await;
}
