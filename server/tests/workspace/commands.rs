//! What each command of the binary needs, serves and does at a signal. `lifecycle.rs` has the
//! server itself and the migrations.
use aidash_server_test_support::WorkspaceDatabase;
use aidash_test_infra::postgres::with_login;
use rcgen::{BasicConstraints, CertificateParams, IsCa, KeyPair};
use reqwest::{Client, Response, StatusCode};
use rstest::rstest;
use serde_json::json;
use std::{net::SocketAddr, path::Path, time::Duration};
use tokio::{
	process::{Child, Command},
	time::timeout,
};

/// `aidash` with nothing of the developer's own configuration.
fn aidash(database: &str, args: &[&str]) -> Command {
	let mut command = Command::new(env!("CARGO_BIN_EXE_aidash"));
	for (key, _) in std::env::vars_os() {
		if key
			.to_str()
			.is_some_and(|name| name.starts_with("AIDASH_") || name.starts_with("REINHARDT_"))
		{
			command.env_remove(key);
		}
	}
	command
		.args(args)
		.env("DATABASE_URL", database)
		.env("REINHARDT_WORKLOAD__DATABASE_AUTH_MODE", "local")
		.env("TOKIO_WORKER_THREADS", "2")
		.kill_on_drop(true);
	command
}

fn free_address() -> SocketAddr {
	std::net::TcpListener::bind("127.0.0.1:0")
		.unwrap()
		.local_addr()
		.unwrap()
}

/// The first answer of a process that is still starting.
async fn first_answer(process: &mut Child, client: &Client, url: &str) -> Response {
	timeout(Duration::from_secs(60), async {
		loop {
			if let Some(status) = process.try_wait().unwrap() {
				panic!("the process ended before it served: {status}");
			}
			if let Ok(answer) = client.get(url).send().await {
				break answer;
			}
			tokio::task::yield_now().await;
		}
	})
	.await
	.expect("the process serves")
}

/// The worker answers its probe a moment before it handles SIGTERM. A signal in between ends it
/// like any other program, so wait until Linux lists the handler. Other systems do not show it.
async fn handles_sigterm(pid: &str) {
	const SIGTERM: u64 = 1 << (15 - 1);
	if !cfg!(target_os = "linux") {
		return tokio::time::sleep(Duration::from_secs(1)).await;
	}
	timeout(Duration::from_secs(60), async {
		loop {
			let status = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap();
			let caught = status
				.lines()
				.find_map(|line| line.strip_prefix("SigCgt:"))
				.expect("the signals that the process handles");
			if u64::from_str_radix(caught.trim(), 16).unwrap() & SIGTERM != 0 {
				break;
			}
			tokio::task::yield_now().await;
		}
	})
	.await
	.expect("the process handles SIGTERM");
}

/// The process ends by itself, and without an error, once it gets the signal.
async fn ends_at(mut process: Child, signal: &str) {
	let pid = process.id().unwrap().to_string();
	if signal == "-TERM" {
		handles_sigterm(&pid).await;
	}
	let sent = Command::new("kill").args([signal, &pid]).status().await;
	assert!(sent.unwrap().success());
	let status = timeout(Duration::from_secs(90), process.wait())
		.await
		.expect("the process ends")
		.unwrap();
	assert!(status.success(), "{status}");
}

#[rstest]
#[case::no_command(&[], "expected server, worker, preview-gateway")]
#[case::obsolete_flag(&["serve","--issuer-only"],"unsupported serve option")]
#[case::an_unknown_command(&["serv"], "expected server, worker, preview-gateway")]
#[case::roles_without_a_superuser(&["setup-roles"], "superuser URL required")]
#[case::roles_with_an_unknown_option(&["setup-roles", "--password"], "--password")]
#[case::roles_of_another_database(
	&["setup-roles", "--superuser-url", "https://db.example.com/aidash"],
	"invalid PostgreSQL database URL"
)]
#[case::a_migration_option_without_its_value(
	&["migrate", "--database"],
	"missing value for --database"
)]
#[case::an_unknown_migration_option(
	&["migrate", "--force"],
	"unsupported migrate option --force"
)]
#[case::an_issuer_without_its_file(&["issuer-only"], "issuer-only requires issuer file")]
#[case::a_lent_model_of_no_tenant(&["configurator-model", "show"], "--tenant")]
#[tokio::test]
async fn a_wrong_command_line_is_refused_before_anything_connects(
	#[case] args: &[&str],
	#[case] reason: &str,
) {
	let mut command = aidash("postgres://aidash@localhost:1/aidash", args);
	let output = timeout(Duration::from_secs(40), command.output())
		.await
		.expect("the command refuses at once")
		.unwrap();
	let error = String::from_utf8_lossy(&output.stderr);
	assert!(!output.status.success());
	assert!(error.contains(reason), "{error}");
	assert!(output.stdout.is_empty());
}

#[rstest]
#[case("clear")]
#[case("show")]
#[tokio::test]
async fn lending_refuses_an_unknown_tenant(#[case] action: &str) {
	let db = WorkspaceDatabase::new().await;
	let blobs = tempfile::tempdir().unwrap();
	let unknown = "0f6f1f0e-0000-4000-8000-000000000001";
	let output = aidash(
		&db.server_url,
		&["configurator-model", action, "--tenant", unknown],
	)
	.env("AIDASH_BLOB_DIR", blobs.path())
	.output();
	let output = timeout(Duration::from_secs(60), output)
		.await
		.expect("the command ends")
		.unwrap();
	assert!(!output.status.success());
	assert_eq!(String::from_utf8_lossy(&output.stdout), "");
	let error = String::from_utf8_lossy(&output.stderr);
	assert!(error.contains("Tenant"), "{error}");
}

/// Without a salt every call would pay for its whole prompt again, and nobody would be told.
#[tokio::test]
async fn a_worker_without_a_key_for_its_prompt_cache_does_not_start() {
	let db = WorkspaceDatabase::new().await;
	let blobs = tempfile::tempdir().unwrap();
	let output = aidash(&with_login(&db.server_url, "aidash_worker"), &["worker"])
		.env("AIDASH_BLOB_DIR", blobs.path())
		.env("AIDASH_PROBE_LISTEN", free_address().to_string())
		.output();
	let output = timeout(Duration::from_secs(60), output)
		.await
		.expect("the command ends")
		.unwrap();
	assert!(!output.status.success());
	let error = String::from_utf8_lossy(&output.stderr);
	assert!(error.contains("REINHARDT_SECRET_KEY"), "{error}");
}

/// Each process has its own login, which reads no more than the process needs. It starts with
/// that login on a migrated database, answers, and ends when Kubernetes tells it to.
#[rstest]
#[case::worker(
	"worker",
	"aidash_worker",
	"AIDASH_PROBE_LISTEN",
	"http://localhost/ready",
	StatusCode::OK
)]
#[case::egress_gateway(
	"egress-gateway",
	"aidash_egress",
	"AIDASH_EGRESS_LISTEN",
	"http://api.aidash.internal/other",
	StatusCode::FORBIDDEN
)]
#[case::preview_gateway(
	"preview-gateway",
	"aidash_preview",
	"AIDASH_PREVIEW_LISTEN",
	"http://localhost/",
	StatusCode::FORBIDDEN
)]
#[tokio::test]
async fn a_process_serves_with_its_own_login_until_it_is_told_to_end(
	#[case] name: &str,
	#[case] login: &str,
	#[case] listen: &str,
	#[case] url: &str,
	#[case] expected: StatusCode,
) {
	// Arrange
	let db = WorkspaceDatabase::new().await;
	let blobs = tempfile::tempdir().unwrap();
	let address = free_address();
	// A Pod reaches the egress gateway as its proxy. The others only look at the path.
	let client = Client::builder()
		.proxy(reqwest::Proxy::http(format!("http://{address}")).unwrap())
		.timeout(Duration::from_secs(5))
		.build()
		.unwrap();

	// Act
	let mut process = aidash(&with_login(&db.server_url, login), &[name])
		.env("AIDASH_BLOB_DIR", blobs.path())
		.env("AIDASH_ISSUER_HOST", "127.0.0.1")
		.env("REINHARDT_SECRET_KEY", "k".repeat(64))
		.env(listen, address.to_string())
		.spawn()
		.unwrap();
	let answer = first_answer(&mut process, &client, url).await;

	// Assert
	assert_eq!(answer.status(), expected);
	drop((answer, client));
	ends_at(process, "-TERM").await;
}

/// A small installation has no replica for its previews. One signal ends both listeners.
#[tokio::test]
async fn a_server_can_serve_the_previews_itself() {
	let db = WorkspaceDatabase::new().await;
	let blobs = tempfile::tempdir().unwrap();
	let (api, previews) = (free_address(), free_address());
	let client = Client::builder()
		.no_proxy()
		.timeout(Duration::from_secs(5))
		.build()
		.unwrap();
	let mut process = aidash(&db.server_url, &["server"])
		.env("AIDASH_BLOB_DIR", blobs.path())
		.env("AIDASH_LISTEN", api.to_string())
		.env("AIDASH_PREVIEW_IN_PROCESS", "true")
		.env("AIDASH_PREVIEW_DOMAIN", "localhost")
		.env("AIDASH_PREVIEW_LISTEN", previews.to_string())
		.spawn()
		.unwrap();

	let health = first_answer(&mut process, &client, &format!("http://{api}/health")).await;
	assert_eq!(health.status(), StatusCode::OK);
	let preview = first_answer(&mut process, &client, &format!("http://{previews}/")).await;
	assert_eq!(preview.status(), StatusCode::FORBIDDEN);
	assert_eq!(preview.text().await.unwrap(), "preview forbidden");

	drop(client);
	ends_at(process, "-TERM").await;
}

/// PostgreSQL waits for its certificate, so the issuer runs before there is a database.
#[tokio::test]
async fn the_issuer_serves_without_a_database() {
	// Arrange
	let folder = tempfile::tempdir().unwrap();
	let path = |name: &str| folder.path().join(name);
	let anchor = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
	let mut ca = CertificateParams::default();
	ca.is_ca = IsCa::Ca(BasicConstraints::Constrained(1));
	let root = ca.self_signed(&anchor).unwrap().pem();
	let address = free_address();
	let descriptor = json!({
		"listen": address,
		"root_certificate": path("root.pem"),
		"root_key": {"file": path("root.key")},
		"material": path("material"),
		"authentication": {"kind": "compose", "keys": []},
	});
	let write = |file: &Path, content: &str| std::fs::write(file, content).unwrap();
	write(&path("root.pem"), &root);
	write(&path("root.key"), &anchor.serialize_pem());
	write(&path("issuer.json"), &descriptor.to_string());
	let host = "server.workload.aidash.internal";
	let client = Client::builder()
		.no_proxy()
		.resolve(host, address)
		.tls_certs_only([reqwest::Certificate::from_pem(root.as_bytes()).unwrap()])
		.timeout(Duration::from_secs(5))
		.build()
		.unwrap();

	// Act
	let mut process = aidash("postgres://aidash@localhost:1/aidash", &["issuer-only"])
		.env("AIDASH_WORKLOAD_ISSUER_FILE", path("issuer.json"))
		.spawn()
		.unwrap();
	let url = format!("https://{host}:{}/v1/enrol", address.port());
	let answer = first_answer(&mut process, &client, &url).await;

	// Assert: it proves its own name, and gives nothing to a caller without a start key.
	assert_eq!(answer.status(), StatusCode::NOT_FOUND);
	let anonymous = client.post(&url).send().await.unwrap();
	assert_eq!(anonymous.status(), StatusCode::FORBIDDEN);
	assert_eq!(
		std::fs::read_to_string(path("material").join("ca.pem")).unwrap(),
		root
	);
	ends_at(process, "-INT").await;
}
