//! Shared test container, PKI, template database, and external-injection infrastructure.
//!
//! This crate intentionally does not depend on `aidash-server` so that
//! `aidash-server` unit tests (`--lib`), `aidash-server-test-support`, and
//! `enterprise/server` integration tests all share one implementation without
//! cyclic `dev-dependencies` (ADR 0269).

pub mod default_scratch;
pub mod environment;
pub mod isolated;
pub mod migrations;
pub mod nats;
pub mod postgres;
pub mod process_authority;
pub mod workload_pki;

pub use workload_pki as pki;

use std::path::PathBuf;
use std::sync::{LazyLock, Mutex};

/// Environment variable supplying a pre-started shared PostgreSQL superuser URL.
pub const ENV_POSTGRES_URL: &str = "AIDASH_TEST_POSTGRES_URL";
/// Environment variable supplying a pre-started shared NATS server URL.
pub const ENV_NATS_URL: &str = "AIDASH_TEST_NATS_URL";
/// Environment variable supplying the PKI root directory of externally managed fixtures.
pub const ENV_PKI_DIR: &str = "AIDASH_TEST_PKI_DIR";

static OWNED_CONTAINERS: LazyLock<Mutex<Vec<String>>> = LazyLock::new(Default::default);
static OWNED_DIRS: LazyLock<Mutex<Vec<PathBuf>>> = LazyLock::new(Default::default);

/// Register a Docker container ID owned by this process for removal on exit.
pub(crate) fn register_owned_container(id: impl Into<String>) {
	if let Ok(mut guard) = OWNED_CONTAINERS.lock() {
		guard.push(id.into());
	}
}

/// Register a temporary directory owned by this process for removal on exit.
pub(crate) fn register_owned_dir(path: PathBuf) {
	if let Ok(mut guard) = OWNED_DIRS.lock() {
		guard.push(path);
	}
}

/// Remove every process-owned container and temporary PKI directory on exit.
///
/// Externally injected services (via `AIDASH_TEST_POSTGRES_URL` / `AIDASH_TEST_NATS_URL`)
/// are never registered here; their lifecycle belongs to the outer runner (`aidash-test-env`).
#[ctor::dtor]
fn cleanup_owned_resources() {
	if let Ok(mut containers) = OWNED_CONTAINERS.lock() {
		for id in containers.drain(..) {
			let _ = std::process::Command::new("docker")
				.args(["rm", "-f", &id])
				.stdout(std::process::Stdio::null())
				.stderr(std::process::Stdio::null())
				.status();
		}
	}
	if let Ok(mut dirs) = OWNED_DIRS.lock() {
		for dir in dirs.drain(..) {
			let _ = std::fs::remove_dir_all(dir);
		}
	}
}
