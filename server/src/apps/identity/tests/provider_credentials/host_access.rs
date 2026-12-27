use super::*;

#[rstest]
#[tokio::test]
async fn host_key_rotation_preserves_the_active_binding(#[future(awt)] endpoint: EndpointFixture) {
	use aidash_application::provider_access::KeyMaterialReader;
	use aidash_server::apps::identity::services::provider_credential_command::store_key_for_test;

	let f = endpoint;
	roots(&f).await;
	let store = postgres_store(&f, &"74".repeat(32), vec![]).await;
	let mut service = real_service(&f, store.clone());
	service.supplied_keys = true;
	let write = async |target, key: &str| {
		aidash_server::database::test_root(async |outside| {
			store_key_for_test(
				outside,
				&service,
				"alpha",
				Provider::Openrouter,
				target,
				key.to_owned().into(),
			)
			.await
		})
		.await
	};
	let first = Uuid::now_v7();
	let second = Uuid::now_v7();
	for (id, key, bound) in [
		(first, "fixture-host-first", true),
		(second, "fixture-host-second", false),
	] {
		let output = write(Target::Connect { id }, key).await.unwrap();
		let row = &output["provider_credential"];
		assert_eq!(row["id"], json!(id));
		assert_eq!(row["tenant"], "alpha");
		assert_eq!(row["key_origin"], "host_access");
		assert_eq!(row["key_settings_url"], Value::Null);
		assert_eq!(output["bound"], bound);
		assert!(!output.to_string().contains(key));
		let expected_revision = row["revision"].as_i64().unwrap();
		let target = Target::Reconnect {
			id,
			expected_revision,
		};
		let rotated = write(target, &format!("{key}-rotated")).await.unwrap();
		assert_eq!(
			rotated["provider_credential"]["revision"],
			expected_revision + 1
		);
		assert_eq!(rotated["provider_credential"]["last4"], "ated");
		assert_eq!(rotated["bound"], bound);
		assert!(matches!(
			write(target, "fixture-stale-change").await,
			Err(aidash_server::Error::Conflict(_))
		));
		let row = service.repository.get("alpha", id).await.unwrap();
		assert!(row.key_digest.is_none());
		let pinned = aidash_server::database::test_root(async |outside| {
			store
				.read(
					outside,
					"alpha",
					&row.secret_resource,
					row.pinned_version.as_deref().unwrap(),
				)
				.await
		})
		.await
		.unwrap();
		assert_eq!(pinned.expose_secret(), format!("{key}-rotated"));
	}
	let bindings = service.repository.bindings("alpha").await.unwrap();
	assert_eq!(bindings.len(), 1);
	assert_eq!(bindings[0].provider_credential_id, Some(first));
}

#[rstest]
#[tokio::test]
async fn manage_store_provider_credential_requires_key_material_on_stdin(
	#[future] endpoint: EndpointFixture,
) {
	let case = ManageCase::new("store provider credential without input");
	let f = case.stage("endpoint fixture", endpoint).await;
	roots(&f).await;
	let dir = tempfile::tempdir().unwrap();
	recovery_settings(&f, dir.path(), &"74".repeat(32));
	let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_manage"));
	command
		.args([
			"store-provider-credential",
			"--tenant",
			"alpha",
			"--provider",
			"openrouter",
		])
		.env("DATABASE_URL", &f.database.url)
		.env("REINHARDT_SETTINGS_DIR", dir.path())
		.env("REINHARDT_ENV", "local");
	let output = case.output("empty stdin", &mut command).await;
	assert!(!output.status.success());
	let diagnostics = format!(
		"{}{}",
		String::from_utf8_lossy(&output.stdout),
		String::from_utf8_lossy(&output.stderr)
	);
	assert!(
		diagnostics.contains("invalid Provider Credential Key Material"),
		"{diagnostics}"
	);
	let count: i64 =
		sqlx::query_scalar("SELECT count(*) FROM provider_credentials WHERE tenant = 'alpha'")
			.fetch_one(f.runtime.store.pool.fixture_driver())
			.await
			.unwrap();
	assert_eq!(count, 0);
}
