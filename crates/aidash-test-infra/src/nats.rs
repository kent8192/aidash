//! A loopback NATS fixture with the same TLS chain and DNS mapping as production.
use crate::workload_pki as pki;
use reinhardt::test::testcontainers::{
	ContainerAsync, GenericImage, ImageExt,
	core::{IntoContainerPort, WaitFor},
	runners::AsyncRunner,
};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::OnceCell;

#[derive(Debug)]
pub struct CertifiedNats {
	#[allow(dead_code)] // Outage scenarios restart the same broker.
	pub container: ContainerAsync<GenericImage>,
	pki_dir: PathBuf,
	_owned_pki: Option<tempfile::TempDir>,
	port: u16,
}

impl CertifiedNats {
	pub async fn start(config: Value, keep_port: bool) -> Self {
		let pki = pki::provision();
		let pki_dir = pki.path().to_path_buf();
		Self::start_with_pki(config, keep_port, pki_dir, Some(pki)).await
	}

	pub async fn start_in(config: Value, keep_port: bool, pki_dir: PathBuf) -> Self {
		Self::start_with_pki(config, keep_port, pki_dir, None).await
	}

	async fn start_with_pki(
		mut config: Value,
		keep_port: bool,
		pki_dir: PathBuf,
		owned_pki: Option<tempfile::TempDir>,
	) -> Self {
		let dir = pki_dir.join("nats");
		config["tls"] = json!({"cert_file":"/tmp/tls.crt","key_file":"/tmp/tls.key","ca_file":"/tmp/ca.pem","verify_and_map":true});
		let mut image = GenericImage::new("nats", "2.12-alpine")
			.with_exposed_port(4222.tcp())
			.with_wait_for(WaitFor::message_on_stderr("Server is ready"))
			.with_cmd(["-c", "/tmp/nats.conf"])
			.with_copy_to("/tmp/nats.conf", serde_json::to_vec(&config).unwrap());
		for name in ["ca.pem", "tls.key", "tls.crt"] {
			image = image.with_copy_to(format!("/tmp/{name}"), dir.join(name));
		}
		if keep_port {
			// Docker may assign a different random host port when the outage fixture restarts.
			let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
			image = image.with_mapped_port(listener.local_addr().unwrap().port(), 4222.tcp());
		}
		let container = image.start().await.unwrap();
		let port = container.get_host_port_ipv4(4222).await.unwrap();
		Self {
			container,
			pki_dir,
			_owned_pki: owned_pki,
			port,
		}
	}

	pub fn default_config() -> Value {
		json!({
			"port": 4222,
			"jetstream": { "store_dir": "/tmp/jetstream" },
			"authorization": {
				"users": [
					{ "user": "server.workload.aidash.internal" },
					{ "user": "worker.default.workload.aidash.internal" },
					{ "user": "migration.workload.aidash.internal" }
				]
			}
		})
	}

	pub fn container_id(&self) -> String {
		self.container.id().to_owned()
	}

	pub fn url(&self, role: &str) -> String {
		let mut url = reqwest::Url::parse(&format!("tls://127.0.0.1:{}", self.port)).unwrap();
		url.query_pairs_mut()
			.append_pair("workload_dir", &self.pki_dir.join(role).to_string_lossy());
		url.to_string()
	}

	pub async fn reported_server_user(&self) -> String {
		let _ = tokio_rustls::rustls::crypto::ring::default_provider().install_default();
		let dir = self.pki_dir.join("server");
		let client = async_nats::ConnectOptions::new()
			.require_tls(true)
			.add_root_certificates(dir.join("ca.pem"))
			.add_client_certificate(dir.join("tls.crt"), dir.join("tls.key"))
			.connect(format!("tls://127.0.0.1:{}", self.port))
			.await
			.unwrap();
		let info = client
			.request("$SYS.REQ.USER.INFO", Default::default())
			.await
			.unwrap();
		let value: Value = serde_json::from_slice(&info.payload).unwrap();
		value["data"]["user"].as_str().unwrap().to_owned()
	}

	pub async fn for_cell(deployment: &str, namespace: &str) -> Self {
		let repo = Path::new(env!("CARGO_MANIFEST_DIR"))
			.parent()
			.unwrap()
			.parent()
			.unwrap();
		let result = std::process::Command::new("python3")
			.current_dir(repo)
			.env("PYTHONPATH", "deploy/nats:runner")
			.args([
				"-c",
				"import json,sys; from pathlib import Path; from start import configuration; print(json.dumps(configuration('default', sys.argv[1], sys.argv[2], Path('/tmp'))))",
				deployment,
				namespace,
			])
			.output()
			.unwrap();
		assert!(
			result.status.success(),
			"{}",
			String::from_utf8_lossy(&result.stderr)
		);
		let mut config: Value = serde_json::from_slice(&result.stdout).unwrap();
		config["jetstream"]["store_dir"] = "/tmp/jetstream".into();
		Self::start(config, false).await
	}
}

#[rstest::fixture]
pub async fn certified_nats(#[default(false)] keep_port: bool) -> CertifiedNats {
	// Shared test Deployments choose names dynamically. The scoped suite uses
	// for_cell to exercise the exact production JetStream permissions.
	CertifiedNats::start(CertifiedNats::default_config(), keep_port).await
}

static SHARED_NATS: OnceCell<Arc<String>> = OnceCell::const_new();

/// Return the shared NATS server URL, reusing an externally injected broker
/// when `AIDASH_TEST_NATS_URL` is set, or holding one process-owned container
/// until exit via `#[ctor::dtor]`.
pub async fn shared_nats_url() -> String {
	if let Ok(url) = std::env::var(crate::ENV_NATS_URL)
		&& !url.trim().is_empty()
	{
		return url;
	}
	SHARED_NATS
		.get_or_init(|| async {
			let pki = pki::provision();
			let pki_dir = pki.keep();
			crate::register_owned_dir(pki_dir.clone());
			let server =
				CertifiedNats::start_in(CertifiedNats::default_config(), false, pki_dir).await;
			let url = server.url("server");
			crate::register_owned_container(server.container_id());
			// Ownership transfers to `#[ctor::dtor]` so the container stays alive
			// across sequential tests and is always removed when the test process exits.
			std::mem::forget(server);
			Arc::new(url)
		})
		.await
		.as_ref()
		.clone()
}
