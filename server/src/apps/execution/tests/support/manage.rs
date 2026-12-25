//! Run the actual manage binary against an isolated native database fixture.
// rstest injects each fixture as its own argument, and the attribute does not
// reach the function the #[fixture] macro generates.
#![allow(clippy::too_many_arguments)]
use super::deployment::{authority::certificate_directory, deployment_command};
use aidash_server_test_support::administrator;
use aidash_server_test_support::native_database::{DatabaseFixture, database, with_login};
use aidash_server_test_support::otlp::OtlpReceiver;
use reinhardt::test::APIClient;
use reinhardt::test::fixtures::{api_client_from_url, http_client, temp_dir};
use rstest::fixture;
use std::{fs::File, net::TcpListener, process::Stdio, sync::Arc, time::Duration};
use tempfile::TempDir;
use tokio::process::{Child, Command};

pub struct ManageFixture {
	pub client: APIClient,
	pub probes: APIClient,
	/// Receives the child's OTLP metric exports; it replaces the removed `/metrics` listener.
	pub metrics: OtlpReceiver,
	pub process: Child,
	pub database: DatabaseFixture,
	pub directory: TempDir,
}

#[fixture]
pub async fn native_server(
	#[default("container")] _profile: &str,
	#[default(false)] _standalone: bool,
	#[future]
	#[from(native_process)]
	#[with(false, _profile, _standalone)]
	process: ManageFixture,
) -> ManageFixture {
	process.await
}

#[fixture]
pub async fn native_worker(
	#[future]
	#[from(native_process)]
	#[with(true, "container")]
	process: ManageFixture,
) -> ManageFixture {
	process.await
}

#[derive(Clone)]
struct ManagementAddresses {
	listeners: Arc<[TcpListener; 2]>,
}
#[fixture]
fn management_addresses() -> ManagementAddresses {
	// These reservations belong to the real child process, which must bind
	// its own listeners. An in-process HTTP guard cannot exercise that handoff.
	ManagementAddresses {
		listeners: Arc::new([
			TcpListener::bind("127.0.0.1:0").unwrap(),
			TcpListener::bind("127.0.0.1:0").unwrap(),
		]),
	}
}
#[fixture]
fn manage_client(
	#[default(0)] ordinal: usize,
	management_addresses: ManagementAddresses,
) -> APIClient {
	api_client_from_url(&format!(
		"http://{}",
		management_addresses.listeners[ordinal]
			.local_addr()
			.unwrap()
	))
}
#[fixture]
async fn native_process(
	#[default(false)] worker: bool,
	#[default("container")] profile: &str,
	#[default(false)] standalone: bool,
	#[future] database: DatabaseFixture,
	temp_dir: TempDir,
	management_addresses: ManagementAddresses,
	#[from(management_clients)]
	#[with(worker, management_addresses.clone())]
	_state: ManagementClients,
	http_client: reqwest::Client,
) -> ManageFixture {
	let ManagementClients { client, probes } = _state;
	// The child exports metrics over OTLP to this in-test receiver.
	let metrics = OtlpReceiver::start();
	let database = database.await;
	let address = management_addresses.listeners[0].local_addr().unwrap();
	let probe_address = management_addresses.listeners[if worker { 0 } else { 1 }]
		.local_addr()
		.unwrap();
	let database_url = if worker {
		with_login(&database.url, "aidash_worker")
	} else {
		database.url.clone()
	};
	let mut command = deployment_command(&database_url, temp_dir.path());
	command.env("REINHARDT_ENV", profile);
	if profile == "oidc" {
		command.envs([
			("AIDASH_OIDC_ISSUER", "https://identity.example"),
			("AIDASH_OIDC_CLIENT_ID", "fixture-dashboard"),
			("AIDASH_OIDC_CLIENT_SECRET", "fixture-dashboard-secret"),
			("AIDASH_OIDC_PUBLIC_ORIGIN", "https://dashboard.example"),
		]);
	}
	let log = File::create(temp_dir.path().join("manage.log")).unwrap();
	drop(management_addresses);
	if worker {
		command.args(["runworker", &address.to_string()]).env(
			"AIDASH_WORKLOAD_DIR",
			certificate_directory(&database_url).unwrap(),
		);
	} else if standalone {
		command
			.arg("server")
			.env("AIDASH_LISTEN", address.to_string());
	} else {
		command.args(["runserver", &address.to_string(), "--noreload"]);
	}
	let process = command
		.env("AIDASH_ENDPOINT", format!("http://{address}"))
		.env("AIDASH_PROBE_LISTEN", probe_address.to_string())
		.envs(metrics.environment())
		.env("AIDASH_SSE_RECONCILE_INTERVAL_MS", "2000")
		.env("AIDASH_SSE_BACKPRESSURE_TIMEOUT_SECONDS", "7")
		.stdin(Stdio::null())
		.stdout(log.try_clone().unwrap())
		.stderr(log)
		.kill_on_drop(true)
		.spawn()
		.expect("start native manage process");
	let mut fixture = ManageFixture {
		client,
		probes,
		metrics,
		process,
		database,
		directory: temp_dir,
	};
	let probe = http_client;
	let ready = tokio::time::timeout(Duration::from_secs(30), async {
		loop {
			if let Some(status) = fixture.process.try_wait().unwrap() {
				panic!("manage exited {status}: {}", fixture.log());
			}
			let runtime_ready = probe
				.get(format!("http://{probe_address}/ready"))
				.timeout(Duration::from_millis(500))
				.send()
				.await
				.is_ok_and(|response| response.status().is_success());
			// The startup hook exposes probes before runserver binds its HTTP
			// listener. Wait for both listeners before returning a server fixture.
			let http_ready = worker
				|| probe
					.get(format!("http://{address}/.well-known/aidash"))
					.timeout(Duration::from_millis(500))
					.send()
					.await
					.is_ok_and(|response| response.status().is_success());
			if runtime_ready && http_ready {
				break;
			}
			tokio::time::sleep(Duration::from_millis(50)).await;
		}
	})
	.await;
	assert!(
		ready.is_ok(),
		"native manage process did not become ready: {}",
		fixture.log()
	);
	if !worker {
		let issuer = if profile == "oidc" {
			"https://identity.example"
		} else {
			"https://accounts.google.com"
		};
		let pool = fixture.database.pool().await;
		let token = administrator::administrator_token_for_issuer(&pool, issuer).await;
		pool.close().await;
		fixture
			.client
			.set_header("Authorization", &format!("Bearer {token}"))
			.await
			.unwrap();
	}

	fixture
}

impl ManageFixture {
	pub fn log(&self) -> String {
		std::fs::read_to_string(self.directory.path().join("manage.log")).unwrap()
	}

	pub async fn shutdown(&mut self) {
		#[cfg(unix)]
		{
			let status = Command::new("kill")
				.args([
					"-TERM",
					&self.process.id().expect("running process").to_string(),
				])
				.status()
				.await
				.unwrap();
			assert!(status.success());
			let status = tokio::time::timeout(Duration::from_secs(25), self.process.wait())
				.await
				.expect("native graceful shutdown deadline")
				.unwrap();
			assert!(
				status.success(),
				"manage failed during shutdown: {}",
				self.log()
			);
		}
		#[cfg(not(unix))]
		self.process.kill().await.unwrap();
	}
}

struct ManagementClients {
	client: APIClient,
	probes: APIClient,
}
#[rstest::fixture]
fn management_clients(
	#[default(false)] worker: bool,
	management_addresses: ManagementAddresses,
	#[from(manage_client)]
	#[with(0, management_addresses.clone())]
	client: APIClient,
	#[from(manage_client)]
	#[with(if worker {0} else {1}, management_addresses.clone())]
	probes: APIClient,
) -> ManagementClients {
	let _ = (worker, management_addresses);
	ManagementClients { client, probes }
}
