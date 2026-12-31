// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

//! Start the distribution with GCIP selected and exercise it through the HTTP dispatcher.
use super::{Browser, ORIGIN, cookie, provider, support, test_root, token};
use chrono::Utc;
use reqwest::{
	Client, StatusCode,
	header::{COOKIE, LOCATION, SET_COOKIE},
};
use serde_json::{Value, json};
use std::{net::TcpListener, time::Duration};
use tokio::process::Command;
use uuid::Uuid;

#[tokio::test]
async fn browser_bound_routes_are_reachable_on_the_enterprise_server() {
	let (fixture, url) = support::database_with_url().await;
	let temp = tempfile::tempdir().unwrap();
	let settings = temp.path().join("deployment.json");
	let config = temp.path().join("gcip.json");
	let origin = ORIGIN;
	std::fs::write(&settings, r#"{"deployment":{"offering":"dedicated"}}"#).unwrap();
	std::fs::write(
		&config,
		json!({"dashboard":{"gcip":{
			"project_id":"fixture-project","web_api_key":"public-test-key","public_origin":origin,
			"shared_pool":"pool-a"
		}}})
		.to_string(),
	)
	.unwrap();
	let brokers = temp.path().join("provider-credentials.json");
	let kid = |key| {
		format!(
			"projects/fixture/locations/us-central1/keyRings/capability/cryptoKeys/{key}/cryptoKeyVersions/1"
		)
	};
	std::fs::write(
		&brokers,
		json!({"provider_credentials":{
			"fingerprint_key":{"env":"AIDASH_PROVIDER_FINGERPRINT_KEY"},
			"store":{"kind":"secret_manager","byok_project_id":"aidash-byok-fixture","environment_id":"test"},
			"broker":{
				"endpoint":"https://broker.run.app/api/v1","issuer":"aidash-worker","audience":"test","kid":kid("capability"),
				"service_account":"aidash-test-broker@fixture.iam.gserviceaccount.com"
			},
			"tenant_secret_broker":{
				"endpoint":"https://tenant-broker.run.app","issuer":"aidash-server","audience":"test-tsec","kid":kid("tenant-secret"),
				"service_account":"aidash-test-tsec@fixture.iam.gserviceaccount.com"
			}
		}})
		.to_string(),
	)
	.unwrap();
	let addr = TcpListener::bind("127.0.0.1:0")
		.unwrap()
		.local_addr()
		.unwrap();
	let server = |endpoint: &str| {
		let mut command = Command::new(env!("CARGO_BIN_EXE_aidash"));
		command
			.arg("server")
			.env_clear()
			.envs(aidash_test_infra::process_authority::environment(
				&url,
				temp.path(),
			))
			.env("DATABASE_URL", &url)
			.env("AIDASH_DEPLOYMENT_SETTINGS", &settings)
			.env("AIDASH_GCIP_SETTINGS", &config)
			.env("AIDASH_PROVIDER_CREDENTIAL_SETTINGS", &brokers)
			.env("AIDASH_PROVIDER_FINGERPRINT_KEY", "f".repeat(32))
			.env("AIDASH_ENDPOINT", endpoint)
			.env("AIDASH_LISTEN", addr.to_string())
			.env("AIDASH_BLOB_DIR", temp.path())
			.kill_on_drop(true);
		command
	};
	// Brokers ask the server at this address before they read a credential.
	let unreachable = tokio::time::timeout(
		Duration::from_secs(30),
		server("http://aidash-server:8080").output(),
	)
	.await
	.expect("a server that its brokers cannot ask must not start")
	.unwrap();
	assert!(!unreachable.status.success());
	let error = String::from_utf8_lossy(&unreachable.stderr);
	assert!(error.contains("public HTTPS address"), "{error}");
	let mut child = server(origin).spawn().unwrap();
	let base = format!("http://{addr}");
	let client = Client::builder()
		.no_proxy()
		.redirect(reqwest::redirect::Policy::none())
		.timeout(Duration::from_secs(5))
		.build()
		.unwrap();
	tokio::time::timeout(Duration::from_secs(30), async {
		loop {
			assert_eq!(
				child.try_wait().unwrap(),
				None,
				"server exited during startup"
			);
			if client
				.get(format!("{base}/health"))
				.send()
				.await
				.is_ok_and(|r| r.status() == StatusCode::OK)
			{
				break;
			}
			tokio::time::sleep(Duration::from_millis(100)).await;
		}
	})
	.await
	.expect("startup deadline");

	let response = client
		.post(format!("{base}/auth/login"))
		.header("origin", origin)
		.form(&[("email", "worker@example.test")])
		.send()
		.await
		.unwrap();
	assert_eq!(response.status(), StatusCode::SEE_OTHER);
	let login = response.headers()[SET_COOKIE]
		.to_str()
		.unwrap()
		.split(';')
		.next()
		.unwrap();
	let location = response.headers()[LOCATION].to_str().unwrap();
	let (_, query) = location.split_once('?').unwrap();
	let url = format!("{base}/auth/gcip/transaction?{query}");
	let info = client.get(&url).header(COOKIE, login).send().await.unwrap();
	assert_eq!(info.status(), StatusCode::OK);
	assert_eq!(info.json::<Value>().await.unwrap()["pool_id"], "pool-a");
	assert_eq!(
		client.get(url).send().await.unwrap().status(),
		StatusCode::UNAUTHORIZED
	);
	let unauthenticated = client
		.get(format!("{base}/api/tenants/{}/billing", Uuid::new_v4()))
		.send()
		.await
		.unwrap();
	assert_eq!(unauthenticated.status(), StatusCode::UNAUTHORIZED);
	for token in [None, Some("fixture")] {
		let mut asked = client.post(format!("{base}/internal/broker/run-active"));
		if let Some(token) = token {
			asked = asked.bearer_auth(token);
		}
		assert_eq!(
			asked.send().await.unwrap().status(),
			StatusCode::UNAUTHORIZED
		);
	}
	// Exchange with local signing keys, then present the resulting session to the binary.
	let auth = provider(Default::default());
	let browser = Browser {
		store: &fixture.store,
		auth: &auth,
	};
	let state = query.strip_prefix("state=").unwrap();
	let jwt = token("pool-a", "Person", Utc::now().timestamp());
	let signed = test_root(async |outside| {
		browser
			.exchange(outside, state, login, &jwt, Some(origin))
			.await
			.unwrap()
	})
	.await;
	let session = cookie(&signed, "aidash-session=");
	let csrf = cookie(&signed, "aidash-csrf=");
	let csrf = csrf.strip_prefix("aidash-csrf=").unwrap();
	let list = client
		.get(format!("{base}/api/tenants"))
		.header(COOKIE, &session)
		.send()
		.await
		.unwrap()
		.error_for_status()
		.unwrap()
		.json::<Value>()
		.await
		.unwrap();
	let tenant = format!("{base}/api/tenants/{}", list[0]["id"].as_str().unwrap());
	for (url, body) in [
		(tenant.clone(), json!({"label": "Night shift"})),
		(format!("{tenant}/billing"), json!({"slot_limit": 2})),
	] {
		let change = || {
			client
				.patch(&url)
				.header(COOKIE, &session)
				.header("origin", origin)
				.json(&body)
		};
		assert_eq!(
			change().send().await.unwrap().status(),
			StatusCode::UNAUTHORIZED
		);
		let result = change()
			.header("x-aidash-csrf", csrf)
			.send()
			.await
			.unwrap()
			.error_for_status()
			.unwrap()
			.json::<Value>()
			.await
			.unwrap();
		if url.ends_with("/billing") {
			assert_eq!(result["slots"], 2);
		} else {
			assert_eq!(result["label"], "Night shift");
		}
	}
	let saved = client
		.get(format!("{tenant}/billing"))
		.header(COOKIE, &session)
		.send()
		.await
		.unwrap()
		.error_for_status()
		.unwrap()
		.json::<Value>()
		.await
		.unwrap();
	assert_eq!(saved["slots"], 2);
	child.kill().await.unwrap();
}
