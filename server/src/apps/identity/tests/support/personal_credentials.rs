//! Shared lifecycle fixture: real encrypted Store and application services.
use aidash_application::{
	oauth_clients::{Put, Service},
	provider_credentials::Store,
	tenant_secrets::{Ownership, Put as SecretPut},
};
use aidash_server::database::test_root;
use aidash_server::{
	database::{run_owner, run_root},
	federation::Federation,
};
use serde_json::json;
use std::sync::Arc;

pub async fn configure(f: &mut Federation) -> Arc<dyn Store> {
	let directory = tempfile::tempdir().unwrap();
	let master = directory.path().join("master");
	let fingerprint = directory.path().join("fingerprint");
	std::fs::write(&master, "66".repeat(32)).unwrap();
	std::fs::write(&fingerprint, "personal-secret-fixture-fingerprint-key").unwrap();
	let settings = serde_json::from_value(json!({"fingerprint_key":{"file":fingerprint}, "store":{"kind":"postgres", "master_key":{"file":master}}})).unwrap();
	test_root(async |outside| {
		aidash_server::bootstrap::configure_provider_credentials(outside, &mut f.store, &settings)
			.await
	})
	.await
	.unwrap();
	aidash_server::bootstrap::configure_tenant_secrets(
		&mut f.store,
		&settings,
		aidash_server::bootstrap::ProcessRole::Server,
	)
	.unwrap();
	f.store.provider_credentials.as_ref().unwrap().store.clone()
}
pub fn clients(f: &Federation) -> Service {
	Service {
		repository: Arc::new(
			aidash_server::apps::identity::repositories::oauth_clients::NativeRepository {
				pool: f.store.control_pool.clone(),
			},
		),
		store: f
			.store
			.provider_credentials
			.as_ref()
			.map(|credentials| credentials.store.clone()),
	}
}
pub struct Contents {
	pub secret_resource: String,
	pub client_resource: String,
}
pub async fn seed(f: &Federation, tenant: &str, subject: &str) -> Contents {
	let secrets = f.store.tenant_secrets.as_ref().unwrap();
	let secret = test_root(async |outside| {
		secrets
			.put_owned(
				outside,
				tenant,
				Some(subject),
				"personal-api",
				SecretPut {
					expected_revision: 0,
					value: Some("personal-lifecycle-canary".into()),
					hosts: Some(vec!["api.example.test".into()]),
				},
				subject,
			)
			.await
	})
	.await
	.unwrap();
	let service = clients(f);
	let client = run_owner(run_root(async |outside| {
		service
			.put(
				outside,
				tenant,
				subject,
				None,
				Put {
					owner: Ownership::Me,
					issuer: "https://auth.example.test".into(),
					provider: None,
					client_id: "client".into(),
					client_secret: Some("client-lifecycle-canary".into()),
					expected_revision: 0,
				},
			)
			.await
	}))
	.await
	.unwrap();
	let store = &f.store.provider_credentials.as_ref().unwrap().store;
	Contents {
		secret_resource: store.secret_resource(secret.id),
		client_resource: store.oauth_client_resource(client.id),
	}
}
pub async fn assert_present(store: &dyn Store, tenant: &str, contents: &Contents, present: bool) {
	assert_eq!(
		!aidash_server::database::test_root(async |outside| store
			.versions(outside, tenant, &contents.secret_resource)
			.await)
		.await
		.unwrap()
		.is_empty(),
		present,
		"personal secret versions"
	);
	assert_eq!(
		!aidash_server::database::test_root(async |outside| store
			.versions(outside, tenant, &contents.client_resource)
			.await)
		.await
		.unwrap()
		.is_empty(),
		present,
		"OAuth Client secret versions"
	);
}
