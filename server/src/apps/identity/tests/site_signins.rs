//! Saved Site Sign-ins through the production repository and the encrypted
//! PostgreSQL Secret Store (ADR 0164).
#![allow(clippy::disallowed_methods)] // Disposable fixture access only.
use aidash_application::site_signins::{Service, SiteSignins};
use aidash_server::apps::identity::repositories::{
	secret_store::PostgresStore, site_signins::NativeRepository,
};
#[allow(unused_imports)]
use aidash_server_test_support::fixtures as common;
use serde_json::{Value, json};
use std::sync::Arc;

fn state(name: &str, domain: &str, value: &str) -> Value {
	json!({"cookies":[{"name":name,"value":value,"domain":domain,"path":"/","expires":-1,
		"httpOnly":true,"secure":true,"sameSite":"Lax"}],"origins":[]})
}

#[rstest::rstest]
#[tokio::test]
async fn saved_site_sign_ins_belong_to_one_person_and_tenant_and_can_be_deleted(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	// Arrange
	let (mut f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let (mut policy, alice, _) = common::bootstrap(&f, &app, "http://127.0.0.1:9").await;
	let store = Arc::new(
		aidash_server::database::test_root(async |outside| {
			PostgresStore::new(
				outside,
				f.store.control_pool.clone(),
				"11".repeat(32).into(),
				vec![],
			)
			.await
		})
		.await
		.unwrap(),
	);
	let service = Arc::new(Service {
		repository: Arc::new(NativeRepository {
			pool: f.store.control_pool.clone(),
		}),
		store: store.clone(),
		reader: Some(store),
	});
	f.store.site_signins = Some(service.clone());
	app.context.set_singleton(f.clone());
	// Act
	aidash_server::database::test_root(async |outside| {
		service
			.save(
				outside,
				"acme",
				"alice",
				None,
				&state("sid", ".example.com", "alice-secret"),
			)
			.await
	})
	.await
	.unwrap();
	aidash_server::database::test_root(async |outside| {
		service
			.save(
				outside,
				"acme",
				"bob",
				None,
				&state("sid", "example.com", "bob-secret"),
			)
			.await
	})
	.await
	.unwrap();
	let loaded = aidash_server::database::test_root(async |outside| {
		service.load(outside, "acme", "alice").await
	})
	.await
	.unwrap()
	.unwrap();
	// Assert: each person loads only their own value
	assert_eq!(loaded["cookies"][0]["value"], "alice-secret");
	let bob = aidash_server::database::test_root(async |outside| {
		service.load(outside, "acme", "bob").await
	})
	.await
	.unwrap()
	.unwrap();
	assert_eq!(bob["cookies"][0]["value"], "bob-secret");
	// Act: a second save replaces the value in place
	aidash_server::database::test_root(async |outside| {
		service
			.save(
				outside,
				"acme",
				"alice",
				Some(&loaded),
				&state("sid", ".example.com", "renewed"),
			)
			.await
	})
	.await
	.unwrap();
	let listed = service.list("acme", "alice").await.unwrap();
	let renewed = aidash_server::database::test_root(async |outside| {
		service.load(outside, "acme", "alice").await
	})
	.await
	.unwrap()
	.unwrap();
	// Assert
	assert_eq!(listed.len(), 1);
	assert_eq!(listed[0].domain, "example.com");
	assert_eq!(renewed["cookies"][0]["value"], "renewed");
	policy["subjects"]["bob"] = json!({"kind":"user"});
	policy["policies"].as_array_mut().unwrap().push(json!({
		"id":"no-purge","effect":"deny","subjects":{"ids":["bob"]},
		"actions":["connection.administer"],"resources":{"kinds":["connection"]}
	}));
	common::replace_policy(&f.store, "acme", policy).await;
	let bob = common::subject_credential(&f.store, "acme", "bob").await;
	let base = "/api/tenants/acme/site-signins";
	let mine = format!("{base}/mine");
	let send = async |token: &str, method: &str, path: &str| {
		common::request(&app, token, method, path, Value::Null).await
	};
	let (status, list) = send(&alice, "GET", &mine).await;
	assert_eq!(status, 200, "{list}");
	assert_eq!(
		list,
		json!([{"domain":"example.com","saved_at":listed[0].saved_at}])
	);
	assert_eq!(send(&bob, "DELETE", base).await.0, 403);
	assert_eq!(
		send(&alice, "DELETE", &format!("{mine}/example.com")).await,
		(200, json!({"deleted":1}))
	);
	assert_eq!(send(&alice, "GET", &mine).await, (200, json!([])));
	assert!(
		aidash_server::database::test_root(async |outside| service
			.load(outside, "acme", "alice")
			.await)
		.await
		.unwrap()
		.is_none()
	);
	assert!(
		aidash_server::database::test_root(async |outside| service
			.load(outside, "acme", "bob")
			.await)
		.await
		.unwrap()
		.is_some()
	);
	assert_eq!(
		send(&alice, "DELETE", &format!("{base}?subject=bob")).await,
		(200, json!({"deleted":1}))
	);
	assert!(
		aidash_server::database::test_root(async |outside| service
			.load(outside, "acme", "bob")
			.await)
		.await
		.unwrap()
		.is_none()
	);
	aidash_server::database::test_root(async |outside| {
		service
			.save(
				outside,
				"acme",
				"alice",
				None,
				&state("sid", "another.example", "new-secret"),
			)
			.await
	})
	.await
	.unwrap();
	assert_eq!(
		send(&alice, "DELETE", base).await,
		(200, json!({"deleted":1}))
	);
	assert!(
		aidash_server::database::test_root(async |outside| service
			.load(outside, "acme", "alice")
			.await)
		.await
		.unwrap()
		.is_none()
	);
	common::cleanup(f, &url, &schema).await;
}
