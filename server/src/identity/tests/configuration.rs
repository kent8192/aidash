//! The keys that a Deployment gives to its Secret Store in files.
use super::*;

const FINGERPRINT: &str = "one fingerprint key for every master key";

/// The files that an operator mounts. An editor left a line break at the end of each.
fn mounted() -> tempfile::TempDir {
	let root = tempfile::tempdir().unwrap();
	for (name, text) in [
		("old", "11".repeat(32)),
		("new", "22".repeat(32)),
		("fingerprint", FINGERPRINT.to_owned()),
		("short", "too short".to_owned()),
	] {
		std::fs::write(root.path().join(name), format!("{text}\n")).unwrap();
	}
	root
}

#[tokio::test]
async fn a_new_master_key_seals_from_now_on_and_the_retired_one_still_opens() {
	let (_db, store, ws, _) = crate::testing::workspace().await;
	let root = tokio::task::spawn_blocking(mounted).await.unwrap();
	let file = |name: &str| json!({"file": root.path().join(name)});
	let mut former = store.clone();
	let settings = json!({
		"fingerprint_key": file("fingerprint"),
		"store": {"kind": "postgres", "master_key": file("old")},
	});
	configure_store(&mut former, Some(&settings), None).unwrap();
	let mut rotated = store.clone();
	let settings = json!({
		"fingerprint_key": file("fingerprint"),
		"store": {
			"kind": "postgres",
			"master_key": file("new"),
			"retired_master_keys": [file("old")],
		},
	});
	configure_store(&mut rotated, Some(&settings), None).unwrap();
	test_root(async |outside| {
		let tenant = tenant_of(&store, outside, ws).await;
		let value = SecretString::from("a-key");
		let before = seal(&former, tenant, "test", 1, &value).unwrap();
		let after = seal(&rotated, tenant, "test", 2, &value).unwrap();
		assert_ne!(before.key_id, after.key_id);
		for sealed in [&before, &after] {
			assert_eq!(open(&rotated, sealed).unwrap().expose_secret(), "a-key");
		}
		assert_eq!(open(&former, &before).unwrap().expose_secret(), "a-key");
		assert!(open(&former, &after).is_err());
		// People still recognise a Secret that they gave before the rotation.
		let known = former.identity.fingerprint(tenant, &value).unwrap();
		assert_eq!(rotated.identity.fingerprint(tenant, &value).unwrap(), known);
		assert_ne!(store.identity.fingerprint(tenant, &value).unwrap(), known);

		// The database knows the old key, so whoever has it may bring in a new one.
		crypto::register(&rotated, outside).await.unwrap();
		let mut only_new = store.clone();
		let settings = json!({"store": {"kind": "postgres", "master_key": file("new")}});
		configure_store(&mut only_new, Some(&settings), None).unwrap();
		crypto::register(&only_new, outside).await.unwrap();
	})
	.await;
}

#[tokio::test]
async fn a_key_that_is_missing_or_weak_leaves_the_store_as_it_was() {
	let (_db, store, _, _) = crate::testing::workspace().await;
	let root = tokio::task::spawn_blocking(mounted).await.unwrap();
	let file = |name: &str| json!({"file": root.path().join(name)});
	let keyed = |key: Value| json!({"store": {"kind": "postgres", "master_key": key}});
	for (settings, status) in [
		(keyed(file("no-such-file")), 503),
		(
			keyed(json!({"env": "AIDASH_TEST_KEY_THAT_NOBODY_SETS"})),
			503,
		),
		(keyed(json!({})), 503),
		(json!({"fingerprint_key": file("short")}), 422),
	] {
		let mut changed = store.clone();
		let Err(refused) = configure_store(&mut changed, Some(&settings), None) else {
			panic!("{settings} was accepted")
		};
		assert_eq!(refused.http_response().status.as_u16(), status);
		assert_eq!(
			changed.identity.signing_key().unwrap(),
			store.identity.signing_key().unwrap()
		);
	}
	let mut changed = store.clone();
	let settings = json!({"store": {"kind": "a-kind-of-tomorrow"}});
	let refused = configure_store(&mut changed, Some(&settings), None);
	assert!(matches!(
		app::Error::from(refused.unwrap_err()),
		app::Error::ConnectionStoreUnavailable
	));
	assert!(
		configure_store(&mut changed, None, Some("too short".into())).is_err(),
		"the environment is held to the same length"
	);
}
