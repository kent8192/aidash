//! Namespaced Pod transport. Only a remote Status proves the outcome of an exec.
use anyhow::{Context, Result};
use axum::body::Bytes;
use futures::{
	StreamExt,
	stream::{self, BoxStream},
};
use k8s_openapi::api::{
	core::v1::{PersistentVolume, PersistentVolumeClaim},
	networking::v1::NetworkPolicy,
};
use k8s_openapi::{api::core::v1::Pod, apimachinery::pkg::apis::meta::v1::Status};
use kube::{
	Api, Client, ResourceExt,
	api::{AttachParams, DeleteParams, ListParams, Patch, Preconditions},
	runtime::watcher::{self, Event},
};
use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;
use tokio::{
	io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
	sync::mpsc,
	time::{sleep, timeout},
};

/// The most stdout one chunk of `exec_output` carries.
const CHUNK: usize = 64 << 10;
/// The unknown outcome of an exec that used up its own deadline.
pub const DEADLINE: &str = "exec deadline elapsed";

pub struct Exec {
	pub pod: String,
	pub container: String,
	pub command: Vec<String>,
	pub input: Vec<u8>,
	/// Maximum retained bytes per output channel. Excess is drained.
	pub cap: usize,
	pub deadline: Duration,
}
#[derive(Default, Debug)]
pub struct Output {
	pub data: Vec<u8>,
	pub truncated: bool,
}
#[derive(Debug)]
pub enum Outcome {
	Remote(Box<Status>),
	Unknown(String),
}
#[derive(Debug)]
pub struct Execution {
	pub stdout: Output,
	pub stderr: Output,
	pub outcome: Outcome,
}
pub type Watch = BoxStream<'static, Event<Pod>>;

#[async_trait::async_trait]
pub trait KubeTransport: Send + Sync {
	async fn node_memory(&self, _name: &str) -> Result<u64> {
		anyhow::bail!("node allocatable memory unavailable")
	}
	fn namespace(&self, _name: &str) -> Option<Arc<dyn KubeTransport>> {
		None
	}
	async fn volume(&self, _name: &str) -> Result<Option<PersistentVolume>> {
		anyhow::bail!("volume reads unavailable")
	}
	async fn get_claim(&self, _name: &str) -> Result<Option<PersistentVolumeClaim>> {
		anyhow::bail!("claim reads unavailable")
	}
	async fn create_claim(&self, _claim: &PersistentVolumeClaim) -> Result<PersistentVolumeClaim> {
		anyhow::bail!("claim creation unavailable")
	}
	async fn delete_claim(&self, _name: &str, _uid: &str) -> Result<()> {
		anyhow::bail!("claim deletion unavailable")
	}
	async fn patch_claim(&self, _name: &str, _patch: Value) -> Result<PersistentVolumeClaim> {
		anyhow::bail!("claim patch unavailable")
	}
	async fn list_claims(&self, _labels: &str) -> Result<Vec<PersistentVolumeClaim>> {
		anyhow::bail!("claim list unavailable")
	}
	async fn get_storage_class(&self, _name: &str) -> Result<Option<Value>> {
		anyhow::bail!("storage class reads unavailable")
	}
	async fn list_csi_storage_capacities(&self) -> Result<Vec<Value>> {
		anyhow::bail!("storage capacity list unavailable")
	}
	async fn list_nodes(&self) -> Result<Vec<Value>> {
		anyhow::bail!("node list unavailable")
	}
	async fn apply_policy(&self, _policy: &NetworkPolicy) -> Result<()> {
		anyhow::bail!("network policy unavailable")
	}
	async fn create(&self, pod: &Pod) -> Result<Pod>;
	async fn get(&self, name: &str) -> Result<Option<Pod>>;
	async fn list(&self, labels: &str) -> Result<Vec<Pod>>;
	async fn delete(&self, name: &str, uid: &str, deadline: Duration) -> Result<()>;
	async fn patch(&self, name: &str, patch: Value) -> Result<Pod>;
	async fn resize(&self, name: &str, patch: Value) -> Result<Pod>;
	fn watch(&self, labels: &str) -> Watch;
	async fn exec(&self, request: Exec) -> Execution;
	async fn exec_stream(
		&self,
		mut request: Exec,
		mut input: Box<dyn AsyncRead + Send + Unpin>,
	) -> Execution {
		if let Err(e) = input.read_to_end(&mut request.input).await {
			return Execution {
				stdout: Output::default(),
				stderr: Output::default(),
				outcome: Outcome::Unknown(e.to_string()),
			};
		}
		self.exec(request).await
	}
	/// Stream both directions of one exec, including replies before stdin closes.
	async fn exec_duplex(
		&self,
		_request: Exec,
		_input: Box<dyn AsyncRead + Send + Unpin>,
		_stdout: mpsc::Sender<Bytes>,
	) -> Execution {
		Execution {
			stdout: Output::default(),
			stderr: Output::default(),
			outcome: Outcome::Unknown("duplex exec unavailable".into()),
		}
	}
	/// Run an exec and pass its stdout on while it runs. Only the outcome says
	/// whether the bytes passed on are complete, and `stdout` stays empty. The
	/// exec ends when the receiver is gone.
	async fn exec_output(&self, _request: Exec, _stdout: mpsc::Sender<Bytes>) -> Execution {
		Execution {
			stdout: Output::default(),
			stderr: Output::default(),
			outcome: Outcome::Unknown("exec output streaming unavailable".into()),
		}
	}
	/// Run an exec keeping stdin open so caller answers can be relayed while reading stdout lines.
	async fn exec_interactive(
		&self,
		request: Exec,
		on_line: Arc<dyn Fn(Vec<u8>) -> bool + Send + Sync>,
		_answers: tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>,
	) -> Execution {
		let result = self.exec(request).await;
		for line in result.stdout.data.split_inclusive(|&b| b == b'\n') {
			let _ = on_line(line.to_vec());
		}
		result
	}
}

pub struct Pods(Api<Pod>, Client, String);
impl Pods {
	pub fn new(client: Client, namespace: &str) -> Self {
		Self(
			Api::namespaced(client.clone(), namespace),
			client,
			namespace.to_owned(),
		)
	}
	/// Run one exec. Stdout goes to `forward`, or is kept up to `request.cap`.
	async fn attach(
		&self,
		request: Exec,
		input: Box<dyn AsyncRead + Send + Unpin>,
		forward: Option<mpsc::Sender<Bytes>>,
	) -> Execution {
		let mut params = AttachParams::default()
			.container(request.container)
			.stdin(true)
			.stdout(true)
			.stderr(true);
		if forward.is_some() {
			params = params.max_stdout_buf_size(CHUNK);
		}
		let mut stdout = Output::default();
		let mut stderr = Output::default();
		let mut process = None;
		let result = timeout(request.deadline, async {
			let p = process.insert(self.0.exec(&request.pod, request.command, &params).await?);
			let stdin = p.stdin().context("no stdin")?;
			let out = p.stdout().context("no stdout")?;
			let err = p.stderr().context("no stderr")?;
			let status = p.take_status().context("no status channel")?;
			let read = async {
				match forward {
					Some(to) => relay(out, to).await,
					None => drain(out, request.cap, &mut stdout).await,
				}
			};
			exchange(
				stdin,
				input,
				status,
				read,
				drain(err, request.cap, &mut stderr),
			)
			.await
		})
		.await;
		if let Some(p) = process {
			p.abort();
		}
		let outcome = match result {
			Ok(Ok(status)) => Outcome::Remote(Box::new(status)),
			Ok(Err(error)) => Outcome::Unknown(error.to_string()),
			Err(_) => Outcome::Unknown(DEADLINE.into()),
		};
		Execution {
			stdout,
			stderr,
			outcome,
		}
	}
}

#[async_trait::async_trait]
impl KubeTransport for Pods {
	async fn node_memory(&self, name: &str) -> Result<u64> {
		let api: Api<k8s_openapi::api::core::v1::Node> = Api::all(self.1.clone());
		let limits = api
			.get(name)
			.await?
			.status
			.and_then(|s| s.allocatable)
			.context("missing Node allocatable resources")?;
		let memory = &limits.get("memory").context("missing Node memory")?.0;
		crate::task_pods::memory_bytes(memory).context("invalid Node memory quantity")
	}
	fn namespace(&self, name: &str) -> Option<Arc<dyn KubeTransport>> {
		Some(Arc::new(Self::new(self.1.clone(), name)))
	}
	async fn volume(&self, name: &str) -> Result<Option<PersistentVolume>> {
		Ok(Api::all(self.1.clone()).get_opt(name).await?)
	}
	async fn get_claim(&self, name: &str) -> Result<Option<PersistentVolumeClaim>> {
		Ok(Api::namespaced(self.1.clone(), &self.2)
			.get_opt(name)
			.await?)
	}
	async fn create_claim(&self, claim: &PersistentVolumeClaim) -> Result<PersistentVolumeClaim> {
		Ok(Api::namespaced(self.1.clone(), &self.2)
			.create(&Default::default(), claim)
			.await?)
	}
	async fn delete_claim(&self, name: &str, uid: &str) -> Result<()> {
		let params = DeleteParams {
			preconditions: Some(Preconditions {
				uid: Some(uid.into()),
				..Default::default()
			}),
			..Default::default()
		};
		match Api::<PersistentVolumeClaim>::namespaced(self.1.clone(), &self.2)
			.delete(name, &params)
			.await
		{
			Err(kube::Error::Api(s)) if s.code == 404 => Ok(()),
			result => result.map(|_| ()).map_err(Into::into),
		}
	}
	async fn patch_claim(&self, name: &str, patch: Value) -> Result<PersistentVolumeClaim> {
		Ok(
			Api::<PersistentVolumeClaim>::namespaced(self.1.clone(), &self.2)
				.patch(name, &Default::default(), &Patch::Merge(patch))
				.await?,
		)
	}
	async fn list_claims(&self, labels: &str) -> Result<Vec<PersistentVolumeClaim>> {
		Ok(
			Api::<PersistentVolumeClaim>::namespaced(self.1.clone(), &self.2)
				.list(&ListParams::default().labels(labels))
				.await?
				.items,
		)
	}
	async fn get_storage_class(&self, name: &str) -> Result<Option<Value>> {
		let api: Api<k8s_openapi::api::storage::v1::StorageClass> = Api::all(self.1.clone());
		Ok(api
			.get_opt(name)
			.await?
			.map(serde_json::to_value)
			.transpose()?)
	}
	async fn list_csi_storage_capacities(&self) -> Result<Vec<Value>> {
		let api: Api<k8s_openapi::api::storage::v1::CSIStorageCapacity> = Api::all(self.1.clone());
		api.list(&Default::default())
			.await?
			.items
			.into_iter()
			.map(|item| Ok(serde_json::to_value(item)?))
			.collect()
	}
	async fn list_nodes(&self) -> Result<Vec<Value>> {
		let api: Api<k8s_openapi::api::core::v1::Node> = Api::all(self.1.clone());
		api.list(&Default::default())
			.await?
			.items
			.into_iter()
			.map(|item| Ok(serde_json::to_value(item)?))
			.collect()
	}
	async fn apply_policy(&self, policy: &NetworkPolicy) -> Result<()> {
		Api::<NetworkPolicy>::namespaced(self.1.clone(), &self.2)
			.patch(
				&policy.name_any(),
				&kube::api::PatchParams::apply("aidash-runner").force(),
				&Patch::Apply(policy),
			)
			.await?;
		Ok(())
	}
	async fn create(&self, pod: &Pod) -> Result<Pod> {
		Ok(self.0.create(&Default::default(), pod).await?)
	}
	async fn get(&self, name: &str) -> Result<Option<Pod>> {
		Ok(self.0.get_opt(name).await?)
	}
	async fn list(&self, labels: &str) -> Result<Vec<Pod>> {
		Ok(self
			.0
			.list(&ListParams::default().labels(labels))
			.await?
			.items)
	}
	async fn delete(&self, name: &str, uid: &str, deadline: Duration) -> Result<()> {
		timeout(deadline, async {
			let params = DeleteParams {
				preconditions: Some(Preconditions {
					uid: Some(uid.into()),
					..Default::default()
				}),
				..Default::default()
			};
			match self.0.delete(name, &params).await {
				Err(kube::Error::Api(s)) if s.code == 404 => return Ok(()),
				result => {
					result?;
				}
			}
			while let Some(pod) = self.get(name).await? {
				if pod.uid().context("missing Pod UID")? != uid {
					break;
				}
				sleep(Duration::from_millis(250)).await;
			}
			Ok(())
		})
		.await?
	}
	async fn patch(&self, name: &str, patch: Value) -> Result<Pod> {
		Ok(self
			.0
			.patch(name, &Default::default(), &Patch::Merge(patch))
			.await?)
	}
	async fn resize(&self, name: &str, patch: Value) -> Result<Pod> {
		Ok(self
			.0
			.patch_subresource(
				"resize",
				name,
				&Default::default(),
				&Patch::Strategic(patch),
			)
			.await?)
	}
	fn watch(&self, labels: &str) -> Watch {
		let api = self.0.clone();
		let config = watcher::Config::default().labels(labels);
		// Rebuild on errors including HTTP 410 at watch start, as well as
		// in-stream ERROR events. Consumers replace their snapshot on InitDone.
		stream::unfold(
			(api, config, None::<BoxStream<'static, _>>),
			|(api, config, mut current)| async move {
				loop {
					let events = current.get_or_insert_with(|| {
						watcher::watcher(api.clone(), config.clone()).boxed()
					});
					match events.next().await {
						Some(Ok(event)) => return Some((event, (api, config, current))),
						Some(Err(error)) => tracing::warn!(%error,"relisting Pods"),
						None => tracing::warn!("Pod watch ended"),
					}
					current = None;
					sleep(Duration::from_secs(1)).await;
				}
			},
		)
		.boxed()
	}

	async fn exec(&self, mut request: Exec) -> Execution {
		let input = std::io::Cursor::new(std::mem::take(&mut request.input));
		self.exec_stream(request, Box::new(input)).await
	}
	async fn exec_stream(
		&self,
		request: Exec,
		input: Box<dyn AsyncRead + Send + Unpin>,
	) -> Execution {
		self.attach(request, input, None).await
	}
	async fn exec_duplex(
		&self,
		request: Exec,
		input: Box<dyn AsyncRead + Send + Unpin>,
		stdout: mpsc::Sender<Bytes>,
	) -> Execution {
		self.attach(request, input, Some(stdout)).await
	}
	async fn exec_output(&self, mut request: Exec, stdout: mpsc::Sender<Bytes>) -> Execution {
		let input = std::io::Cursor::new(std::mem::take(&mut request.input));
		self.attach(request, Box::new(input), Some(stdout)).await
	}
	async fn exec_interactive(
		&self,
		request: Exec,
		on_line: Arc<dyn Fn(Vec<u8>) -> bool + Send + Sync>,
		mut answers: tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>,
	) -> Execution {
		let params = AttachParams::default()
			.container(request.container)
			.stdin(true)
			.stdout(true)
			.stderr(true);
		let mut stdout = Output::default();
		let mut stderr = Output::default();
		let mut process = None;
		let result = timeout(request.deadline, async {
			let p = process.insert(self.0.exec(&request.pod, request.command, &params).await?);
			let mut stdin = p.stdin().context("no stdin")?;
			let out = p.stdout().context("no stdout")?;
			let err = p.stderr().context("no stderr")?;
			let status = p.take_status().context("no status channel")?;
			stdin.write_all(&request.input).await?;
			stdin.flush().await?;
			let send = async {
				while let Some(msg) = answers.recv().await {
					if stdin.write_all(&msg).await.is_err() || stdin.flush().await.is_err() {
						break;
					}
				}
				let _ = stdin.shutdown().await;
			};
			let read_lines = async {
				let mut reader = tokio::io::BufReader::new(out);
				let mut line = Vec::new();
				loop {
					line.clear();
					let n = tokio::io::AsyncBufReadExt::read_until(&mut reader, b'\n', &mut line)
						.await?;
					if n == 0 {
						return Ok::<_, std::io::Error>(());
					}
					if !on_line(line.clone()) {
						continue;
					}
					let keep = n.min(request.cap.saturating_sub(stdout.data.len()));
					stdout.data.extend_from_slice(&line[..keep]);
					stdout.truncated |= keep < n;
				}
			};
			let wait = async {
				tokio::pin!(status);
				tokio::select! {
					remote = &mut status => remote,
					_ = send => status.await,
				}
			};
			let (remote, out_res, err_res) =
				tokio::join!(wait, read_lines, drain(err, request.cap, &mut stderr));
			out_res?;
			err_res?;
			remote.context("exec disconnected without remote status")
		})
		.await;
		if let Some(p) = process {
			p.abort();
		}
		let outcome = match result {
			Ok(Ok(status)) => Outcome::Remote(Box::new(status)),
			Ok(Err(error)) => Outcome::Unknown(error.to_string()),
			Err(_) => Outcome::Unknown(DEADLINE.into()),
		};
		Execution {
			stdout,
			stderr,
			outcome,
		}
	}
}

async fn drain(
	mut pipe: impl AsyncRead + Unpin,
	cap: usize,
	out: &mut Output,
) -> std::io::Result<()> {
	let mut buf = [0; 8192];
	loop {
		let n = pipe.read(&mut buf).await?;
		if n == 0 {
			return Ok(());
		}
		let keep = n.min(cap - out.data.len());
		out.data.extend_from_slice(&buf[..keep]);
		out.truncated |= keep < n;
	}
}

/// Pass stdout on as it arrives. A receiver that is gone ends the exec at once,
/// also while the process writes nothing.
async fn relay(mut pipe: impl AsyncRead + Unpin, to: mpsc::Sender<Bytes>) -> std::io::Result<()> {
	let gone = || std::io::Error::from(std::io::ErrorKind::BrokenPipe);
	let mut buf = vec![0; CHUNK];
	loop {
		let n = tokio::select! {
			n = pipe.read(&mut buf) => n?,
			_ = to.closed() => return Err(gone()),
		};
		if n == 0 {
			return Ok(());
		}
		to.send(Bytes::copy_from_slice(&buf[..n]))
			.await
			.map_err(|_| gone())?;
	}
}

/// Feed stdin while both outputs are read to their end. A failed reader ends
/// the exchange without waiting for the process.
async fn exchange(
	mut stdin: impl AsyncWrite + Unpin,
	mut input: impl AsyncRead + Unpin,
	status: impl Future<Output = Option<Status>>,
	stdout: impl Future<Output = std::io::Result<()>>,
	stderr: impl Future<Output = std::io::Result<()>>,
) -> Result<Status> {
	let send = async {
		let result = tokio::io::copy(&mut input, &mut stdin).await;
		let close = stdin.shutdown().await;
		result.and(close)
	};
	let wait = async {
		tokio::pin!(status);
		let remote = tokio::select! {
			remote = &mut status => remote,
			written = send => {
				// A cache hit can close stdin before consuming any data.
				if let Err(error) = written {
					tracing::debug!(%error, "remote stdin closed")
				}
				status.await
			}
		};
		Ok(remote)
	};
	let (remote, (), ()) = tokio::try_join!(wait, stdout, stderr)?;
	remote.context("exec disconnected without remote status")
}

#[cfg(test)]
mod tests {
	use super::*;
	use tokio::io::duplex;
	#[tokio::test]
	async fn full_duplex_half_close_and_cache_hit() {
		for early in [false, true] {
			let (stdin, mut input) = duplex(4);
			let (stdout, mut out) = duplex(4);
			let (stderr, mut err) = duplex(4);
			let remote = async move {
				out.write_all(b"stdout payload").await.unwrap();
				err.write_all(b"stderr payload").await.unwrap();
				if !early {
					let mut data = Vec::new();
					input.read_to_end(&mut data).await.unwrap();
					assert_eq!(data, vec![3; 4096]);
				}
				Some(Status {
					status: Some("Success".into()),
					..Default::default()
				})
			};
			let (mut a, mut b) = Default::default();
			let status = timeout(
				Duration::from_secs(3),
				exchange(
					stdin,
					&[3; 4096][..],
					remote,
					drain(stdout, 6, &mut a),
					drain(stderr, 6, &mut b),
				),
			)
			.await
			.unwrap()
			.unwrap();
			assert_eq!(status.status.as_deref(), Some("Success"));
			assert_eq!(a.data, b"stdout");
			assert_eq!(b.data, b"stderr");
			assert!(a.truncated && b.truncated);
		}
	}
	#[tokio::test]
	async fn missing_status_is_not_success() {
		let mut out = Output::default();
		let result = exchange(
			tokio::io::sink(),
			&b""[..],
			async { None },
			drain(&b"ok"[..], 8, &mut out),
			async { Ok(()) },
		)
		.await;
		assert!(result.is_err());
		assert_eq!(out.data, b"ok");
	}

	#[tokio::test]
	async fn stdout_is_passed_on_before_the_process_ends() {
		let (mut process, stdout) = duplex(CHUNK);
		let (to, mut chunks) = mpsc::channel(1);
		let (exit, status) = tokio::sync::oneshot::channel();
		let exec = tokio::spawn(async move {
			exchange(
				tokio::io::sink(),
				&b""[..],
				async { status.await.ok() },
				relay(stdout, to),
				async { Ok(()) },
			)
			.await
		});
		process.write_all(b"first").await.unwrap();
		assert_eq!(chunks.recv().await.unwrap(), "first");
		process.write_all(b"second").await.unwrap();
		assert_eq!(chunks.recv().await.unwrap(), "second");
		assert!(!exec.is_finished());
		drop(process);
		assert!(chunks.recv().await.is_none());
		exit.send(Status::default()).unwrap();
		assert!(exec.await.unwrap().is_ok());
	}

	#[tokio::test]
	async fn an_idle_process_ends_with_its_reader() {
		let (_process, stdout) = duplex(CHUNK);
		let (to, chunks) = mpsc::channel(1);
		drop(chunks);
		let result = timeout(
			Duration::from_secs(3),
			exchange(
				tokio::io::sink(),
				&b""[..],
				std::future::pending(),
				relay(stdout, to),
				async { Ok(()) },
			),
		);
		assert!(result.await.unwrap().is_err());
	}

	#[tokio::test]
	async fn gone_relists_before_resuming() {
		use axum::{
			body::Body,
			http::{Request, Response},
		};
		use std::sync::{
			Arc,
			atomic::{AtomicUsize, Ordering},
		};
		let step = Arc::new(AtomicUsize::new(0));
		let service = tower::service_fn(move |req: Request<kube::client::Body>| {
			let n = step.fetch_add(1, Ordering::SeqCst);
			async move {
				let url = req.uri().to_string();
				assert!(url.contains("/namespaces/sandbox/pods"));
				let data = match n {
					0 | 2 => {
						assert!(!url.contains("watch=true"));
						format!(
							r#"{{"kind":"PodList","apiVersion":"v1","metadata":{{"resourceVersion":"{}"}},"items":[]}}"#,
							n + 1
						)
					}
					1 => {
						assert!(url.contains("resourceVersion=1"));
						r#"{"type":"ERROR","object":{"kind":"Status","apiVersion":"v1","code":410,"reason":"Expired","message":"old","status":"Failure"}}"#.to_string()
					}
					_ => {
						assert!(url.contains("resourceVersion=3"));
						r#"{"type":"ADDED","object":{"kind":"Pod","apiVersion":"v1","metadata":{"name":"after","resourceVersion":"4"}}}"#.to_string()
					}
				};
				Ok::<_, std::convert::Infallible>(Response::new(Body::from(data + "\n")))
			}
		});
		let pods = Pods::new(Client::new(service, "sandbox"), "sandbox");
		let mut events = pods.watch("app=runner");
		timeout(Duration::from_secs(6), async {
			for _ in 0..2 {
				assert!(matches!(events.next().await, Some(Event::Init)));
				assert!(matches!(events.next().await, Some(Event::InitDone)));
			}
			assert!(matches!(events.next().await,Some(Event::Apply(p)) if p.name_any()=="after"));
		})
		.await
		.unwrap();
	}
}
