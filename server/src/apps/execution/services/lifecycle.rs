//! Process readiness and a dedicated probe listener, independent of admission.
use crate::{Error, Result, federation::Federation};
use reinhardt::di::{KeyedFactoryOutput, SelfKey};
use reinhardt::server::{HttpServer, ShutdownCoordinator};
use reinhardt::{Depends, InjectionContext, injectable};
use std::{net::SocketAddr, path::PathBuf, sync::Arc, time::Duration};
use tokio::{net::TcpListener, task::JoinHandle};

#[derive(Clone)]
pub struct ProcessLifecycle {
	pub coordinator: ShutdownCoordinator,
	workload_directory: PathBuf,
}

impl ProcessLifecycle {
	pub fn register(context: &InjectionContext, coordinator: ShutdownCoordinator) {
		Self::register_with_workload(
			context,
			coordinator,
			aidash_integrations::workload_certificate::directory(),
		);
	}

	pub fn register_with_workload(
		context: &InjectionContext,
		coordinator: ShutdownCoordinator,
		workload_directory: PathBuf,
	) {
		// Depends resolves the provider output key, rather than the unwrapped type.
		context.set_singleton(KeyedFactoryOutput::<SelfKey<Self>, Self>::new(Self {
			coordinator,
			workload_directory,
		}));
	}
}

#[injectable(scope = "singleton")]
pub async fn provide_lifecycle() -> ProcessLifecycle {
	ProcessLifecycle {
		coordinator: ShutdownCoordinator::new(Duration::from_secs(30)),
		workload_directory: aidash_integrations::workload_certificate::directory(),
	}
}

#[derive(Clone)]
pub struct ProcessHealth {
	pool: crate::database::native::Pool,
	lifecycle: ProcessLifecycle,
}

#[injectable(scope = "singleton")]
pub async fn provide_health(
	#[inject] runtime: Federation,
	#[inject] lifecycle: Depends<ProcessLifecycle>,
) -> ProcessHealth {
	ProcessHealth {
		pool: runtime.store.control_pool.clone(),
		lifecycle: (*lifecycle).clone(),
	}
}

impl ProcessHealth {
	pub async fn ready(&self, outside: &mut aidash_application::OutsideTx) -> bool {
		let seconds = tokio::fs::read(self.lifecycle.workload_directory.join("tls.crt"))
			.await
			.ok()
			.and_then(|pem| aidash_integrations::workload_certificate::seconds_left(&pem).ok())
			.unwrap_or(0);
		metrics::gauge!("aidash_workload_certificate_expires_in_seconds").set(seconds as f64);
		if seconds <= 0 || self.lifecycle.coordinator.is_shutdown() {
			return false;
		}
		// Probe connection capacity outside any Visibility Epoch.
		let available = tokio::time::timeout(
			Duration::from_secs(2),
			super::super::models::health::probe(outside, &self.pool),
		)
		.await
		.is_ok_and(|result| result.is_ok());
		available && !self.lifecycle.coordinator.is_shutdown()
	}
}

/// Own the listener and all connections until the process finishes draining.
pub struct ProbeServer {
	shutdown: ShutdownCoordinator,
	task: Option<JoinHandle<Result<()>>>,
}

impl ProbeServer {
	pub async fn start(
		address: SocketAddr,
		context: Arc<InjectionContext>,
		process: ShutdownCoordinator,
	) -> Result<Self> {
		let listener = TcpListener::bind(address).await?;
		let shutdown = ShutdownCoordinator::new(Duration::from_secs(3));
		let server_shutdown = shutdown.clone();
		let server = HttpServer::new(super::super::urls::probe_url_patterns())
			.with_accept_error_handler(super::accept::ListenerAcceptFailures::new("probe listener"))
			.with_di_context(context);
		let task = tokio::spawn(async move {
			let result = server
				.listen_on_with_shutdown(listener, server_shutdown)
				.await
				.map_err(|error| Error::Unavailable(format!("probe listener failed: {error}")));
			if result.is_err() {
				process.shutdown();
			}
			result
		});
		Ok(Self {
			shutdown,
			task: Some(task),
		})
	}

	pub async fn shutdown(mut self) -> Result<()> {
		self.shutdown.shutdown();
		self.task
			.take()
			.expect("probe task is owned")
			.await
			.map_err(|error| Error::Unavailable(format!("probe task failed: {error}")))?
	}
}

impl Drop for ProbeServer {
	fn drop(&mut self) {
		self.shutdown.shutdown();
		if let Some(task) = &self.task {
			task.abort();
		}
	}
}

/// Wait for either process shutdown or the disappearance of its sender.
pub async fn stopped(receiver: &mut tokio::sync::watch::Receiver<bool>) {
	while !*receiver.borrow_and_update() {
		if receiver.changed().await.is_err() {
			return;
		}
	}
}
