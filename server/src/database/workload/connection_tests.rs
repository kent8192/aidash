//! Workload connection checks use a local metadata endpoint and a disposable PostgreSQL.
use super::*;
use crate::database::test_database::{DatabaseFixture, database};
use aidash_test_infra::isolated::isolated_process;
use reinhardt_test::msw::{MockResponse, MockServiceWorker, rest};
use rstest::rstest;
use serde_json::json;
use std::sync::atomic::{AtomicUsize, Ordering};

#[tokio::test]
async fn iam_reuses_one_metadata_response_across_clients_and_only_caches_usable_refreshes() {
	const PATH: &str = "/computeMetadata/v1/instance/service-accounts/default/token";
	const DATABASE: &str = "postgres://aidash-server%40proj.iam@localhost:5432/aidash";
	// The process-wide credential cache must never affect the service or other tests.
	if std::env::var("AIDASH_TEST_CHILD").ok().as_deref() != std::thread::current().name() {
		let server = MockServiceWorker::new();
		server.start().await;
		let count = AtomicUsize::new(0);
		server.handle(rest::get(PATH).respond_with(move |_| {
			match count.fetch_add(1, Ordering::SeqCst) {
				0 => MockResponse::json(json!({"access_token":"first","expires_in":1200})),
				1 => MockResponse::json(json!({"error":"busy"})).with_status(503),
				2 => MockResponse::json(json!({"expires_in":900})),
				3 => MockResponse::json(json!({"access_token":"","expires_in":900})),
				4 => MockResponse::json(json!({"access_token":"expired","expires_in":0})),
				_ => MockResponse::json(json!({"access_token":"renewed","expires_in":600})),
			}
		}));
		let url = server.url();
		let host = url.strip_prefix("http://").unwrap().trim_end_matches('/');
		assert!(
			!isolated_process(&[
				("GCE_METADATA_HOST", host),
				("REINHARDT_WORKLOAD__DATABASE_AUTH_MODE", "cloud_sql_iam"),
				(
					"REINHARDT_WORKLOAD__EXPECTED_DATABASE_ROLE",
					"aidash_server"
				),
			])
			.await
		);
		let calls = server.calls_to(PATH).all();
		assert_eq!(calls.len(), 6);
		assert!(
			calls
				.iter()
				.all(|request| request.headers["metadata-flavor"] == "Google")
		);
		return;
	}
	let options = options_with_credentials(DATABASE).await.unwrap();
	let refreshed = refresh_options_credentials(&options).await.unwrap();
	let auth = session_auth_for_options(&refreshed, &current_auth_policy().unwrap()).unwrap();
	assert_eq!(auth.expected_user, "aidash-server@proj.iam");
	assert_eq!(auth.expected_role.as_deref(), Some("aidash_server"));
	let current = authenticated_url(DATABASE).await.unwrap();
	assert_eq!(
		reqwest::Url::parse(&current).unwrap().password(),
		Some("first")
	);
	for cause in [
		"503",
		"invalid Cloud SQL IAM token response",
		"unusable",
		"unusable",
	] {
		let Err(Error::Internal(message)) = fetch_cloud_sql_iam_token(true).await else {
			panic!("the invalid metadata response should be rejected");
		};
		assert!(message.contains(cause), "{message}");
		assert_eq!(fetch_cloud_sql_iam_token(false).await.unwrap().0, "first");
	}
	assert_eq!(
		fetch_cloud_sql_iam_token(true).await.unwrap(),
		("renewed".into(), 600)
	);
	let next = authenticated_url(DATABASE).await.unwrap();
	assert_eq!(
		reqwest::Url::parse(&next).unwrap().password(),
		Some("renewed")
	);
}

#[tokio::test]
async fn metadata_host_is_an_authority_and_cannot_override_the_token_path() {
	if isolated_process(&[("GCE_METADATA_HOST", "localhost/another-path")]).await {
		assert!(
			matches!(metadata_token_endpoint(),Err(Error::Invalid(message)) if message.contains("GCE_METADATA_HOST"))
		);
	}
}

#[rstest]
#[tokio::test]
async fn a_live_local_session_must_match_its_configured_login_and_authentication_mode(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	assert!(reachable(&db.url).await.unwrap());
	let options = options_with_credentials(&db.url).await.unwrap();
	let mut conn = PgConnection::connect_with(&options).await.unwrap();
	let policy = WorkloadAuthPolicy {
		mode: DatabaseAuthMode::Local,
		expected_role: None,
	};
	let local = session_auth_for_options(&options, &policy).unwrap();
	check_with_auth(&mut conn, &local).await.unwrap();
	let different = CheckedSessionAuth {
		expected_user: "other".into(),
		..local.clone()
	};
	let certificate = CheckedSessionAuth {
		mode: DatabaseAuthMode::WorkloadCertificate,
		..local.clone()
	};
	// The fixture's sessions authenticate with one, whichever mode opened them.
	check_with_auth(&mut conn, &certificate).await.unwrap();
	let iam = CheckedSessionAuth {
		mode: DatabaseAuthMode::CloudSqlIam,
		..local.clone()
	};
	let expected_role = CheckedSessionAuth {
		expected_role: Some(local.expected_user.clone()),
		..iam.clone()
	};
	for (policy, reason) in [
		(different, "local session principal"),
		(iam, "missing its expected"),
		(expected_role, "Cloud SQL IAM database principal"),
	] {
		let error = check_with_auth(&mut conn, &policy).await.unwrap_err();
		assert!(
			matches!(&error,sqlx::Error::Protocol(message) if message.contains(reason)),
			"{error}"
		);
	}
	let unspecified = CheckedSessionAuth {
		expected_user: String::new(),
		..local
	};
	check_with_auth(&mut conn, &unspecified).await.unwrap();
	conn.close().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn backend_lifetime_has_one_stable_cutoff_inside_the_jitter_window(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let mut conn = PgConnection::connect(&db.url).await.unwrap();
	let (mut young, mut old) = (2399, 3300);
	assert!(
		reusable(&mut conn, Duration::from_secs(young))
			.await
			.unwrap()
	);
	assert!(!reusable(&mut conn, Duration::from_secs(old)).await.unwrap());
	while young + 1 < old {
		let age = (young + old) / 2;
		if reusable(&mut conn, Duration::from_secs(age)).await.unwrap() {
			young = age;
		} else {
			old = age;
		}
	}
	assert!(
		reusable(&mut conn, Duration::from_secs(young))
			.await
			.unwrap()
	);
	assert!(!reusable(&mut conn, Duration::from_secs(old)).await.unwrap());
	conn.close().await.unwrap();
}
