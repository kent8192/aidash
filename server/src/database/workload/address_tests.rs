//! Which database addresses each mode accepts, and what an unanswered one means to a process.
use super::*;
use crate::{
	config::settings::{Core, ProjectSettings, WorkloadSettings},
	database::test_database::{DatabaseFixture, database, with_login},
};
use aidash_test_infra::{isolated::isolated_process, postgres::database_admin_url};
use reinhardt_test::msw::{MockResponse, MockServiceWorker, rest};
use rstest::rstest;
use serde_json::json;
use sqlx::ConnectOptions as _;

const CERTIFICATES: &str = "PostgreSQL requires certificate authentication with verify-full";

#[rstest]
#[case::another_database(
	"mysql://aidash@localhost/aidash",
	None,
	Err("invalid local PostgreSQL")
)]
#[case::a_fragment(
	"postgres://aidash@localhost/aidash#x",
	None,
	Err("invalid local PostgreSQL")
)]
#[case::no_address("localhost", None, Err("invalid local PostgreSQL"))]
#[case::a_role_aidash_does_not_have(
	"postgres://aidash@localhost/aidash",
	Some("postgres"),
	Err("unknown Aidash database role 'postgres'")
)]
#[case::a_known_role(
	"postgres://aidash@localhost/aidash",
	Some("aidash_worker"),
	Ok("postgres://aidash@localhost/aidash")
)]
fn a_local_address_names_postgresql_and_a_known_role(
	#[case] url: &str,
	#[case] role: Option<&str>,
	#[case] expected: std::result::Result<&str, &str>,
) {
	let verified = verified_url_for(url, DatabaseAuthMode::Local, role);
	match expected {
		Ok(address) => assert_eq!(verified.unwrap(), address),
		Err(reason) => {
			let refused = verified.unwrap_err();
			assert!(refused.to_string().contains(reason), "{refused}");
		}
	}
}

/// The three files are renewed together in one directory, so an address may move the
/// directory and nothing else.
#[rstest]
#[case::twice("sslcert=/a/tls.crt&sslcert=/b/tls.crt&sslrootcert=/a/ca.pem&sslkey=/a/tls.key")]
#[case::without_a_certificate("sslrootcert=/a/ca.pem")]
#[case::without_a_key("sslcert=/a/tls.crt&sslrootcert=/a/ca.pem")]
#[case::relative("sslcert=a/tls.crt&sslrootcert=a/ca.pem&sslkey=a/tls.key")]
#[case::another_name("sslcert=/a/tls.crt&sslrootcert=/a/ca.pem&sslkey=/a/server.key")]
#[case::another_directory("sslcert=/a/tls.crt&sslrootcert=/b/ca.pem&sslkey=/a/tls.key")]
fn a_certificate_address_names_the_files_of_one_directory(#[case] files: &str) {
	let url = format!("postgres://aidash_server@database/aidash?{files}");
	let refused = verified_url_for(&url, DatabaseAuthMode::WorkloadCertificate, None).unwrap_err();
	assert!(
		matches!(&refused, Error::Invalid(reason) if reason == CERTIFICATES),
		"{refused}"
	);
}

#[test]
fn a_certificate_directory_of_its_own_is_kept_and_has_to_hold_a_certificate() {
	// Arrange
	let directory = tempfile::tempdir().unwrap();
	let file = |name: &str| directory.path().join(name).to_string_lossy().into_owned();
	let files = [
		("sslrootcert", file("ca.pem")),
		("sslcert", file("tls.crt")),
		("sslkey", file("tls.key")),
	];
	let mut url = reqwest::Url::parse("postgres://aidash_server@database/aidash").unwrap();
	url.query_pairs_mut().extend_pairs(&files);

	// Act
	let verified =
		verified_url_for(url.as_str(), DatabaseAuthMode::WorkloadCertificate, None).unwrap();
	let missing = options_for(url.as_str(), DatabaseAuthMode::WorkloadCertificate, None);

	// Assert
	let verified = reqwest::Url::parse(&verified).unwrap();
	for (parameter, path) in &files {
		assert!(
			verified
				.query_pairs()
				.any(|(key, value)| key == *parameter && value == path.as_str()),
			"{verified}"
		);
	}
	let missing = missing.expect_err("no certificate to present");
	assert!(
		matches!(&missing, Error::Io(error) if error.kind() == std::io::ErrorKind::NotFound),
		"{missing}"
	);
}

#[rstest]
#[case::none(&[], false)]
#[case::another_name(&["reports"], false)]
#[case::a_second_one(&["default", "reports"], false)]
#[case::its_own(&["default"], true)]
fn a_process_works_on_one_database(#[case] names: &[&str], #[case] accepted: bool) {
	let settings = ProjectSettings {
		core: Core {
			databases: names
				.iter()
				.map(|name| ((*name).to_owned(), "postgres://localhost/aidash".to_owned()))
				.collect(),
		},
		workload: WorkloadSettings {
			issuer_file: String::new(),
			database_auth_mode: DatabaseAuthMode::Local,
		},
		kubernetes: aidash_integrations::kubernetes::Settings {
			endpoint: String::new(),
			namespace: String::new(),
			release: String::new(),
			ca_file: String::new(),
			token_file: String::new(),
		},
	};
	assert_eq!(require_single_database(&settings).is_ok(), accepted);
}

/// The issuer and the migration Job wait for a database that has still to be made ready.
/// A login that PostgreSQL turns down never becomes ready, so waiting would hide it.
#[rstest]
#[tokio::test]
async fn a_process_waits_for_a_database_to_be_made_and_not_for_a_wrong_login(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	for (url, missing) in [
		(database_admin_url(&db.url, "aidash_missing"), "database"),
		(with_login(&db.url, "scoped_fixture"), "role"),
	] {
		assert!(!reachable(&url).await.unwrap(), "a missing {missing}");
	}

	// The certificate of the server does not make it a Worker.
	let mut url = reqwest::Url::parse(&db.url).unwrap();
	url.set_username("aidash_worker").unwrap();
	let refused = reachable(url.as_str()).await.unwrap_err();
	assert!(refused.has_database_code("28000"), "{refused}");
}

/// An access token ends before a process does. New connections of a pool need the next one.
#[tokio::test]
async fn a_pool_gets_the_next_access_token_before_its_own_expires() {
	const PATH: &str = "/computeMetadata/v1/instance/service-accounts/default/token";
	const DATABASE: &str =
		"postgres://aidash-server%40proj.iam@localhost:5432/aidash?application_name=server";
	// The token cache belongs to the process, so other tests must not share it.
	if std::env::var("AIDASH_TEST_CHILD").ok().as_deref() != std::thread::current().name() {
		let server = MockServiceWorker::new();
		server.start().await;
		server.handle(rest::get(PATH).respond_with(|_| {
			MockResponse::json(json!({"access_token":"fresh","expires_in":3600}))
		}));
		let url = server.url();
		let host = url.strip_prefix("http://").unwrap().trim_end_matches('/');
		assert!(!isolated_process(&[("GCE_METADATA_HOST", host)]).await);
		// The pool that uses certificates asked for none.
		assert_eq!(server.calls_to(PATH).all().len(), 1);
		return;
	}
	// Arrange
	let options: PgConnectOptions = DATABASE.parse().unwrap();
	let pool = || {
		sqlx::postgres::PgPoolOptions::new().connect_lazy_with(options.clone().password("stale"))
	};
	let (iam, certificate) = (pool(), pool());
	let password = |pool: &sqlx::PgPool| {
		pool.connect_options()
			.to_url_lossy()
			.password()
			.map(str::to_owned)
	};
	tokio::time::pause();

	// Act
	for (pool, mode) in [
		(&certificate, DatabaseAuthMode::WorkloadCertificate),
		(&iam, DatabaseAuthMode::CloudSqlIam),
	] {
		spawn_cloud_sql_token_refresher(pool.clone(), options.clone(), mode);
	}
	// The refresher starts its wait before the clock moves on. The request itself
	// runs on the real clock.
	for _ in 0..100 {
		tokio::task::yield_now().await;
	}
	assert_eq!(password(&iam).as_deref(), Some("stale"));
	tokio::time::advance(Duration::from_secs(301)).await;
	tokio::time::resume();
	tokio::time::timeout(Duration::from_secs(10), async {
		while password(&iam).as_deref() == Some("stale") {
			tokio::task::yield_now().await;
		}
	})
	.await
	.expect("the pool gets a new token");

	// Assert: only the token changed.
	let renewed = iam.connect_options();
	assert_eq!(password(&iam).as_deref(), Some("fresh"));
	assert_eq!(renewed.get_username(), "aidash-server@proj.iam");
	assert_eq!(renewed.get_application_name(), Some("server"));
	assert_eq!(password(&certificate).as_deref(), Some("stale"));
}
