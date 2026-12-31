//! Process supervision and bounded drain, independent of HTTP and persistence.
use aidash_application::{Error, Result};
use std::{collections::HashMap, future::Future, time::Duration};
use tokio::{
	sync::watch,
	task::{self, JoinSet},
};

/// The largest future a task may start with. The server spawns all its services
/// in one function, and a debug build gives each its own place in that one stack
/// frame. A few services of up to 3 MiB overflowed its 16 MiB together.
const MAX_INLINE_TASK_BYTES: usize = 256 * 1024;

/// Refuse to compile a task over the limit: put the large part of its work in a
/// `Box::pin` of its own. Takes a reference, because a move is one more copy on
/// the stack.
fn assert_small<F: Future>(_: &F) {
	const {
		assert!(
			size_of::<F>() <= MAX_INLINE_TASK_BYTES,
			"this task's future is too large to spawn; `Box::pin` the work inside it"
		);
	}
}

/// Owns all spawned tasks; cancellation or early return cannot detach them.
pub struct Supervisor {
	stop: watch::Sender<bool>,
	workers: JoinSet<Result<()>>,
	services: JoinSet<Result<()>>,
	names: HashMap<task::Id, &'static str>,
	drain_timeout: Duration,
}

impl Supervisor {
	pub fn new(drain_timeout: Duration) -> Self {
		let (stop, _) = watch::channel(false);
		Self {
			stop,
			workers: JoinSet::new(),
			services: JoinSet::new(),
			names: HashMap::new(),
			drain_timeout,
		}
	}

	/// Supply this receiver to the harness Worker and each maintenance loop.
	pub fn stop_receiver(&self) -> watch::Receiver<bool> {
		self.stop.subscribe()
	}

	// Hand Tokio a pointer for both kinds of task. Moving a large inline
	// future through the spawn frames can exhaust the startup stack (#1665).
	pub fn spawn_worker(
		&mut self,
		name: &'static str,
		work: impl Future<Output = Result<()>> + Send + 'static,
	) {
		assert_small(&work);
		let task = self.workers.spawn(Box::pin(work));
		self.names.insert(task.id(), name);
	}

	pub fn spawn_service(
		&mut self,
		name: &'static str,
		work: impl Future<Output = Result<()>> + Send + 'static,
	) {
		assert_small(&work);
		let task = self.services.spawn(Box::pin(work));
		self.names.insert(task.id(), name);
	}

	/// Recovery services remain alive while in-flight worker effects drain.
	pub async fn shutdown(mut self) -> Result<()> {
		self.stop.send_replace(true);
		let drained = tokio::time::timeout(self.drain_timeout, async {
			// A sibling's failure cannot cancel another Slot's checkpoint.
			let mut outcome = Ok(());
			while let Some(result) = self.workers.join_next_with_id().await {
				if !matches!(&result, Ok((_, Ok(())))) {
					let failure = stopped("worker", &self.names, Some(result));
					if outcome.is_ok() {
						outcome = Err(failure);
					}
				}
			}
			outcome
		})
		.await;
		self.workers.shutdown().await;
		self.services.shutdown().await;
		drained.map_err(|_| Error::Unavailable("worker drain deadline reached".into()))?
	}

	pub async fn run(self, shutdown: impl Future<Output = ()>) -> Result<()> {
		self.run_with_shutdown(shutdown, || {}).await
	}

	/// Stop on SIGTERM (including Kubernetes scale-in) or Ctrl+C. A signal
	/// registration failure also closes admission and drains accepted work.
	pub async fn run_until_signal(self, close_admission: impl FnOnce()) -> Result<()> {
		self.supervise(shutdown_signal(), close_admission).await
	}

	/// Close inbound admission before draining any already accepted worker steps.
	pub async fn run_with_shutdown(
		self,
		shutdown: impl Future<Output = ()>,
		close_admission: impl FnOnce(),
	) -> Result<()> {
		self.supervise(
			async {
				shutdown.await;
				Ok(())
			},
			close_admission,
		)
		.await
	}

	async fn supervise(
		mut self,
		shutdown: impl Future<Output = std::io::Result<()>>,
		close_admission: impl FnOnce(),
	) -> Result<()> {
		// allow-same-task-mux: top-level process supervisor watches OS shutdown signal and JoinSet exits; no DB tx, provider, or Runner work
		let failure = tokio::select! {
			// A service may finish after observing the same shutdown signal.
			// Prefer the ready shutdown branch before treating that exit as failure.
			biased;
			signal = shutdown => signal.err().map(|error| Error::Unavailable(format!("shutdown signal: {error}"))),
			result = self.workers.join_next_with_id(), if !self.workers.is_empty() => {
				Some(stopped("worker", &self.names, result))
			},
			result = self.services.join_next_with_id(), if !self.services.is_empty() => {
				Some(stopped("background service", &self.names, result))
			},
		};
		close_admission();
		let drained = self.shutdown().await;
		match failure {
			Some(error) => Err(error),
			None => drained,
		}
	}
}

async fn shutdown_signal() -> std::io::Result<()> {
	#[cfg(unix)]
	{
		use tokio::signal::unix::{SignalKind, signal};
		let mut terminate = signal(SignalKind::terminate())?;
		// allow-same-task-mux: only process signals, no application work
		tokio::select! {
			_ = terminate.recv() => Ok(()),
			result = tokio::signal::ctrl_c() => result,
		}
	}
	#[cfg(not(unix))]
	tokio::signal::ctrl_c().await
}

/// Name what ended, because it ends the whole process.
fn stopped(
	kind: &str,
	names: &HashMap<task::Id, &'static str>,
	result: Option<std::result::Result<(task::Id, Result<()>), task::JoinError>>,
) -> Error {
	let (id, outcome) = match result {
		Some(Ok((id, Ok(())))) => (Some(id), "returned before shutdown".to_owned()),
		Some(Ok((id, Err(error)))) => (Some(id), error.to_string()),
		Some(Err(error)) => (Some(error.id()), error.to_string()),
		None => (None, "already gone".to_owned()),
	};
	let name = id
		.and_then(|id| names.get(&id).copied())
		.unwrap_or("unknown");
	tracing::error!(kind, name, %outcome, "stopping the process");
	Error::Unavailable(format!("{kind} {name} stopped: {outcome}"))
}

impl Drop for Supervisor {
	fn drop(&mut self) {
		self.stop.send_replace(true);
		self.workers.abort_all();
		self.services.abort_all();
	}
}

pub mod background;
pub mod child;
pub mod maintenance;
pub mod open_files;
pub mod sandbox;
pub mod slots;
