//! Native persistence, policy selection, ownership and Store destruction for #554.
#![allow(clippy::disallowed_methods)] // Shared fixtures provision isolated databases outside a Tenant scope.
#[path = "../../execution/tests/support/endpoint.rs"]
mod endpoint_fixtures;
#[path = "../../execution/tests/support/native_database.rs"]
mod native_database;
#[path = "support/personal_credentials.rs"]
mod personal_credentials;
use aidash_application::{
	Result as StoreResult,
	oauth_clients::{Put, Service},
	ports::oauth::ConnectionPolicy,
	provider_credentials::Store,
	tenant_secrets::Ownership,
};
use aidash_server::apps::identity::repositories::{
	connection_policy::NativeConnectionPolicy, oauth_clients::NativeRepository,
	retired_secrets::RetiringStore,
};
use aidash_server::database::test_root;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use endpoint_fixtures::{EndpointFixture, endpoint, tenant_root};
use rstest::rstest;
use secrecy::ExposeSecret;
use serde_json::json;
use std::{sync::Arc, time::Duration};
use uuid::Uuid;

/// The configured Store, whose client secret writes wait while a test holds `gate`.
struct Gated {
	store: Arc<dyn Store>,
	gate: Arc<tokio::sync::Mutex<()>>,
	writing: Arc<tokio::sync::Notify>,
}
#[async_trait::async_trait]
impl Store for Gated {
	fn resource(&self, id: Uuid) -> String {
		self.store.resource(id)
	}
	fn supports_oauth_client_secrets(&self) -> bool {
		self.store.supports_oauth_client_secrets()
	}
	fn oauth_client_resource(&self, id: Uuid) -> String {
		self.store.oauth_client_resource(id)
	}
	async fn create(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &str,
		id: Uuid,
	) -> StoreResult<()> {
		self.store.create(outside, tenant, id).await
	}
	fn secret_resource(&self, id: Uuid) -> String {
		self.store.secret_resource(id)
	}
	async fn create_secret(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &str,
		id: Uuid,
	) -> StoreResult<()> {
		self.store.create_secret(outside, tenant, id).await
	}
	async fn create_oauth_client(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &str,
		id: Uuid,
	) -> StoreResult<()> {
		self.store.create_oauth_client(outside, tenant, id).await
	}
	async fn add_version(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &str,
		resource: &str,
		key: &secrecy::SecretString,
	) -> StoreResult<String> {
		let version = self
			.store
			.add_version(outside, tenant, resource, key)
			.await?;
		self.writing.notify_one();
		drop(self.gate.lock().await);
		Ok(version)
	}
	async fn versions(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		tenant: &str,
		resource: &str,
	) -> StoreResult<Vec<String>> {
		self.store.versions(outside, tenant, resource).await
	}
	async fn disable(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &str,
		version: &str,
	) -> StoreResult<()> {
		self.store.disable(outside, tenant, version).await
	}
	async fn destroy(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		tenant: &str,
		version: &str,
	) -> StoreResult<()> {
		self.store.destroy(outside, tenant, version).await
	}
	async fn delete(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &str,
		resource: &str,
	) -> StoreResult<()> {
		self.store.delete(outside, tenant, resource).await
	}
}

/// A Store outside the database: it takes whatever arrives.
#[derive(Default)]
struct Remote(
	std::sync::Mutex<std::collections::BTreeMap<String, Vec<String>>>,
	/// Names it refuses to delete.
	std::sync::Mutex<std::collections::BTreeSet<String>>,
);
#[async_trait::async_trait]
impl Store for Remote {
	fn resource(&self, id: Uuid) -> String {
		format!("remote/{id}")
	}
	fn oauth_client_resource(&self, id: Uuid) -> String {
		self.resource(id)
	}
	async fn create(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_: &str,
		id: Uuid,
	) -> StoreResult<()> {
		self.0.lock().unwrap().entry(self.resource(id)).or_default();
		Ok(())
	}
	async fn create_oauth_client(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		tenant: &str,
		id: Uuid,
	) -> StoreResult<()> {
		aidash_server::database::test_root(async |outside| self.create(outside, tenant, id).await)
			.await
	}
	async fn add_version(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_: &str,
		resource: &str,
		key: &secrecy::SecretString,
	) -> StoreResult<String> {
		let mut held = self.0.lock().unwrap();
		let versions = held.get_mut(resource).unwrap();
		versions.push(key.expose_secret().to_owned());
		Ok(format!("{resource}/versions/{}", versions.len()))
	}
	async fn versions(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_: &str,
		resource: &str,
	) -> StoreResult<Vec<String>> {
		let held = self.0.lock().unwrap();
		let count = held.get(resource).map_or(0, Vec::len);
		Ok((1..=count)
			.map(|n| format!("{resource}/versions/{n}"))
			.collect())
	}
	async fn disable(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_: &str,
		_: &str,
	) -> StoreResult<()> {
		Ok(())
	}
	async fn destroy(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_: &str,
		_: &str,
	) -> StoreResult<()> {
		Ok(())
	}
	async fn delete(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_: &str,
		resource: &str,
	) -> StoreResult<()> {
		if self.1.lock().unwrap().contains(resource) {
			return Err(aidash_application::Error::Unavailable("refused".into()));
		}
		self.0.lock().unwrap().remove(resource);
		Ok(())
	}
}

/// A write sent before a deletion can arrive after it. The name of the deleted
/// secret stays on record, so that later writes are refused and the late one is
/// deleted, however often it happens.
#[rstest]
#[timeout(Duration::from_secs(600))]
#[tokio::test]
async fn a_write_that_arrives_after_a_deletion_is_swept(#[future] endpoint: EndpointFixture) {
	let f = endpoint.await;
	let remote = Arc::new(Remote::default());
	let store = RetiringStore::new(f.runtime.store.control_pool.clone(), remote.clone());
	let sweep = async || {
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			store.sweep_retired(outside).await
		}))
		.await
		.unwrap()
	};
	let id = Uuid::now_v7();
	let resource = store.oauth_client_resource(id);
	test_root(async |outside| store.create_oauth_client(outside, "alpha", id).await)
		.await
		.unwrap();
	aidash_server::database::test_root(async |outside| {
		store
			.add_version(outside, "alpha", &resource, &"first-client-secret".into())
			.await
	})
	.await
	.unwrap();
	aidash_server::database::test_root(async |outside| {
		store.delete(outside, "alpha", &resource).await
	})
	.await
	.unwrap();
	assert!(remote.0.lock().unwrap().is_empty());

	for refused in [
		test_root(async |outside| store.create_oauth_client(outside, "alpha", id).await).await,
		aidash_server::database::test_root(async |outside| {
			store
				.add_version(outside, "alpha", &resource, &"late-client-secret".into())
				.await
		})
		.await
		.map(drop),
	] {
		assert!(
			matches!(refused, Err(aidash_application::Error::Conflict(_))),
			"{refused:?}"
		);
	}
	for _ in 0..2 {
		test_root(async |outside| remote.create_oauth_client(outside, "alpha", id).await)
			.await
			.unwrap();
		aidash_server::database::test_root(async |outside| {
			remote
				.add_version(outside, "alpha", &resource, &"late-client-secret".into())
				.await
		})
		.await
		.unwrap();
		assert_eq!(sweep().await, 0);
		assert_eq!(
			remote.0.lock().unwrap().len(),
			1,
			"the sweep waits its turn"
		);
		sqlx::query("UPDATE retired_secret_names SET sweep_at = clock_timestamp()")
			.execute(f.runtime.store.pool.fixture_driver())
			.await
			.unwrap();
		assert_eq!(sweep().await, 0);
		assert!(remote.0.lock().unwrap().is_empty());
	}
}

/// More names than one pass takes cannot be deleted. The next pass goes on with
/// the names behind them.
#[rstest]
#[timeout(Duration::from_secs(600))]
#[tokio::test]
async fn names_that_cannot_be_deleted_do_not_hold_up_the_sweep(
	#[future] endpoint: EndpointFixture,
) {
	let f = endpoint.await;
	let remote = Arc::new(Remote::default());
	let store = RetiringStore::new(f.runtime.store.control_pool.clone(), remote.clone());
	let sweep = async || {
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			store.sweep_retired(outside).await
		}))
		.await
		.unwrap()
	};
	for n in 0..25 {
		let resource = store.oauth_client_resource(Uuid::now_v7());
		aidash_server::database::test_root(async |outside| {
			store.delete(outside, "alpha", &resource).await
		})
		.await
		.unwrap();
		remote.1.lock().unwrap().insert(resource.clone());
		sqlx::query("UPDATE retired_secret_names SET sweep_at = clock_timestamp() - interval '1 hour' - $1 * interval '1 second' WHERE resource = $2")
			.bind(n)
			.bind(&resource)
			.execute(f.runtime.store.pool.fixture_driver())
			.await
			.unwrap();
	}
	let last = Uuid::now_v7();
	let resource = store.oauth_client_resource(last);
	aidash_server::database::test_root(async |outside| {
		store.delete(outside, "alpha", &resource).await
	})
	.await
	.unwrap();
	sqlx::query("UPDATE retired_secret_names SET sweep_at = clock_timestamp() WHERE resource = $1")
		.bind(&resource)
		.execute(f.runtime.store.pool.fixture_driver())
		.await
		.unwrap();
	test_root(async |outside| remote.create_oauth_client(outside, "alpha", last).await)
		.await
		.unwrap();
	assert_eq!(sweep().await, 25);
	assert!(remote.0.lock().unwrap().contains_key(&resource));
	assert_eq!(sweep().await, 0);
	assert!(remote.0.lock().unwrap().is_empty());
}

#[rstest]
#[timeout(Duration::from_secs(600))]
#[tokio::test]
async fn an_interrupted_secret_change_is_finished_by_the_sweep(
	#[future] endpoint: EndpointFixture,
) {
	let mut f = endpoint.await;
	tenant_root(&f.runtime, "alpha").await;
	let store = personal_credentials::configure(&mut f.runtime).await;
	let service = personal_credentials::clients(&f.runtime);
	let mut clients = Vec::new();
	for subject in ["alice", "bob"] {
		let row = aidash_server::database::run_owner(aidash_server::database::run_root(
			async |outside| {
				let row = service
					.put(
						outside,
						"alpha",
						subject,
						None,
						input(Ownership::Me, Some("pinned-canary")),
					)
					.await?;
				service.get(outside, "alpha", subject, row.id).await
			},
		))
		.await
		.unwrap();
		clients.push(row);
	}
	let resource = |row: usize| clients[row].secret_resource.clone().unwrap();
	// Alice's change stopped between its write and its pin; Bob's deletion
	// stopped before it reached the Store.
	aidash_server::database::test_root(async |outside| {
		store
			.add_version(outside, "alpha", &resource(0), &"unpinned-canary".into())
			.await
	})
	.await
	.unwrap();
	sqlx::query("UPDATE oauth_clients SET retiring = true, pinned_version = NULL WHERE id = $1")
		.bind(clients[1].id)
		.execute(f.runtime.store.pool.fixture_driver())
		.await
		.unwrap();

	let page =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			aidash_server::apps::identity::services::oauth_clients::sweep(
				outside,
				&f.runtime.store,
				None,
			)
			.await
		}))
		.await
		.unwrap();

	assert_eq!((page.cleaned, page.failed, page.next), (2, 0, None));
	assert_eq!(
		aidash_server::database::test_root(async |outside| store
			.versions(outside, "alpha", &resource(0))
			.await)
		.await
		.unwrap(),
		[clients[0].pinned_version.clone().unwrap()]
	);
	assert!(
		aidash_server::database::test_root(async |outside| store
			.versions(outside, "alpha", &resource(1))
			.await)
		.await
		.unwrap()
		.is_empty()
	);
	let left: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM oauth_clients")
		.fetch_all(f.runtime.store.pool.fixture_driver())
		.await
		.unwrap();
	assert_eq!(left, [clients[0].id]);
}

fn input(owner: Ownership, secret: Option<&str>) -> Put {
	Put {
		provider: None,
		owner,
		issuer: "https://AUTH.example.test/issuer/".into(),
		client_id: "client-id".into(),
		client_secret: secret.map(Into::into),
		expected_revision: 0,
	}
}

#[rstest]
#[timeout(Duration::from_secs(600))]
#[tokio::test]
async fn registered_clients_are_private_issuer_bound_and_destroyed_on_retirement(
	#[future] endpoint: EndpointFixture,
) {
	let mut f = endpoint.await;
	tenant_root(&f.runtime, "alpha").await;
	tenant_root(&f.runtime, "beta").await;
	let pool = f.runtime.store.control_pool.clone();
	let store = personal_credentials::configure(&mut f.runtime).await;
	let service = Service {
		repository: Arc::new(NativeRepository { pool: pool.clone() }),
		store: Some(store.clone()),
	};
	let policy = NativeConnectionPolicy { pool };
	let unrelated = personal_credentials::seed(&f.runtime, "beta", "other").await;
	let shared =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			service
				.put(
					outside,
					"alpha",
					"admin",
					None,
					input(Ownership::Tenant, Some("shared-canary")),
				)
				.await
		}))
		.await
		.unwrap();
	let alice =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			service
				.put(
					outside,
					"alpha",
					"alice",
					None,
					input(Ownership::Me, Some("alice-canary")),
				)
				.await
		}))
		.await
		.unwrap();
	let bob =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			service
				.put(outside, "alpha", "bob", None, input(Ownership::Me, None))
				.await
		}))
		.await
		.unwrap();
	let public_row =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			service.get(outside, "alpha", "bob", bob.id).await
		}))
		.await
		.unwrap();
	assert!(public_row.secret_resource.is_none());
	assert!(public_row.pinned_version.is_none());
	let (personal, tenant) = test_root(async |outside| {
		policy
			.registered_clients(
				outside,
				"alpha",
				"alice",
				"https://AUTH.example.test/issuer/",
			)
			.await
	})
	.await
	.unwrap();
	assert_eq!(personal.unwrap().id, alice.id);
	assert_eq!(tenant.unwrap().id, shared.id);
	let (other_personal, other_tenant) = test_root(async |outside| {
		policy
			.registered_clients(outside, "beta", "alice", "https://auth.example.test/issuer")
			.await
	})
	.await
	.unwrap();
	assert!(other_personal.is_none());
	assert!(other_tenant.is_none());

	let list =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			service.list(outside, "alpha", "alice").await
		}))
		.await
		.unwrap();
	assert_eq!(list.len(), 2);
	assert!(!list.iter().any(|row| row.id == bob.id));
	let public = serde_json::to_string(&list).unwrap();
	assert!(!public.contains("canary"));
	assert!(!public.contains("secret_resource"));
	assert!(
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			service
				.delete(outside, "alpha", Some("alice"), bob.id)
				.await
		}))
		.await
		.is_err()
	);
	let row =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			service.get(outside, "alpha", "alice", alice.id).await
		}))
		.await
		.unwrap();
	let payload = aidash_server::database::test_root(async |outside| {
		f.runtime
			.store
			.provider_key_material_reader
			.as_ref()
			.unwrap()
			.read(
				outside,
				"alpha",
				row.secret_resource.as_deref().unwrap(),
				row.pinned_version.as_deref().unwrap(),
			)
			.await
	})
	.await
	.unwrap();
	assert_eq!(payload.expose_secret(), "alice-canary");
	let resource = row.secret_resource.unwrap();
	let mut rotation = input(Ownership::Me, Some("new-canary"));
	rotation.expected_revision = alice.revision;
	let rotated =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			service
				.put(outside, "alpha", "alice", Some(alice.id), rotation)
				.await
		}))
		.await
		.unwrap();
	assert_eq!(rotated.revision, alice.revision + 1);
	assert_eq!(
		aidash_server::database::test_root(async |outside| store
			.versions(outside, "alpha", &resource)
			.await)
		.await
		.unwrap()
		.len(),
		1
	);
	// The pinned version is sealed with its client_id; a new ID needs a new secret.
	let mut renamed = input(Ownership::Me, None);
	renamed.client_id = "other-client-id".into();
	renamed.expected_revision = rotated.revision;
	assert!(matches!(
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			service.put(outside, "alpha", "alice", Some(alice.id), renamed).await
		})).await,
		Err(aidash_application::Error::Conflict(message)) if message.starts_with("oauth_client_secret_required")
	));
	let mut kept = input(Ownership::Me, None);
	kept.expected_revision = rotated.revision;
	assert_eq!(
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			service
				.put(outside, "alpha", "alice", Some(alice.id), kept)
				.await
		}))
		.await
		.unwrap()
		.revision,
		rotated.revision + 1
	);
	aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
		service.retire_subject(outside, "alpha", "alice").await
	}))
	.await
	.unwrap();
	assert!(
		aidash_server::database::test_root(async |outside| store
			.versions(outside, "alpha", &resource)
			.await)
		.await
		.unwrap()
		.is_empty()
	);
	let (personal, tenant) = test_root(async |outside| {
		policy
			.registered_clients(
				outside,
				"alpha",
				"alice",
				"https://AUTH.example.test/issuer/",
			)
			.await
	})
	.await
	.unwrap();
	assert!(personal.is_none());
	assert_eq!(tenant.unwrap().id, shared.id);
	assert_eq!(
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			service.get(outside, "alpha", "bob", bob.id).await
		}))
		.await
		.unwrap()
		.id,
		bob.id
	);
	let ceiling =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			service
				.put_ceiling(
					outside,
					"alpha",
					"https://mcp.example.test/tools/",
					vec!["write".into(), "read".into(), "read".into()],
					0,
				)
				.await
		}))
		.await
		.unwrap();
	assert_eq!(ceiling.resource, "https://mcp.example.test/tools");
	assert_eq!(
		test_root(async |outside| policy
			.scope_ceiling(outside, "alpha", "https://mcp.example.test/tools")
			.await)
		.await
		.unwrap(),
		Some(vec!["read".into(), "write".into()])
	);
	assert_eq!(
		test_root(async |outside| policy
			.scope_ceiling(outside, "beta", "https://mcp.example.test/tools")
			.await)
		.await
		.unwrap(),
		None
	);
	assert!(
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			service
				.put_ceiling(outside, "alpha", &ceiling.resource, vec![], 0)
				.await
		}))
		.await
		.is_err()
	);
	let updated =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			service
				.put_ceiling(
					outside,
					"alpha",
					&ceiling.resource,
					vec!["read".into()],
					ceiling.revision,
				)
				.await
		}))
		.await
		.unwrap();
	assert_eq!(updated.revision, ceiling.revision + 1);
	assert_eq!(
		test_root(async |outside| policy
			.scope_ceiling(outside, "alpha", &ceiling.resource)
			.await)
		.await
		.unwrap(),
		Some(vec!["read".into()])
	);
	let other =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			service
				.put_ceiling(
					outside,
					"alpha",
					"https://mcp.example.test/other",
					vec!["write".into()],
					0,
				)
				.await
		}))
		.await
		.unwrap();
	aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
		service
			.delete_ceiling(outside, "alpha", &ceiling.resource)
			.await
	}))
	.await
	.unwrap();
	assert_eq!(
		test_root(async |outside| policy
			.scope_ceiling(outside, "alpha", &ceiling.resource)
			.await)
		.await
		.unwrap(),
		None
	);
	assert_eq!(
		test_root(async |outside| policy
			.scope_ceiling(outside, "alpha", &other.resource)
			.await)
		.await
		.unwrap(),
		Some(vec!["write".into()])
	);
	aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
		service.retire_tenant(outside, "alpha").await
	}))
	.await
	.unwrap();
	personal_credentials::assert_present(store.as_ref(), "beta", &unrelated, true).await;
	assert!(
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			service.list(outside, "alpha", "bob").await
		}))
		.await
		.unwrap()
		.is_empty()
	);
	assert!(
		aidash_server::database::test_root(async |outside| store
			.versions(outside, "alpha", &store.oauth_client_resource(shared.id))
			.await)
		.await
		.unwrap()
		.is_empty()
	);
}

#[rstest]
#[timeout(Duration::from_secs(600))]
#[tokio::test]
async fn oauth_client_http_checks_personal_and_tenant_actions_and_ceiling_encoding(
	#[future] endpoint: EndpointFixture,
) {
	let mut f = endpoint.await;
	f.context.set_singleton(f.runtime.clone());
	endpoint_fixtures::tenant_scope(&f.runtime.store, "alpha").await;
	endpoint_fixtures::replace_policy(&f.runtime.store, "alpha", json!({
		"tenant":"alpha", "subjects":{"alice":{"kind":"user","roles":["member"]}, "bob":{"kind":"user","roles":["member"]}},
		"roles":{"member":{}}, "policies":[{"id":"use", "effect":"allow", "subjects":{"roles":["member"]}, "actions":["secret.use"], "resources":{"kinds":["secret"]}}]
	})).await;
	let client = reqwest::Client::new();
	let authorization = aidash_server::authorization::Authorization {
		pool: f.runtime.store.pool.clone(),
	};
	let alice = test_root(async |outside| {
		authorization
			.issue_credential(outside, "alpha", "alice", 3600, "admin")
			.await
	})
	.await
	.unwrap()
	.token;
	let bob = test_root(async |outside| {
		authorization
			.issue_credential(outside, "alpha", "bob", 3600, "admin")
			.await
	})
	.await
	.unwrap()
	.token;
	let url = format!("{}/api/tenants/alpha/oauth-clients", f.server.url);
	let unavailable = client
		.put(&url)
		.bearer_auth(&alice)
		.json(&json!({"owner":"me", "issuer":"https://auth.example.test", "client_id":"personal", "client_secret":"unsupported-canary"}))
		.send()
		.await
		.unwrap();
	assert_eq!(unavailable.status(), 503);
	let store = personal_credentials::configure(&mut f.runtime).await;
	f.context.set_singleton(f.runtime.clone());
	let body = json!({"owner":"me", "issuer":"https://AUTH.example.test/", "client_id":"personal", "client_secret":"http-client-canary"});
	let result = client
		.put(&url)
		.bearer_auth(&alice)
		.json(&body)
		.send()
		.await
		.unwrap();
	assert_eq!(result.status(), 200);
	let row: serde_json::Value = result.json().await.unwrap();
	assert_eq!(row["owner"], "me");
	assert_eq!(row["issuer"], "https://AUTH.example.test/");
	let id = row["id"].as_str().unwrap();
	let service = personal_credentials::clients(&f.runtime);
	let client_id = row["id"].as_str().unwrap().parse().unwrap();
	let original =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			service.get(outside, "alpha", "alice", client_id).await
		}))
		.await
		.unwrap();
	let resource = original.secret_resource.as_deref().unwrap();
	let versions = aidash_server::database::test_root(async |outside| {
		store.versions(outside, "alpha", resource).await
	})
	.await
	.unwrap();
	for replacement in [None, Some("replacement-canary")] {
		let rejected = client.put(format!("{url}/{id}"))
			.bearer_auth(&alice)
			.json(&json!({"owner":"me", "issuer":"https://other.example.test", "client_id":"retargeted", "client_secret":replacement, "expected_revision":row["revision"]}))
			.send().await.unwrap();
		assert_eq!(rejected.status(), 409);
		assert_eq!(
			rejected.json::<serde_json::Value>().await.unwrap()["error"],
			"oauth_client_issuer_immutable"
		);
		let unchanged = aidash_server::database::run_owner(aidash_server::database::run_root(
			async |outside| service.get(outside, "alpha", "alice", client_id).await,
		))
		.await
		.unwrap();
		assert_eq!(unchanged.issuer, original.issuer);
		assert_eq!(unchanged.client_id, original.client_id);
		assert_eq!(unchanged.revision, original.revision);
		assert_eq!(unchanged.secret_resource, original.secret_resource);
		assert_eq!(unchanged.pinned_version, original.pinned_version);
		assert_eq!(
			aidash_server::database::test_root(async |outside| store
				.versions(outside, "alpha", resource)
				.await)
			.await
			.unwrap(),
			versions
		);
		let payload = aidash_server::database::test_root(async |outside| {
			f.runtime
				.store
				.provider_key_material_reader
				.as_ref()
				.unwrap()
				.read(
					outside,
					"alpha",
					resource,
					original.pinned_version.as_deref().unwrap(),
				)
				.await
		})
		.await
		.unwrap();
		assert_eq!(payload.expose_secret(), "http-client-canary");
	}
	aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
		personal_credentials::clients(&f.runtime)
			.put(
				outside,
				"alpha",
				"admin",
				None,
				input(Ownership::Tenant, None),
			)
			.await
	}))
	.await
	.unwrap();
	let list = client.get(&url).bearer_auth(&alice).send().await.unwrap();
	assert_eq!(list.status(), 200);
	let list: serde_json::Value = list.json().await.unwrap();
	assert_eq!(list.as_array().unwrap().len(), 1);
	assert_eq!(list[0]["id"], id);

	assert_eq!(
		client
			.get(format!("{url}/{id}"))
			.bearer_auth(&bob)
			.send()
			.await
			.unwrap()
			.status(),
		404
	);
	assert_eq!(
		client
			.delete(format!("{url}/{id}"))
			.bearer_auth(&bob)
			.send()
			.await
			.unwrap()
			.status(),
		404
	);
	assert_eq!(
		client
			.put(&url)
			.bearer_auth(&alice)
			.json(
				&json!({"owner":"tenant", "issuer":"https://auth.example.test", "client_id":"shared"})
			)
			.send()
			.await
			.unwrap()
			.status(),
		403
	);
	let resource = URL_SAFE_NO_PAD.encode("https://mcp.example.test");
	let ceilings = format!(
		"{}/api/tenants/alpha/connection-scope-ceilings/{resource}",
		f.server.url
	);
	assert_eq!(
		client
			.put(&ceilings)
			.bearer_auth(&alice)
			.json(&json!({"scopes":["read"]}))
			.send()
			.await
			.unwrap()
			.status(),
		403
	);
	assert_eq!(
		client
			.get(format!(
				"{}/api/tenants/alpha/connection-scope-ceilings/not_base64",
				f.server.url
			))
			.bearer_auth(&alice)
			.send()
			.await
			.unwrap()
			.status(),
		400
	);
	let secrets = format!("{}/api/tenants/alpha/secrets/api", f.server.url);
	let secret_service = f.runtime.store.tenant_secrets.as_ref().unwrap();
	for owner in [None, Some("bob")] {
		test_root(async |outside| {
			secret_service
				.put_owned(
					outside,
					"alpha",
					owner,
					"api",
					aidash_application::tenant_secrets::Put {
						expected_revision: 0,
						value: Some("other-owner-canary".into()),
						hosts: Some(vec!["api.example.test".into()]),
					},
					"fixture",
				)
				.await
		})
		.await
		.unwrap();
	}

	let result = client.put(&secrets).bearer_auth(&alice).json(&json!({"owner":"me","expected_revision":0,"value":"alice-personal-canary","hosts":["api.example.test"]})).send().await.unwrap();
	assert_eq!(result.status(), 200);
	let secret: serde_json::Value = result.json().await.unwrap();
	assert_eq!(secret["owner"], "me");
	let visible = client
		.get(format!("{}/api/tenants/alpha/secrets", f.server.url))
		.bearer_auth(&alice)
		.send()
		.await
		.unwrap();
	assert_eq!(visible.status(), 200);
	let visible: serde_json::Value = visible.json().await.unwrap();
	assert_eq!(visible.as_array().unwrap().len(), 2);
	assert!(
		visible
			.as_array()
			.unwrap()
			.iter()
			.any(|row| row["owner"] == "tenant")
	);
	assert!(
		visible
			.as_array()
			.unwrap()
			.iter()
			.any(|row| row["id"] == secret["id"])
	);

	let bob_secret = client
		.get(format!("{secrets}?owner=me"))
		.bearer_auth(&bob)
		.send()
		.await
		.unwrap();
	assert_eq!(bob_secret.status(), 200);
	let bob_secret: serde_json::Value = bob_secret.json().await.unwrap();
	assert_eq!(bob_secret["owner"], "me");
	assert_ne!(bob_secret["id"], secret["id"]);
	let shared = client
		.get(&secrets)
		.bearer_auth(&alice)
		.send()
		.await
		.unwrap();
	assert_eq!(shared.status(), 200);
	let shared: serde_json::Value = shared.json().await.unwrap();
	assert_eq!(shared["owner"], "tenant");
	assert_eq!(shared["hosts"], json!(["api.example.test"]));
	assert!(shared["fingerprint"].is_string());
	assert_ne!(shared["id"], secret["id"]);
	assert_eq!(
		client
			.delete(&secrets)
			.bearer_auth(&alice)
			.json(&json!({"expected_revision":shared["revision"]}))
			.send()
			.await
			.unwrap()
			.status(),
		403
	);
	assert_eq!(
		client
			.put(&secrets)
			.bearer_auth(&alice)
			.json(
				&json!({"expected_revision":0,"value":"shared-canary","hosts":["api.example.test"]})
			)
			.send()
			.await
			.unwrap()
			.status(),
		403
	);
	assert_eq!(
		client
			.delete(&secrets)
			.bearer_auth(&alice)
			.json(&json!({"owner":"me", "expected_revision":secret["revision"]}))
			.send()
			.await
			.unwrap()
			.status(),
		200
	);
	assert_eq!(
		client
			.delete(format!("{url}/{id}"))
			.bearer_auth(&alice)
			.send()
			.await
			.unwrap()
			.status(),
		200
	);
}

#[rstest]
#[timeout(Duration::from_secs(600))]
#[tokio::test]
async fn scoped_client_manager_uses_the_stored_issuer_for_all_record_actions(
	#[future] endpoint: EndpointFixture,
) {
	let mut f = endpoint.await;
	endpoint_fixtures::tenant_scope(&f.runtime.store, "alpha").await;
	endpoint_fixtures::replace_policy(&f.runtime.store, "alpha", json!({
		"tenant":"alpha", "subjects":{"alice":{"kind":"user","roles":["manager"]}},
		"roles":{"manager":{}}, "policies":[
			{"id":"collection", "effect":"allow", "subjects":{"roles":["manager"]}, "actions":["secret.use"], "resources":{"kinds":["secret"]}},
			{"id":"scoped-manage", "effect":"allow", "subjects":{"roles":["manager"]}, "actions":["secret.manage"], "resources":{"kinds":["secret"]},
			 "condition":{"op":"eq","left":{"source":"resource","path":"/name"},"right":{"source":"literal","value":"https://allowed.example.test"}}}
		]
	})).await;
	let store = personal_credentials::configure(&mut f.runtime).await;
	f.context.set_singleton(f.runtime.clone());
	let service = personal_credentials::clients(&f.runtime);
	let mut allowed = input(Ownership::Tenant, None);
	allowed.issuer = "https://allowed.example.test".into();
	let allowed =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			service.put(outside, "alpha", "admin", None, allowed).await
		}))
		.await
		.unwrap();
	let mut blocked = input(Ownership::Tenant, Some("blocked-client-canary"));
	blocked.issuer = "https://blocked.example.test".into();
	let blocked =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			service.put(outside, "alpha", "admin", None, blocked).await
		}))
		.await
		.unwrap();
	let original =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			service.get(outside, "alpha", "alice", blocked.id).await
		}))
		.await
		.unwrap();
	let resource = original.secret_resource.as_deref().unwrap();
	let versions = aidash_server::database::test_root(async |outside| {
		store.versions(outside, "alpha", resource).await
	})
	.await
	.unwrap();
	let authorization = aidash_server::authorization::Authorization {
		pool: f.runtime.store.pool.clone(),
	};
	let token = test_root(async |outside| {
		authorization
			.issue_credential(outside, "alpha", "alice", 3600, "admin")
			.await
	})
	.await
	.unwrap()
	.token;
	let client = reqwest::Client::new();
	let url = format!("{}/api/tenants/alpha/oauth-clients", f.server.url);
	assert_eq!(
		client
			.get(format!("{url}/{}", allowed.id))
			.bearer_auth(&token)
			.send()
			.await
			.unwrap()
			.status(),
		200
	);
	assert_eq!(
		client
			.get(format!("{url}/{}", blocked.id))
			.bearer_auth(&token)
			.send()
			.await
			.unwrap()
			.status(),
		403
	);
	let rejected = client.put(format!("{url}/{}", blocked.id)).bearer_auth(&token)
		.json(&json!({"owner":"tenant", "issuer":allowed.issuer, "client_id":"retargeted", "expected_revision":blocked.revision}))
		.send().await.unwrap();
	let put_status = rejected.status().as_u16();
	assert_eq!(
		client
			.delete(format!("{url}/{}", blocked.id))
			.bearer_auth(&token)
			.send()
			.await
			.unwrap()
			.status(),
		403
	);
	let list = client.get(&url).bearer_auth(&token).send().await.unwrap();
	assert_eq!(list.status(), 200);
	let list: serde_json::Value = list.json().await.unwrap();
	let ids: Vec<_> = list
		.as_array()
		.unwrap()
		.iter()
		.map(|row| row["id"].as_str().unwrap().to_owned())
		.collect();
	assert_eq!((put_status, ids), (403, vec![allowed.id.to_string()]));
	let unchanged =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			service.get(outside, "alpha", "alice", blocked.id).await
		}))
		.await
		.unwrap();
	assert_eq!(unchanged.issuer, original.issuer);
	assert_eq!(unchanged.client_id, original.client_id);
	assert_eq!(unchanged.revision, original.revision);
	assert_eq!(unchanged.secret_resource, original.secret_resource);
	assert_eq!(unchanged.pinned_version, original.pinned_version);
	assert_eq!(
		aidash_server::database::test_root(async |outside| store
			.versions(outside, "alpha", resource)
			.await)
		.await
		.unwrap(),
		versions
	);
	let payload = aidash_server::database::test_root(async |outside| {
		f.runtime
			.store
			.provider_key_material_reader
			.as_ref()
			.unwrap()
			.read(
				outside,
				"alpha",
				resource,
				original.pinned_version.as_deref().unwrap(),
			)
			.await
	})
	.await
	.unwrap();
	assert_eq!(payload.expose_secret(), "blocked-client-canary");
}

#[rstest]
#[timeout(Duration::from_secs(600))]
#[tokio::test]
async fn a_client_secret_write_excludes_other_changes_and_needs_the_current_authority(
	#[future] endpoint: EndpointFixture,
) {
	let mut f = endpoint.await;
	endpoint_fixtures::tenant_scope(&f.runtime.store, "alpha").await;
	let policy = |actions: &[&str]| {
		json!({
			"tenant":"alpha", "subjects":{"alice":{"kind":"user","roles":["member"]}},
			"roles":{"member":{}}, "policies":[{"id":"use", "effect":"allow", "subjects":{"roles":["member"]}, "actions":actions, "resources":{"kinds":["secret"]}}]
		})
	};
	endpoint_fixtures::replace_policy(&f.runtime.store, "alpha", policy(&["secret.use"])).await;
	let store = personal_credentials::configure(&mut f.runtime).await;
	let gate = Arc::new(tokio::sync::Mutex::new(()));
	let writing = Arc::new(tokio::sync::Notify::new());
	let credentials = f.runtime.store.provider_credentials.as_ref().unwrap();
	f.runtime.store.provider_credentials = Some(Arc::new(
		aidash_application::provider_credentials::Service {
			repository: credentials.repository.clone(),
			store: Arc::new(Gated {
				store: store.clone(),
				gate: gate.clone(),
				writing: writing.clone(),
			}),
			validator: credentials.validator.clone(),
			exchange: credentials.exchange.clone(),
			fingerprint_key: credentials.fingerprint_key.clone(),
			max_per_tenant: credentials.max_per_tenant,
			supplied_keys: credentials.supplied_keys,
		},
	));
	f.context.set_singleton(f.runtime.clone());
	let token = test_root(async |outside| {
		aidash_server::authorization::Authorization {
			pool: f.runtime.store.pool.clone(),
		}
		.issue_credential(outside, "alpha", "alice", 3600, "admin")
		.await
	})
	.await
	.unwrap()
	.token;
	let client = reqwest::Client::new();
	let url = format!("{}/api/tenants/alpha/oauth-clients", f.server.url);
	let write = |id: Option<&str>, secret: &str, revision: i64| {
		let target = id.map_or_else(|| url.clone(), |id| format!("{url}/{id}"));
		client
			.put(target)
			.bearer_auth(&token)
			.json(&json!({"owner":"me", "issuer":"https://auth.example.test", "client_id":"personal", "client_secret":secret, "expected_revision":revision}))
			.send()
	};
	let created = write(None, "first-canary", 0).await.unwrap();
	assert_eq!(created.status(), 200);
	writing.notified().await;
	let created: serde_json::Value = created.json().await.unwrap();
	let id = created["id"].as_str().unwrap().to_owned();
	let revision = created["revision"].as_i64().unwrap();
	let resource = store.oauth_client_resource(id.parse().unwrap());

	// While one change writes its secret, no other change reaches the client.
	let held = gate.clone().lock_owned().await;
	let rotation = tokio::spawn(write(Some(&id), "second-canary", revision));
	writing.notified().await;
	let refused = write(Some(&id), "third-canary", revision).await.unwrap();
	assert_eq!(refused.status(), 409);
	let deletion = client
		.delete(format!("{url}/{id}"))
		.bearer_auth(&token)
		.send()
		.await
		.unwrap();
	assert_eq!(deletion.status(), 409);
	drop(held);
	let rotated = rotation.await.unwrap().unwrap();
	assert_eq!(rotated.status(), 200);
	let revision = rotated.json::<serde_json::Value>().await.unwrap()["revision"]
		.as_i64()
		.unwrap();
	let service = personal_credentials::clients(&f.runtime);
	let read = async || {
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			service
				.get(outside, "alpha", "alice", id.parse().unwrap())
				.await
		}))
		.await
		.unwrap()
	};
	let saved = read().await;
	assert_eq!(
		aidash_server::database::test_root(async |outside| store
			.versions(outside, "alpha", &resource)
			.await)
		.await
		.unwrap(),
		vec![saved.pinned_version.clone().unwrap()],
		"the pinned version is the only one left"
	);

	// An authority that ends during the write no longer saves its secret.
	let held = gate.clone().lock_owned().await;
	let rotation = tokio::spawn(write(Some(&id), "fourth-canary", revision));
	writing.notified().await;
	endpoint_fixtures::replace_policy(&f.runtime.store, "alpha", policy(&["secret.manage"])).await;
	drop(held);
	assert_eq!(rotation.await.unwrap().unwrap().status(), 403);
	let unchanged = read().await;
	assert_eq!(unchanged.pinned_version, saved.pinned_version);
	assert_eq!(unchanged.revision, revision);
	assert_eq!(
		aidash_server::database::test_root(async |outside| store
			.versions(outside, "alpha", &resource)
			.await)
		.await
		.unwrap(),
		vec![saved.pinned_version.unwrap()],
		"the refused version is destroyed"
	);
}

struct AnyKey;
#[async_trait::async_trait]
impl aidash_application::provider_credentials::KeyValidator for AnyKey {
	async fn validate(
		&self,
		_: aidash_domain::provider_credentials::Provider,
		_: &secrecy::SecretString,
	) -> StoreResult<aidash_application::provider_credentials::Validation> {
		Ok(aidash_application::provider_credentials::Validation { warnings: vec![] })
	}
}

/// The new value reaches the Store before the record that makes it usable. An
/// authority that ends in that time does not commit the record.
#[rstest]
#[case::tenant_secret("secret.manage")]
#[case::provider_credential("provider_credential.rotate")]
#[timeout(Duration::from_secs(600))]
#[tokio::test]
async fn a_replaced_secret_needs_the_authority_it_commits_under(
	#[future] endpoint: EndpointFixture,
	#[case] action: &str,
) {
	let mut f = endpoint.await;
	endpoint_fixtures::tenant_scope(&f.runtime.store, "alpha").await;
	let policy = |actions: &[&str]| {
		json!({
			"tenant":"alpha", "subjects":{"alice":{"kind":"user","roles":["member"]}},
			"roles":{"member":{}}, "policies":[{"id":"use", "effect":"allow", "subjects":{"roles":["member"]}, "actions":actions, "resources":{"kinds":["*"]}}]
		})
	};
	let create = "provider_credential.create";
	endpoint_fixtures::replace_policy(&f.runtime.store, "alpha", policy(&[action, create])).await;
	let store = personal_credentials::configure(&mut f.runtime).await;
	let gate = Arc::new(tokio::sync::Mutex::new(()));
	let writing = Arc::new(tokio::sync::Notify::new());
	let gated = Arc::new(Gated {
		store: store.clone(),
		gate: gate.clone(),
		writing: writing.clone(),
	});
	let credentials = f.runtime.store.provider_credentials.as_ref().unwrap();
	f.runtime.store.provider_credentials = Some(Arc::new(
		aidash_application::provider_credentials::Service {
			repository: credentials.repository.clone(),
			store: gated.clone(),
			validator: Arc::new(AnyKey),
			exchange: credentials.exchange.clone(),
			fingerprint_key: credentials.fingerprint_key.clone(),
			max_per_tenant: credentials.max_per_tenant,
			supplied_keys: true,
		},
	));
	let secrets = f.runtime.store.tenant_secrets.as_ref().unwrap();
	f.runtime.store.tenant_secrets = Some(Arc::new(aidash_application::tenant_secrets::Service {
		repository: secrets.repository.clone(),
		store: gated,
		reader: secrets.reader.clone(),
		calls: secrets.calls.clone(),
		fingerprint_key: secrets.fingerprint_key.clone(),
		max_per_tenant: secrets.max_per_tenant,
	}));
	f.context.set_singleton(f.runtime.clone());
	let token = test_root(async |outside| {
		aidash_server::authorization::Authorization {
			pool: f.runtime.store.pool.clone(),
		}
		.issue_credential(outside, "alpha", "alice", 3600, "admin")
		.await
	})
	.await
	.unwrap()
	.token;
	let client = reqwest::Client::new();
	let tenant = format!("{}/api/tenants/alpha", f.server.url);
	let named = action == "secret.manage";
	let write = |id: Option<&str>, value: &str, revision: i64| {
		let request = if named {
			client
				.put(format!("{tenant}/secrets/shared-key"))
				.json(&json!({
					"expected_revision":revision, "value":value, "hosts":["api.example.test"],
				}))
		} else {
			let mut body = json!({"provider":"openrouter", "key":value});
			if let Some(id) = id {
				body["provider_credential_id"] = json!(id);
				body["expected_revision"] = json!(revision);
			}
			client
				.post(format!("{tenant}/provider-credentials"))
				.json(&body)
		};
		request.bearer_auth(&token).send()
	};
	let created = write(None, "first-replaced-secret-canary", 0)
		.await
		.unwrap();
	assert_eq!(created.status(), 200);
	writing.notified().await;
	let created: serde_json::Value = created.json().await.unwrap();
	let metadata = if named {
		&created
	} else {
		&created["provider_credential"]
	};
	let (id, revision) = (
		metadata["id"].as_str().unwrap().to_owned(),
		metadata["revision"].as_i64().unwrap(),
	);
	let resource = if named {
		store.secret_resource(id.parse().unwrap())
	} else {
		store.resource(id.parse().unwrap())
	};
	let versions = aidash_server::database::test_root(async |outside| {
		store.versions(outside, "alpha", &resource).await
	})
	.await
	.unwrap();

	let held = gate.clone().lock_owned().await;
	let replacement = tokio::spawn(write(Some(&id), "second-replaced-secret-canary", revision));
	writing.notified().await;
	endpoint_fixtures::replace_policy(&f.runtime.store, "alpha", policy(&["secret.use"])).await;
	drop(held);
	assert_eq!(replacement.await.unwrap().unwrap().status(), 403);

	assert_eq!(
		aidash_server::database::test_root(async |outside| store
			.versions(outside, "alpha", &resource)
			.await)
		.await
		.unwrap(),
		versions,
		"the refused version is destroyed"
	);
	endpoint_fixtures::replace_policy(&f.runtime.store, "alpha", policy(&[action, create])).await;
	let accepted = write(Some(&id), "third-replaced-secret-canary", revision)
		.await
		.unwrap();
	assert_eq!(
		accepted.status(),
		200,
		"the refused change kept the revision"
	);
}
