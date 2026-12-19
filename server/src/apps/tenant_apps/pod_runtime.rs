//! App Pod runtime adapter bridging `aidash_runtime::app_pods::AppPodManager`
//! to `preview_authority::AppPodResolver` and `service::AppPodLifecycleHook` (#1658).
use super::{preview_authority::AppPodResolver, service::AppPodLifecycleHook};
use crate::{Error, Result};
use aidash_runtime::app_pods::{
	AppPodBackend, AppPodKey, AppPodManager, AppPodRuntimeConfig, AppPodSpec,
};
use async_trait::async_trait;
use std::{
	collections::HashMap,
	net::TcpListener,
	process::Stdio,
	sync::{Arc, Mutex, OnceLock},
	time::{Duration, Instant},
};
use tokio::process::{Child, Command};
use uuid::Uuid;

/// Bridges an [`AppPodManager`] onto the server's preview resolver and lifecycle hooks.
pub struct ManagedAppPodAdapter<B: AppPodBackend> {
	manager: Arc<AppPodManager<B>>,
}

impl<B: AppPodBackend> ManagedAppPodAdapter<B> {
	pub fn new(manager: Arc<AppPodManager<B>>) -> Self {
		Self { manager }
	}
}

#[async_trait]
impl<B: AppPodBackend + 'static> AppPodResolver for ManagedAppPodAdapter<B> {
	async fn resolve_upstream(
		&self,
		tenant: &str,
		app_id: &str,
		_version_id: Uuid,
		version: &str,
	) -> Result<String> {
		let key = AppPodKey::new(tenant, app_id, version);
		let now = Instant::now();
		self.manager
			.ensure_started(&key, false, now)
			.await
			.map_err(Error::from)?;
		self.manager.record_request(&key, now);
		self.manager.serving_endpoint(&key).ok_or_else(|| {
			Error::Unavailable(format!("App Pod for '{app_id}@{version}' is not ready yet"))
		})
	}
}

#[async_trait]
impl<B: AppPodBackend + 'static> AppPodLifecycleHook for ManagedAppPodAdapter<B> {
	async fn pre_warm(&self, tenant: &str, app_id: &str, _version_id: Uuid, version: &str) {
		let key = AppPodKey::new(tenant, app_id, version);
		if let Err(error) = self
			.manager
			.ensure_started(&key, false, Instant::now())
			.await
		{
			tracing::warn!(%tenant, %app_id, %version, %error, "App Pod pre-warm failed");
		}
	}

	async fn drain_and_stop(
		&self,
		tenant: &str,
		app_id: &str,
		version_id: Uuid,
		_drain_seconds: i64,
	) {
		let version = version_id.to_string();
		if let Err(error) = self
			.manager
			.withdraw_version(tenant, app_id, &version, Instant::now())
			.await
		{
			tracing::warn!(%tenant, %app_id, %version_id, %error, "App Pod withdraw drain failed");
		}
	}
}

struct RunningLocalPod {
	endpoint: String,
	child: Child,
}

/// Local-process [`AppPodBackend`] running `runner/app_pod/supervisor.py` when
/// `AIDASH_APP_POD_RUNTIME=local` is configured (zero extra crate dependencies).
pub struct LocalAppPodBackend {
	supervisor_script: String,
	pods: Mutex<HashMap<AppPodKey, RunningLocalPod>>,
}

impl LocalAppPodBackend {
	pub fn new(supervisor_script: impl Into<String>) -> Self {
		Self {
			supervisor_script: supervisor_script.into(),
			pods: Mutex::new(HashMap::new()),
		}
	}

	fn reserve_port() -> aidash_application::Result<u16> {
		let listener = TcpListener::bind(("127.0.0.1", 0))
			.map_err(|err| aidash_application::Error::Unavailable(err.to_string()))?;
		listener
			.local_addr()
			.map(|addr| addr.port())
			.map_err(|err| aidash_application::Error::Unavailable(err.to_string()))
	}
}

impl AppPodBackend for LocalAppPodBackend {
	async fn start_pod(&self, spec: &AppPodSpec) -> aidash_application::Result<()> {
		{
			let pods = self
				.pods
				.lock()
				.unwrap_or_else(|poisoned| poisoned.into_inner());
			if pods.contains_key(&spec.key) {
				return Ok(());
			}
		}
		let port = Self::reserve_port()?;
		let endpoint = format!("127.0.0.1:{port}");
		let child = Command::new("python3")
			.arg(&self.supervisor_script)
			.env("AIDASH_APP_POD_LISTEN", &endpoint)
			.env("AIDASH_APP_PACKAGE_ROOT", &spec.package_mount)
			.env("AIDASH_APP_ID", &spec.key.app_id)
			.env("AIDASH_APP_VERSION", &spec.key.version)
			.stdin(Stdio::null())
			.stdout(Stdio::null())
			.stderr(Stdio::inherit())
			.kill_on_drop(true)
			.spawn()
			.map_err(|err| {
				aidash_application::Error::Unavailable(format!(
					"failed to spawn local App Pod supervisor: {err}"
				))
			})?;
		let mut pods = self
			.pods
			.lock()
			.unwrap_or_else(|poisoned| poisoned.into_inner());
		pods.insert(spec.key.clone(), RunningLocalPod { endpoint, child });
		Ok(())
	}

	async fn probe_ready(&self, key: &AppPodKey) -> aidash_application::Result<Option<String>> {
		let endpoint = {
			let pods = self
				.pods
				.lock()
				.unwrap_or_else(|poisoned| poisoned.into_inner());
			pods.get(key).map(|entry| entry.endpoint.clone())
		};
		let Some(endpoint) = endpoint else {
			return Ok(None);
		};
		match tokio::time::timeout(
			Duration::from_millis(250),
			tokio::net::TcpStream::connect(&endpoint),
		)
		.await
		{
			Ok(Ok(_stream)) => Ok(Some(endpoint)),
			_ => Ok(None),
		}
	}

	async fn stop_pod(&self, key: &AppPodKey, timeout: Duration) -> aidash_application::Result<()> {
		let running = {
			let mut pods = self
				.pods
				.lock()
				.unwrap_or_else(|poisoned| poisoned.into_inner());
			pods.remove(key)
		};
		if let Some(mut running) = running {
			let _ = running.child.start_kill();
			if !timeout.is_zero() {
				let _ = tokio::time::timeout(timeout, running.child.wait()).await;
			}
		}
		Ok(())
	}
}

/// Returns the shared local App Pod runtime when `AIDASH_APP_POD_RUNTIME=local`.
pub fn default_runtime() -> Option<Arc<ManagedAppPodAdapter<LocalAppPodBackend>>> {
	static RUNTIME: OnceLock<Option<Arc<ManagedAppPodAdapter<LocalAppPodBackend>>>> =
		OnceLock::new();
	RUNTIME
		.get_or_init(|| {
			if std::env::var("AIDASH_APP_POD_RUNTIME").ok().as_deref() != Some("local") {
				return None;
			}
			let supervisor = std::env::var("AIDASH_APP_POD_SUPERVISOR")
				.unwrap_or_else(|_| "runner/app_pod/supervisor.py".to_owned());
			let package_root = std::env::var("AIDASH_APP_PACKAGE_ROOT")
				.unwrap_or_else(|_| "apps/builtin".to_owned());
			let backend = LocalAppPodBackend::new(supervisor);
			let config = AppPodRuntimeConfig::new("aidash-app-pod:local", package_root);
			Some(Arc::new(ManagedAppPodAdapter::new(Arc::new(
				AppPodManager::new(backend, config),
			))))
		})
		.clone()
}
