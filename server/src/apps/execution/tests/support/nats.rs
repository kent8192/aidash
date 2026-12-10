//! A loopback NATS fixture with the same TLS chain and DNS mapping as production.
#[path = "workload_pki.rs"]
#[allow(dead_code)] // The PostgreSQL fixture shares this certificate factory.
mod pki;
use reinhardt::test::testcontainers::{
	ContainerAsync, GenericImage, ImageExt,
	core::{IntoContainerPort, WaitFor},
	runners::AsyncRunner,
};
use serde_json::{Value, json};
use std::path::Path;

#[derive(Debug)]
pub struct CertifiedNats {
	_container: ContainerAsync<GenericImage>,
	pki: tempfile::TempDir,
	port: u16,
}
impl CertifiedNats {
	pub async fn start(config: Value) -> Self {
		let pki = pki::provision();
		let dir = pki.path().join("nats");
		let mut config = config;
		config["tls"] = json!({"cert_file":"/tmp/tls.crt","key_file":"/tmp/tls.key","ca_file":"/tmp/ca.pem","verify_and_map":true});
		let mut image = GenericImage::new("nats", "2.12-alpine")
			.with_exposed_port(4222.tcp())
			.with_wait_for(WaitFor::message_on_stderr("Server is ready"))
			.with_cmd(["-c", "/tmp/nats.conf"])
			.with_copy_to("/tmp/nats.conf", serde_json::to_vec(&config).unwrap());
		for name in ["ca.pem", "tls.key", "tls.crt"] {
			image = image.with_copy_to(format!("/tmp/{name}"), dir.join(name));
		}
		let container = image.start().await.unwrap();
		let port = container.get_host_port_ipv4(4222).await.unwrap();
		Self {
			_container: container,
			pki,
			port,
		}
	}

	pub fn url(&self, role: &str) -> String {
		let mut url = reqwest::Url::parse(&format!("tls://127.0.0.1:{}", self.port)).unwrap();
		url.query_pairs_mut().append_pair(
			"workload_dir",
			&self.pki.path().join(role).to_string_lossy(),
		);
		url.to_string()
	}

	#[allow(dead_code)] // The activation permissions suite runs the actual product configuration.
	pub async fn for_cell(deployment: &str, namespace: &str) -> Self {
		let repo = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
		let result=std::process::Command::new("python3").current_dir(repo)
            .env("PYTHONPATH","deploy/nats:runner").args(["-c",
            "import json,sys; from pathlib import Path; from start import configuration; print(json.dumps(configuration('default', sys.argv[1], sys.argv[2], Path('/tmp'))))",
            deployment,namespace]).output().unwrap();
		assert!(
			result.status.success(),
			"{}",
			String::from_utf8_lossy(&result.stderr)
		);
		let mut config: Value = serde_json::from_slice(&result.stdout).unwrap();
		config["jetstream"]["store_dir"] = "/tmp/jetstream".into();
		Self::start(config).await
	}
}

#[rstest::fixture]
pub async fn certified_nats() -> CertifiedNats {
	// Shared test Deployments choose names dynamically. The scoped suite uses
	// for_cell to exercise the exact production JetStream permissions.
	CertifiedNats::start(json!({"port":4222,"jetstream":{"store_dir":"/tmp/jetstream"},
        "authorization":{"users":[{"user":"server.workload.aidash.internal"},
            {"user":"worker.default.workload.aidash.internal"},{"user":"migration.workload.aidash.internal"}]}})).await
}
