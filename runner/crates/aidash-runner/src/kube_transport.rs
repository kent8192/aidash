//! Namespaced Pod transport. Only a remote Status proves the outcome of an exec.
use anyhow::{Context, Result};
use futures::{
	StreamExt,
	stream::{self, BoxStream},
};
use k8s_openapi::{api::core::v1::Pod, apimachinery::pkg::apis::meta::v1::Status};
use kube::{
	Api, Client, ResourceExt,
	api::{AttachParams, DeleteParams, ListParams, Patch, Preconditions},
	runtime::watcher::{self, Event},
};
use serde_json::Value;
use std::time::Duration;
use tokio::{
	io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
	time::{sleep, timeout},
};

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
	async fn create(&self, pod: &Pod) -> Result<Pod>;
	async fn get(&self, name: &str) -> Result<Option<Pod>>;
	async fn list(&self, labels: &str) -> Result<Vec<Pod>>;
	async fn delete(&self, name: &str, uid: &str, deadline: Duration) -> Result<()>;
	async fn patch(&self, name: &str, patch: Value) -> Result<Pod>;
	async fn resize(&self, name: &str, patch: Value) -> Result<Pod>;
	fn watch(&self, labels: &str) -> Watch;
	async fn exec(&self, request: Exec) -> Execution;
}

pub struct Pods(Api<Pod>);
impl Pods {
	pub fn new(client: Client, namespace: &str) -> Self {
		Self(Api::namespaced(client, namespace))
	}
}

#[async_trait::async_trait]
impl KubeTransport for Pods {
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

	async fn exec(&self, request: Exec) -> Execution {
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
			let stdin = p.stdin().context("no stdin")?;
			let out = p.stdout().context("no stdout")?;
			let err = p.stderr().context("no stderr")?;
			let status = p.take_status().context("no status channel")?;
			exchange(
				stdin,
				out,
				err,
				status,
				&request.input,
				request.cap,
				(&mut stdout, &mut stderr),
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
			Err(_) => Outcome::Unknown("exec deadline elapsed".into()),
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

async fn exchange(
	mut stdin: impl AsyncWrite + Unpin,
	stdout: impl AsyncRead + Unpin,
	stderr: impl AsyncRead + Unpin,
	status: impl Future<Output = Option<Status>>,
	input: &[u8],
	cap: usize,
	outputs: (&mut Output, &mut Output),
) -> Result<Status> {
	let send = async {
		let result = stdin.write_all(input).await;
		let close = stdin.shutdown().await;
		result.and(close)
	};
	let wait = async {
		tokio::pin!(status);
		tokio::select! {
		remote=&mut status=>remote,
		written=send=>{
		// A cache hit can close stdin before consuming any data.
		if let Err(error)=written{tracing::debug!(%error,"remote stdin closed")}
		status.await
		}
		}
	};
	let (remote, out, err) = tokio::join!(
		wait,
		drain(stdout, cap, outputs.0),
		drain(stderr, cap, outputs.1)
	);
	out?;
	err?;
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
					stdout,
					stderr,
					remote,
					&[3; 4096],
					6,
					(&mut a, &mut b),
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
		let (mut a, mut b) = Default::default();
		let result = exchange(
			tokio::io::sink(),
			&b"ok"[..],
			tokio::io::empty(),
			async { None },
			b"",
			8,
			(&mut a, &mut b),
		)
		.await;
		assert!(result.is_err());
		assert_eq!(a.data, b"ok");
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
