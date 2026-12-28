//! App Pods as processes of this host, for a Deployment without a cluster
//! (`AIDASH_APP_POD_RUNTIME=local`). They run the programs of the App Pod image,
//! without its isolation, so only a developer's own machine should use them.
use aidash_application::{
	Error, OutsideTx, Result,
	ports::app_pods::{
		AppPodKey, AppPodState, AppPodSummary, AppPods, AppToolReply, CallAppTool, EnsureAppPod,
		StopAppPods,
	},
};
use async_trait::async_trait;
use std::{
	collections::HashMap,
	net::TcpListener,
	path::{Path, PathBuf},
	process::Stdio,
	sync::{Arc, Mutex, MutexGuard},
	time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
	io::AsyncWriteExt,
	process::{Child, Command},
};

struct Local {
	name: String,
	/// Holds the package under `files`.
	directory: PathBuf,
	used_at: i64,
	/// `None` until the package is there.
	served: Option<(String, Child)>,
}

impl Drop for Local {
	fn drop(&mut self) {
		if let Some(id) = self.served.as_ref().and_then(|(_, child)| child.id()) {
			// The supervisor ends its open requests and the app itself.
			// SAFETY: `id` is our own child, which nothing has reaped yet.
			unsafe { libc::kill(id.cast_signed(), libc::SIGTERM) };
		}
		let _ = std::fs::remove_dir_all(&self.directory);
	}
}

pub struct LocalAppPods {
	/// `runner/app_pod` of the checkout.
	programs: PathBuf,
	/// Where the apps find the App API.
	api: String,
	pods: Mutex<HashMap<AppPodKey, Local>>,
}

fn now() -> i64 {
	SystemTime::now()
		.duration_since(UNIX_EPOCH)
		.map_or(0, |time| time.as_secs().cast_signed())
}

fn failed(what: &str, error: impl std::fmt::Display) -> Error {
	Error::Unavailable(format!("local App Pod: {what}: {error}"))
}

/// The output of a program that got `input`.
async fn output(mut command: Command, input: &[u8]) -> Result<Vec<u8>> {
	let mut child = command
		.stdin(Stdio::piped())
		.stdout(Stdio::piped())
		.stderr(Stdio::piped())
		.kill_on_drop(true)
		.spawn()
		.map_err(|error| failed("start", error))?;
	let mut stdin = child
		.stdin
		.take()
		.ok_or_else(|| failed("start", "no stdin"))?;
	let send = async {
		// A program that refuses its input closes it and says why on stderr.
		let _ = stdin.write_all(input).await;
		drop(stdin);
	};
	// allow-same-task-mux: pure OS child-process stdin/stdout pipe pump; no DB transaction, provider call, or Runner call
	let ((), done) = tokio::join!(send, child.wait_with_output());
	let done = done.map_err(|error| failed("run", error))?;
	if done.status.success() {
		Ok(done.stdout)
	} else {
		Err(failed("run", String::from_utf8_lossy(&done.stderr)))
	}
}

async fn healthy(address: &str) -> bool {
	let probe = async {
		let mut stream = tokio::net::TcpStream::connect(address).await.ok()?;
		stream
			.write_all(b"GET /_health HTTP/1.1\r\nhost: app\r\nconnection: close\r\n\r\n")
			.await
			.ok()?;
		let mut status = [0; 12];
		tokio::io::AsyncReadExt::read_exact(&mut stream, &mut status)
			.await
			.ok()?;
		status.ends_with(b" 200").then_some(())
	};
	matches!(
		tokio::time::timeout(Duration::from_secs(2), probe).await,
		Ok(Some(()))
	)
}

impl LocalAppPods {
	pub fn new(programs: impl Into<PathBuf>, api: impl Into<String>) -> Self {
		Self {
			programs: programs.into(),
			api: api.into(),
			pods: Mutex::default(),
		}
	}

	fn pods(&self) -> MutexGuard<'_, HashMap<AppPodKey, Local>> {
		self.pods
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner)
	}

	fn program(&self, name: &str) -> Command {
		let mut command = Command::new("python3");
		command
			.arg("-I")
			.arg(self.programs.join(name))
			.env("AIDASH_API_URL", &self.api);
		command
	}

	fn serve(&self, package: &Path) -> Result<(String, Child)> {
		let port = TcpListener::bind(("127.0.0.1", 0))
			.and_then(|listener| listener.local_addr())
			.map_err(|error| failed("find a port", error))?
			.port();
		let child = self
			.program("supervisor.py")
			.args(["--host", "127.0.0.1", "--port", &port.to_string()])
			.arg("--pkg-dir")
			.arg(package)
			.stdin(Stdio::null())
			.stdout(Stdio::null())
			.spawn()
			.map_err(|error| failed("start", error))?;
		Ok((format!("127.0.0.1:{port}"), child))
	}
}

#[async_trait]
impl AppPods for LocalAppPods {
	async fn ensure(&self, _outside: &mut OutsideTx, wanted: &EnsureAppPod) -> Result<AppPodState> {
		let name = uuid::Uuid::new_v4().to_string();
		let directory = std::env::temp_dir().join(format!("aidash-app-{name}"));
		if !self.pods().contains_key(&wanted.key) {
			tokio::fs::create_dir(&directory)
				.await
				.map_err(|error| failed("create", error))?;
		}
		let address = {
			let mut pods = self.pods();
			let new = Local {
				name,
				directory,
				used_at: now(),
				served: None,
			};
			// When another request was faster, dropping `new` removes its directory.
			pods.entry(wanted.key.clone()).or_insert(new);
			let Some(pod) = pods.get_mut(&wanted.key) else {
				return Ok(AppPodState::Starting);
			};
			pod.used_at = now();
			let Some((address, child)) = &mut pod.served else {
				return Ok(AppPodState::NeedsPackage {
					pod: pod.name.clone(),
				});
			};
			if !matches!(child.try_wait(), Ok(None)) {
				// It ended. The next request starts it again.
				pods.remove(&wanted.key);
				return Ok(AppPodState::Starting);
			}
			address.clone()
		};
		Ok(if healthy(&address).await {
			AppPodState::Ready { address }
		} else {
			AppPodState::Starting
		})
	}

	async fn send_package(
		&self,
		_outside: &mut OutsideTx,
		pod: &str,
		package: Arc<[u8]>,
	) -> Result<()> {
		let waiting = self
			.pods()
			.iter()
			.find(|(_, local)| local.name == pod && local.served.is_none())
			.map(|(key, local)| (key.clone(), local.directory.clone()));
		let Some((key, directory)) = waiting else {
			return Ok(());
		};
		let mut receive = self.program("receive.py");
		receive.arg("receive").arg(&directory).arg(&key.package);
		output(receive, &package).await?;
		let mut pods = self.pods();
		if let Some(local) = pods.get_mut(&key).filter(|local| local.served.is_none()) {
			local.served = Some(self.serve(&directory.join("files"))?);
		}
		Ok(())
	}

	async fn stop(&self, _outside: &mut OutsideTx, named: &StopAppPods) -> Result<usize> {
		let mut pods = self.pods();
		let before = pods.len();
		pods.retain(|key, _| {
			key.tenant != named.tenant
				|| key.app != named.app
				|| key.version != named.version
				|| named
					.package
					.as_ref()
					.is_some_and(|one| *one != key.package)
		});
		Ok(before - pods.len())
	}

	async fn list(&self, _outside: &mut OutsideTx) -> Result<Vec<AppPodSummary>> {
		let known: Vec<_> = self
			.pods()
			.iter()
			.map(|(key, local)| {
				let address = local.served.as_ref().map(|(address, _)| address.clone());
				(key.clone(), local.used_at, address)
			})
			.collect();
		let mut found = Vec::with_capacity(known.len());
		for (key, used_at, address) in known {
			found.push(AppPodSummary {
				key,
				ready: match address {
					Some(address) => healthy(&address).await,
					None => false,
				},
				ending: false,
				failure: None,
				used_at,
			});
		}
		Ok(found)
	}

	async fn call_tool(
		&self,
		_outside: &mut OutsideTx,
		call: &CallAppTool,
	) -> Result<AppToolReply> {
		let package = self
			.pods()
			.get(&call.key)
			.filter(|local| local.served.is_some())
			.map(|local| local.directory.join("files"))
			.ok_or_else(|| Error::Unavailable("the App Pod is not ready".into()))?;
		let mut run = self.program("call_tool.py");
		run.env("AIDASH_APP_PKG_DIR", package);
		let request = serde_json::to_vec(&serde_json::json!({
			"tool": call.tool, "input": call.input, "token": call.token,
			"node": call.node, "seconds": call.seconds, "dependencies": call.dependencies,
		}))?;
		let limit = Duration::from_secs(u64::from(call.seconds) + 10);
		let printed = tokio::time::timeout(limit, output(run, &request))
			.await
			.map_err(|_| Error::Unavailable("the tool did not end".into()))??;
		Ok(serde_json::from_slice(&printed)?)
	}
}

#[cfg(test)]
mod tests;
