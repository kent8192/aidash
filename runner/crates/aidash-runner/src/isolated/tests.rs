use super::*;
use crate::kube_transport::{Exec, Execution, KubeTransport, Outcome, Output, Watch};
use k8s_openapi::{api::networking::v1::NetworkPolicy, apimachinery::pkg::apis::meta::v1::Status};
use std::{
	collections::{HashMap, HashSet},
	sync::{
		Arc, LazyLock, Mutex,
		atomic::{AtomicBool, Ordering},
	},
};
use tokio::{sync::oneshot, task::JoinHandle, time::timeout};

type Hook = (oneshot::Sender<()>, oneshot::Receiver<()>);
static HOOKS: LazyLock<Mutex<HashMap<(Pause, Uuid), Hook>>> = LazyLock::new(Default::default);

/// Stop here while a test holds this submission.
pub(super) async fn pause(at: Pause, operation: Uuid) {
	let hook = HOOKS.lock().unwrap().remove(&(at, operation));
	if let Some((reached, release)) = hook {
		let _ = reached.send(());
		let _ = release.await;
	}
}

static FULL: LazyLock<Mutex<HashSet<PathBuf>>> = LazyLock::new(Default::default);

/// Refuse a write below a state volume that a test filled.
pub(super) fn space(path: &Path) -> std::io::Result<()> {
	if FULL
		.lock()
		.unwrap()
		.iter()
		.any(|root| path.starts_with(root))
	{
		return Err(std::io::ErrorKind::StorageFull.into());
	}
	Ok(())
}

/// Holds one submission at `at`. Dropping it lets the submission go on and
/// forgets a point that was never reached.
struct Held {
	key: (Pause, Uuid),
	reached: oneshot::Receiver<()>,
	_release: oneshot::Sender<()>,
}
impl Held {
	fn new(at: Pause, operation: Uuid) -> Self {
		let (entered, reached) = oneshot::channel();
		let (release, released) = oneshot::channel();
		let key = (at, operation);
		HOOKS.lock().unwrap().insert(key, (entered, released));
		Self {
			key,
			reached,
			_release: release,
		}
	}
	/// Wait until `worker` is held. A worker that ends first fails the test.
	async fn reached<T: std::fmt::Debug>(&mut self, worker: &mut JoinHandle<T>) {
		timeout(Duration::from_secs(10), async {
			tokio::select! {
				biased;
				reached = &mut self.reached => reached.unwrap(),
				ended = worker => panic!("the worker ended before the hook: {ended:?}"),
			}
		})
		.await
		.expect("the worker neither reached the hook nor ended");
	}
}
impl Drop for Held {
	fn drop(&mut self) {
		HOOKS.lock().unwrap().remove(&self.key);
	}
}

#[test]
fn document_dispatch_rejects_command_and_page_injection() {
	let command = |operation: V| {
		serde_json::from_value(operation)
			.map_err(|_| bad())
			.and_then(|operation| document_command(&operation))
	};
	for op in [
		json!({"kind":"shell"}),
		json!({"kind":"extract","mode":"all","command":"sh"}),
		json!({"kind":"render","page":"1; id","options":{}}),
		json!({"kind":"render","page":1,"options":{"a":"b".repeat(8192)}}),
		json!({"kind":"documents","action":"read","output":"../escape.txt"}),
		json!({"kind":"documents","action":"read","output":"report.docx"}),
		json!({"kind":"documents","action":"create","output":"report.txt"}),
	] {
		assert!(command(op.clone()).is_err(), "{op}");
	}
	let (args, outputs) = command(json!({"kind":"extract","mode":"count"})).unwrap();
	assert_eq!(args, ["python3", "-I", "/opt/aidash/extract.py", "--count"]);
	assert_eq!(outputs, ["extracted.txt", "outline.json"]);
	let (args, _) = command(json!({"kind":"extract","mode":25})).unwrap();
	assert_eq!(args[3..], ["25"]);
	let (args, outputs) = command(json!({"kind":"render","page":1,"options":{"dpi":150}})).unwrap();
	assert_eq!(args, [SANDBOX_TOOLS, "render", "1", "eyJkcGkiOjE1MH0"]);
	assert_eq!(outputs, ["page.png"]);
	let (args, outputs) =
		command(json!({"kind":"render_office","page":2,"options":{},"format":"xlsx"})).unwrap();
	assert_eq!(args[5..], ["xlsx", "2", "{}"]);
	assert_eq!(outputs, ["document.pdf"]);
	let (args, outputs) =
		command(json!({"kind":"documents","action":"create","output":"a.pdf"})).unwrap();
	// Without the variable the script accepts no source outside /work.
	assert_eq!(args[..2], ["/usr/bin/env", "AIDASH_ISOLATED_DOCUMENT=1"]);
	assert_eq!(args[5..], ["create", "/references/original", "a.pdf"]);
	assert_eq!(outputs, ["a.pdf"]);
}

#[derive(Clone, Default)]
struct RaceKube {
	pods: Arc<Mutex<HashMap<String, Pod>>>,
	executions: Arc<std::sync::atomic::AtomicUsize>,
	terminated_uids: Arc<Mutex<Vec<String>>>,
}

#[async_trait::async_trait]
impl KubeTransport for RaceKube {
	fn namespace(&self, _: &str) -> Option<Arc<dyn KubeTransport>> {
		Some(Arc::new(self.clone()))
	}
	async fn create(&self, pod: &Pod) -> anyhow::Result<Pod> {
		let name = pod.metadata.name.clone().unwrap();
		{
			let pods = self.pods.lock().unwrap();
			if pods.contains_key(&name) {
				return Err(kube::Error::Api(Box::new(kube::core::Status {
					code: 409,
					reason: "AlreadyExists".into(),
					message: format!("pods \"{name}\" already exists"),
					..Default::default()
				}))
				.into());
			}
		}
		let mut p = pod.clone();
		p.metadata.uid = Some(Uuid::new_v4().to_string());
		p.metadata.resource_version = Some("1".into());
		p.spec.get_or_insert_default().node_name = Some("test".into());
		p.status = Some(serde_json::from_value(json!({
			"phase": "Running",
			"conditions": [{"type": "Ready", "status": "True"}],
			"containerStatuses": [{
				"name": "execution",
				"ready": true,
				"restartCount": 0,
				"image": "runner",
				"imageID": "runner",
				"containerID": format!("containerd://{}", "a".repeat(64)),
				"state": {"running": {}}
			}]
		}))?);
		self.pods.lock().unwrap().insert(name, p.clone());
		Ok(p)
	}
	async fn get(&self, name: &str) -> anyhow::Result<Option<Pod>> {
		Ok(self.pods.lock().unwrap().get(name).cloned())
	}
	async fn list(&self, labels: &str) -> anyhow::Result<Vec<Pod>> {
		if labels.contains("guard") {
			let guard: Pod = serde_json::from_value(json!({
				"metadata": {"name": "guard", "uid": "guard-uid"},
				"spec": {"nodeName": "test"},
				"status": {"phase": "Running", "conditions": [{"type": "Ready", "status": "True"}]}
			}))?;
			return Ok(vec![guard]);
		}
		Ok(self.pods.lock().unwrap().values().cloned().collect())
	}
	async fn delete(&self, name: &str, uid: &str, _: Duration) -> anyhow::Result<()> {
		let mut pods = self.pods.lock().unwrap();
		let Some(pod) = pods.get_mut(name) else {
			return Ok(());
		};
		if !uid.is_empty() && pod.metadata.uid.as_deref() != Some(uid) {
			return Ok(());
		}
		if pod.metadata.finalizers.iter().flatten().next().is_none() {
			pods.remove(name);
			return Ok(());
		}
		// A finalizer keeps the Pod readable after its container has ended.
		pod.metadata.deletion_timestamp =
			Some(serde_json::from_value(json!("2026-12-01T00:00:05Z"))?);
		let ended: Vec<V> = pod
			.spec
			.iter()
			.flat_map(|spec| &spec.containers)
			.map(|container| {
				json!({
					"name": container.name,
					"ready": false,
					"restartCount": 0,
					"image": "runner",
					"imageID": "runner",
					"containerID": format!("containerd://{}", "a".repeat(64)),
					"state": {"terminated": {"exitCode": 137, "finishedAt": "2026-12-01T00:00:07Z"}}
				})
			})
			.collect();
		pod.status = Some(serde_json::from_value(json!({
			"phase": "Failed",
			"startTime": "2026-12-01T00:00:00Z",
			"containerStatuses": ended
		}))?);
		anyhow::bail!("the Pod still exists")
	}
	async fn patch(&self, name: &str, patch: V) -> anyhow::Result<Pod> {
		let mut pods = self.pods.lock().unwrap();
		let pod = pods
			.get_mut(name)
			.ok_or_else(|| anyhow::anyhow!("missing pod"))?;
		if let Some(finalizers) = patch["metadata"].get("finalizers") {
			pod.metadata.finalizers = serde_json::from_value(finalizers.clone())?;
			if pod.metadata.finalizers.iter().flatten().next().is_none()
				&& pod.metadata.deletion_timestamp.is_some()
			{
				return Ok(pods.remove(name).unwrap());
			}
		}
		Ok(pod.clone())
	}
	async fn resize(&self, name: &str, patch: V) -> anyhow::Result<Pod> {
		self.patch(name, patch).await
	}
	fn watch(&self, _: &str) -> Watch {
		Box::pin(futures::stream::pending())
	}
	async fn apply_policy(&self, _: &NetworkPolicy) -> anyhow::Result<()> {
		Ok(())
	}
	async fn exec(&self, r: Exec) -> Execution {
		let cmd = r.command.join(" ");
		let payload = if cmd == "/opt/aidash/aidash-node-guard --capabilities" {
			json!({"protocol_version":"1.0.0","capabilities":["limits","freeze","read","terminate","v2_limits","v2_ready","node-cache","space-stream"]})
		} else if cmd == "/opt/aidash/aidash-sandbox-tools --capabilities" {
			json!({"protocol_version":"1.0.0","capabilities":["render","overlay","browser"]})
		} else if cmd.contains("aidash-node-guard") {
			let req: V = serde_json::from_slice(&r.input).unwrap_or_default();
			match req["action"].as_str().unwrap_or("") {
				"limits" => {
					json!({"cpu":2.0,"memory_bytes":2147483648_u64,"processes":128,"host_tasks":512,"swap_bytes":0,"working_bytes":4096,"temporary_bytes":4096})
				}
				"freeze" => {
					json!({"writer_frozen":true,"pod_uid":req["pod_uid"],"container_id":req["container_id"]})
				}
				// Admission reads a frozen writer's clock; an extraction, its text.
				"read" => json!({"data": STANDARD.encode(b"1")}),
				"terminate" => {
					if let Some(uid) = req["pod_uid"].as_str() {
						self.terminated_uids.lock().unwrap().push(uid.to_owned());
					}
					json!({"termination_confirmed":true})
				}
				_ => json!({}),
			}
		} else if cmd.contains("probe.py") {
			json!({"protocol":"aidash-admission-probe/2","kernel":"gVisor","python":"3.12.0","uid":10000,"process_limit":128,"physical_page_size":4096,"service_account_absent":true,"host_sockets_absent":true,"root_read_only":true,"egress_denied":{"1.1.1.1":true,"169.254.169.254":true},"environment":[],"disk_enforced":{"/work":true,"/tmp":true},"guest_capacity_target":112,"guest_capacity_verified":112,"fork_probe_limit":8,"fork_denied":true,"fork_error":"EAGAIN","children_before_limit":7,"base_packages":{}})
		} else if cmd.contains("extract.py") {
			self.executions
				.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
			json!({"state":"ready","units":1,"output":"extracted.txt"})
		} else {
			json!({})
		};
		Execution {
			stdout: Output {
				data: serde_json::to_vec(&payload).unwrap(),
				truncated: false,
			},
			stderr: Output::default(),
			outcome: Outcome::Remote(Box::new(Status {
				status: Some("Success".into()),
				..Default::default()
			})),
		}
	}
}

/// An admitted controller. The race tests submit work, which a closed
/// admission would refuse before it reaches any hook.
async fn admitted(kube: &RaceKube, root: &Path) -> Arc<Controller> {
	let config = json!({
		"runtime_class": "runsc",
		"image": "runner",
		"resolved_image_source": "imageVolume",
		"node_guard": {"namespace": "guard", "selector": "app=node-guard"},
		"cpu": 2,
		"host_tasks": 512,
		"processes": 128,
		"memory_bytes": 2147483648_u64,
		"working_bytes": 4096,
		"temporary_bytes": 4096,
		"output_bytes": 4096,
		"disk_limit_percent": 100,
	});
	let controller = Arc::new(Controller::new(Arc::new(kube.clone()), root.into(), config));
	controller.initialize().await.unwrap();
	assert!(controller.admitted(), "admission closed");
	controller
}

/// An extraction of `payload`, with its first `sent` bytes as the chunk.
fn extraction(operation: Uuid, payload: &[u8], sent: usize) -> DocumentJob {
	serde_json::from_value(json!({
		"profile": "document",
		"operation_id": operation,
		"usage_tenant": "tenant",
		"seconds": 30,
		"output_bytes": 1024,
		"disk_bytes": 2048,
		"operation": {"kind": "extract", "mode": "count"},
		"input": {
			"path": "original",
			"size": payload.len(),
			"digest": hex::encode(Sha256::digest(payload)),
		},
		"chunk": {"offset": 0, "data": STANDARD.encode(&payload[..sent])},
	}))
	.unwrap()
}

fn submit(controller: &Arc<Controller>, job: DocumentJob) -> JoinHandle<Reply<IsolatedReceipt>> {
	let controller = Arc::clone(controller);
	tokio::spawn(async move { controller.submit_document(job).await })
}

/// Fails instead of waiting for a lock that a held submission must not keep.
async fn promptly<T>(call: impl Future<Output = Reply<T>>) -> T {
	timeout(Duration::from_secs(3), call)
		.await
		.expect("blocked by a held submission")
		.unwrap()
}

#[tokio::test]
async fn a_legacy_document_is_neither_absent_nor_available_for_resubmission() {
	let root = tempfile::tempdir().unwrap();
	let op = Uuid::new_v4();
	let path = root.path().join(format!("{op}.json"));
	let previous = json!({"operation_id":op,"status":"running","termination_confirmed":false});
	// Seed legacy evidence BEFORE Controller::initialize() / admission so
	// startup recovery is exercised against preexisting old records (#2222).
	save(&path, &previous).unwrap();
	let raw_before = std::fs::read(&path).unwrap();

	let kube = RaceKube::default();
	let config = json!({
		"runtime_class": "runsc",
		"image": "runner",
		"resolved_image_source": "imageVolume",
		"node_guard": {"namespace": "guard", "selector": "app=node-guard"},
		"cpu": 2,
		"host_tasks": 512,
		"processes": 128,
		"memory_bytes": 2147483648_u64,
		"working_bytes": 4096,
		"temporary_bytes": 4096,
		"output_bytes": 4096,
		"disk_limit_percent": 100,
	});
	let controller = Arc::new(Controller::new(
		Arc::new(kube),
		root.path().to_path_buf(),
		config,
	));
	controller.initialize().await.unwrap();
	assert!(controller.admitted(), "admission closed");
	assert_eq!(std::fs::read(&path).unwrap(), raw_before);

	for result in [
		controller.document(op).await.map(|_| ()),
		controller.cancel_document(op, None).await.map(|_| ()),
		controller
			.submit_document(extraction(op, b"hello", 5))
			.await
			.map(|_| ()),
		controller
			.acknowledge_document(
				op,
				DocumentAck {
					result_digest: "proof".into(),
				},
			)
			.await
			.map(|_| ()),
		controller
			.document_output(
				op,
				OutputName::try_from("extracted.txt".to_owned()).unwrap(),
				0,
			)
			.await
			.map(|_| ()),
	] {
		assert_eq!(
			result.unwrap_err().code(),
			&ExecutionPodErrorCode::PodUnavailable
		);
	}
	assert_eq!(std::fs::read(&path).unwrap(), raw_before);
	assert_eq!(read(&path).unwrap(), previous);
	assert!(
		!controller
			.isolated_root()
			.join(format!("document-{op}.json"))
			.exists()
	);

	// An unrelated new Document starts and settles normally alongside legacy evidence.
	let fresh = Uuid::new_v4();
	let started = controller
		.submit_document(extraction(fresh, b"hello", 5))
		.await
		.unwrap();
	assert_eq!(started.operation_id, fresh);
	assert_eq!(started.status, "completed");
	assert_eq!(std::fs::read(&path).unwrap(), raw_before);
}

#[tokio::test]
async fn worker_settlement_preserves_confirmed_cancellation_receipt() {
	let root = tempfile::tempdir().unwrap();
	let controller = admitted(&RaceKube::default(), root.path()).await;
	let op = Uuid::new_v4();
	let mut held = Held::new(Pause::Settle, op);
	let mut worker = submit(&controller, extraction(op, b"hello", 5));
	held.reached(&mut worker).await;

	// The worker saw no cancellation; complete one before it settles.
	let cancelled = promptly(controller.cancel_document(op, None)).await;
	assert_eq!(cancelled.status, "cancelled");
	assert!(cancelled.termination_confirmed);
	assert!(cancelled.result_digest.is_some());

	// Resume worker settlement: it must keep the confirmed receipt unchanged.
	drop(held);
	assert_eq!(worker.await.unwrap().unwrap(), cancelled);
	assert_eq!(controller.document(op).await.unwrap(), cancelled);
}

#[tokio::test]
async fn verify_input_digest_runs_outside_isolated_lock_and_fences_cancel() {
	let root = tempfile::tempdir().unwrap();
	let kube = RaceKube::default();
	let controller = admitted(&kube, root.path()).await;
	let op_a = Uuid::new_v4();
	let mut held = Held::new(Pause::Verify, op_a);
	let mut worker = submit(&controller, extraction(op_a, &[b'X'; 8192], 8192));
	held.reached(&mut worker).await;

	// The callers wait for a job that runs, and know no other word for it.
	assert_eq!(promptly(controller.document(op_a)).await.status, "running");
	// Unrelated job B can stage, cancel, and ACK while job A is verifying!
	let op_b = Uuid::new_v4();
	let staged = promptly(controller.submit_document(extraction(op_b, b"unrelated-doc", 4))).await;
	assert_eq!(staged.status, "awaiting_files");
	let cancelled = promptly(controller.cancel_document(op_b, None)).await;
	assert_eq!(cancelled.status, "cancelled");
	assert!(cancelled.termination_confirmed);
	let ack = DocumentAck {
		result_digest: cancelled.result_digest.unwrap(),
	};
	assert!(
		promptly(controller.acknowledge_document(op_b, ack))
			.await
			.acknowledged
	);

	// Cancel job A while its verifier is still parked.
	let cancelled = promptly(controller.cancel_document(op_a, None)).await;
	assert_eq!(cancelled.status, "cancelled");
	assert!(cancelled.termination_confirmed);

	// Resume job A's verifier: it must NOT dispatch a Pod and must preserve the cancelled receipt.
	drop(held);
	assert_eq!(worker.await.unwrap().unwrap(), cancelled);
	assert!(
		kube.pods.lock().unwrap().is_empty(),
		"cancelled job must not dispatch after paused verification"
	);
}

async fn http_exchange(
	addr: std::net::SocketAddr,
	method: &str,
	path: &str,
	body: Option<&V>,
) -> (u16, V) {
	use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
	let payload = body
		.map(|v| serde_json::to_vec(v).unwrap())
		.unwrap_or_default();
	let request = format!(
		"{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
		payload.len()
	);
	let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
	stream.write_all(request.as_bytes()).await.unwrap();
	stream.write_all(&payload).await.unwrap();
	let mut raw = Vec::new();
	stream.read_to_end(&mut raw).await.unwrap();
	let split = raw
		.windows(4)
		.position(|w| w == b"\r\n\r\n")
		.expect("missing HTTP header terminator");
	let head = std::str::from_utf8(&raw[..split]).unwrap();
	let status: u16 = head
		.lines()
		.next()
		.unwrap()
		.split_whitespace()
		.nth(1)
		.unwrap()
		.parse()
		.unwrap();
	let json: V = serde_json::from_slice(&raw[split + 4..]).unwrap();
	(status, json)
}

#[tokio::test]
async fn a_full_state_volume_only_delays_how_an_operation_ends() {
	for at in [Pause::Verify, Pause::CreateIntent, Pause::Settle] {
		let root = tempfile::tempdir().unwrap();
		let kube = RaceKube::default();
		let controller = admitted(&kube, root.path()).await;
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let addr = listener.local_addr().unwrap();
		let server = tokio::spawn(
			axum::serve(
				listener,
				crate::routes(controller.clone())
					.layer(axum::Extension(crate::listener::Access::Full)),
			)
			.into_future(),
		);

		let op = Uuid::new_v4();
		let payload = b"hello world";
		// Multi-chunk submission exercises replay from offset 0 after a Verify ENOSPC.
		let chunk0 = serde_json::to_value(extraction(op, payload, 5)).unwrap();
		let mut chunk1 = extraction(op, payload, payload.len());
		chunk1.chunk = Some(InputChunk {
			offset: 5,
			data: STANDARD.encode(&payload[5..]),
		});
		let chunk1 = serde_json::to_value(chunk1).unwrap();

		let (s0, r0) = http_exchange(addr, "POST", "/v2/document-jobs", Some(&chunk0)).await;
		assert_eq!((s0, r0["status"].as_str()), (200, Some("awaiting_files")));

		let mut held = Held::new(at, op);
		let mut worker = tokio::spawn(async move {
			http_exchange(addr, "POST", "/v2/document-jobs", Some(&chunk1)).await
		});
		held.reached(&mut worker).await;

		// Simulate a concurrent replay arriving while Pause::Verify or Pause::CreateIntent
		// is held: it sees status="running" (no disk_wait_reason) so a Server caller
		// clears dispatch_pending and switches to poll-only GET reconciliation.
		if matches!(at, Pause::Verify | Pause::CreateIntent) {
			let (ov_status, ov_body) =
				http_exchange(addr, "POST", "/v2/document-jobs", Some(&chunk0)).await;
			assert_eq!(ov_status, 200, "{ov_body}");
			assert_eq!(ov_body["status"], "running", "{ov_body}");
			assert!(ov_body.get("disk_wait_reason").is_none(), "{ov_body}");
		}

		FULL.lock().unwrap().insert(root.path().into());
		drop(held);

		// The HTTP handler must return 507 runner_disk_full immediately instead of blocking.
		let (status, refusal) = timeout(Duration::from_secs(3), worker)
			.await
			.expect("POST /v2/document-jobs blocked on full state volume")
			.unwrap();
		assert_eq!(status, 507, "{refusal}");
		assert_eq!(refusal["code"], "runner_disk_full", "{refusal}");

		// GET reports the non-terminal status together with disk_wait_reason.
		let job_path = format!("/v2/document-jobs/{op}");
		let (get_status, receipt) = http_exchange(addr, "GET", &job_path, None).await;
		assert_eq!(get_status, 200, "{receipt}");
		assert_eq!(receipt["termination_confirmed"], false, "{receipt}");
		assert!(
			receipt["disk_wait_reason"].as_str().is_some(),
			"expected disk_wait_reason while volume is full: {receipt}"
		);
		if at == Pause::Settle {
			assert_eq!(receipt["status"], "finishing", "{receipt}");
		} else {
			assert_eq!(receipt["status"], "running", "{receipt}");
		}

		// Replaying POST from chunk 0 while disk is still full also returns 507 promptly
		// and does not re-execute completed work.
		let (replay_status, replay_body) = timeout(
			Duration::from_secs(3),
			http_exchange(addr, "POST", "/v2/document-jobs", Some(&chunk0)),
		)
		.await
		.expect("replay POST blocked on full state volume");
		assert_eq!(replay_status, 507, "{replay_body}");
		assert_eq!(replay_body["code"], "runner_disk_full", "{replay_body}");
		let expected_before_free = usize::from(at == Pause::Settle);
		assert_eq!(
			kube.executions.load(std::sync::atomic::Ordering::SeqCst),
			expected_before_free
		);
		if at == Pause::CreateIntent {
			assert!(
				kube.pods.lock().unwrap().is_empty(),
				"no Pod may be created while create-intent write hits ENOSPC"
			);
			assert!(
				!root
					.path()
					.join("isolated-intents")
					.join(format!("{op}.json"))
					.exists(),
				"failed create-intent write must not leave an intent file on disk"
			);
		}

		// Once disk room returns, poll-only GET (with ZERO additional POSTs)
		// observes completion from the Runner's own background continuation,
		// executing the sandbox exactly once for both Pause::Verify and Pause::Settle.
		FULL.lock().unwrap().remove(root.path());
		let settled = timeout(Duration::from_secs(10), async {
			loop {
				let (s, body) = http_exchange(addr, "GET", &job_path, None).await;
				assert_eq!(s, 200, "{body}");
				if body["termination_confirmed"] == true {
					break body;
				}
				tokio::time::sleep(Duration::from_millis(100)).await;
			}
		})
		.await
		.expect("background disk-wait continuation did not finish after disk freed");
		assert_eq!(settled["status"], "completed", "{settled}");
		assert_eq!(settled["termination_confirmed"], true, "{settled}");
		assert!(settled.get("disk_wait_reason").is_none(), "{settled}");
		assert_eq!(
			kube.executions.load(std::sync::atomic::Ordering::SeqCst),
			1,
			"operation must execute exactly once"
		);
		let (post_status, post_get) =
			http_exchange(addr, "POST", "/v2/document-jobs", Some(&chunk0)).await;
		assert_eq!(post_status, 200);
		assert_eq!(post_get, settled);
		assert_eq!(
			kube.executions.load(std::sync::atomic::Ordering::SeqCst),
			1,
			"post-settlement replay must not re-execute"
		);

		server.abort();
	}
}

#[tokio::test]
async fn outputs_are_written_once_there_is_space() {
	let root = tempfile::tempdir().unwrap();
	let controller = admitted(&RaceKube::default(), root.path()).await;
	let op = Uuid::new_v4();
	let outputs = json!({"object": STANDARD.encode("text")});
	FULL.lock().unwrap().insert(root.path().into());
	let full = controller.save_outputs(op, &outputs).unwrap_err();
	assert_eq!(full.code(), &ExecutionPodErrorCode::RunnerDiskFull);
	FULL.lock().unwrap().remove(root.path());
	controller.save_outputs(op, &outputs).unwrap();
	let saved = controller.isolated_output_dir(op).join("object");
	assert_eq!(fs::read(saved).unwrap(), b"text");
}

#[tokio::test]
async fn create_intent_disk_full_cancelled_and_released_never_creates_pod() {
	for mode in [
		"cancel_and_ack",
		"cancel_ack_and_replace",
		"before_create_fence",
	] {
		let root = tempfile::tempdir().unwrap();
		let kube = RaceKube::default();
		let controller = admitted(&kube, root.path()).await;
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let addr = listener.local_addr().unwrap();
		let server = tokio::spawn(
			axum::serve(
				listener,
				crate::routes(controller.clone())
					.layer(axum::Extension(crate::listener::Access::Full)),
			)
			.into_future(),
		);

		let op = Uuid::new_v4();
		let payload = b"cancel-release-create-intent";
		let mut job = extraction(op, payload, payload.len());
		job.release_on_ack = true;
		let body = serde_json::to_value(&job).unwrap();
		let cancel_path = format!("/v2/document-jobs/{op}/cancel");
		let ack_path = format!("/v2/document-jobs/{op}/ack");

		if mode == "before_create_fence" {
			// Pause right between the outer active check and acquiring the create fence.
			let mut held = Held::new(Pause::BeforeCreateFence, op);
			let mut worker = tokio::spawn(async move {
				http_exchange(addr, "POST", "/v2/document-jobs", Some(&body)).await
			});
			held.reached(&mut worker).await;

			// Cancel and ACK (deleting the release_on_ack record) while worker is paused.
			let (cs, cancelled) = http_exchange(addr, "POST", &cancel_path, Some(&json!({}))).await;
			assert_eq!(cs, 200, "{cancelled}");
			assert_eq!(cancelled["status"], "cancelled", "{cancelled}");
			assert_eq!(cancelled["termination_confirmed"], true, "{cancelled}");
			let ack = json!({"result_digest": cancelled["result_digest"]});
			let (as_, acked) = http_exchange(addr, "POST", &ack_path, Some(&ack)).await;
			assert_eq!(as_, 200, "{acked}");
			assert!(
				!root
					.path()
					.join("isolated")
					.join(format!("document-{op}.json"))
					.exists()
			);

			drop(held);
			let _ = timeout(Duration::from_secs(5), worker)
				.await
				.unwrap()
				.unwrap();
			assert!(
				kube.pods.lock().unwrap().is_empty(),
				"before-create-fence must reject cancelled/released job with zero Pods"
			);
			assert_eq!(kube.executions.load(std::sync::atomic::Ordering::SeqCst), 0);
			assert!(
				!root
					.path()
					.join("isolated-intents")
					.join(format!("{op}.json"))
					.exists()
			);
			server.abort();
			continue;
		}

		// Force CreateIntentDiskFull so Runner returns 507 and spawns the sleeping background retry.
		let mut held = Held::new(Pause::CreateIntent, op);
		let mut worker = tokio::spawn({
			let body = body.clone();
			async move { http_exchange(addr, "POST", "/v2/document-jobs", Some(&body)).await }
		});
		held.reached(&mut worker).await;
		FULL.lock().unwrap().insert(root.path().into());
		drop(held);

		let (status, refusal) = timeout(Duration::from_secs(3), worker)
			.await
			.expect("POST blocked on create-intent ENOSPC")
			.unwrap();
		assert_eq!(status, 507, "{refusal}");
		assert_eq!(refusal["code"], "runner_disk_full", "{refusal}");
		assert!(kube.pods.lock().unwrap().is_empty());

		// Restore space, immediately cancel and ACK (removing the release_on_ack record)
		// while the background retry task is sleeping.
		FULL.lock().unwrap().remove(root.path());
		let (cs, cancelled) = http_exchange(addr, "POST", &cancel_path, Some(&json!({}))).await;
		assert_eq!(cs, 200, "{cancelled}");
		assert_eq!(cancelled["status"], "cancelled", "{cancelled}");
		assert_eq!(cancelled["termination_confirmed"], true, "{cancelled}");
		let ack = json!({"result_digest": cancelled["result_digest"]});
		let (as_, acked) = http_exchange(addr, "POST", &ack_path, Some(&ack)).await;
		assert_eq!(as_, 200, "{acked}");
		assert!(
			!root
				.path()
				.join("isolated")
				.join(format!("document-{op}.json"))
				.exists()
		);

		if mode == "cancel_ack_and_replace" {
			// Submit a fresh job reusing the same operation ID (different payload/submission_id)
			// held at Pause::Verify so the sleeping old background task wakes while the replacement
			// occupies `document-{op}.json`.
			let replacement_payload = b"brand-new-replacement-payload";
			let mut replacement = extraction(op, replacement_payload, replacement_payload.len());
			replacement.release_on_ack = true;
			let replacement_body = serde_json::to_value(&replacement).unwrap();
			let mut rep_held = Held::new(Pause::Verify, op);
			let mut rep_worker = tokio::spawn(async move {
				http_exchange(addr, "POST", "/v2/document-jobs", Some(&replacement_body)).await
			});
			rep_held.reached(&mut rep_worker).await;

			// Let the superseded background retry wake past SPACE_RETRY.
			tokio::time::sleep(SPACE_RETRY + Duration::from_millis(300)).await;
			assert!(
				kube.pods.lock().unwrap().is_empty(),
				"superseded background retry must not create a Pod for the old submission"
			);
			assert_eq!(kube.executions.load(std::sync::atomic::Ordering::SeqCst), 0);

			// Release the replacement: it runs exactly once cleanly.
			drop(rep_held);
			let (rs, settled) = timeout(Duration::from_secs(5), rep_worker)
				.await
				.unwrap()
				.unwrap();
			assert_eq!(rs, 200, "{settled}");
			assert_eq!(settled["status"], "completed", "{settled}");
			assert_eq!(kube.executions.load(std::sync::atomic::Ordering::SeqCst), 1);
		} else {
			// Wait past SPACE_RETRY so the sleeping background retry wakes up.
			tokio::time::sleep(SPACE_RETRY + Duration::from_millis(300)).await;
			assert!(
				kube.pods.lock().unwrap().is_empty(),
				"background retry must not create a Pod after cancel + release_on_ack"
			);
			assert_eq!(kube.executions.load(std::sync::atomic::Ordering::SeqCst), 0);
			let alloc_files: Vec<_> = fs::read_dir(root.path().join("allocations"))
				.unwrap()
				.filter_map(|e| e.ok())
				.filter(|e| e.path().extension().is_some_and(|ext| ext == "json"))
				.collect();
			assert!(
				alloc_files.is_empty(),
				"no new allocation may be written after cancel + release_on_ack: {alloc_files:?}"
			);
		}

		server.abort();
	}
}

#[tokio::test]
async fn stale_settlement_after_cancel_ack_and_replacement_does_not_overwrite_replacement() {
	let root = tempfile::tempdir().unwrap();
	let kube = RaceKube::default();
	let controller = admitted(&kube, root.path()).await;
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let addr = listener.local_addr().unwrap();
	let server = tokio::spawn(
		axum::serve(
			listener,
			crate::routes(controller.clone()).layer(axum::Extension(crate::listener::Access::Full)),
		)
		.into_future(),
	);

	let op = Uuid::new_v4();
	let old_payload = b"old-submission-payload";
	let mut old_job = extraction(op, old_payload, old_payload.len());
	old_job.release_on_ack = true;
	let old_body = serde_json::to_value(&old_job).unwrap();

	// 1. Run job 1 through execution and hold its settlement at Pause::Settle.
	let mut old_settle = Held::new(Pause::Settle, op);
	let mut old_worker = tokio::spawn(async move {
		http_exchange(addr, "POST", "/v2/document-jobs", Some(&old_body)).await
	});
	old_settle.reached(&mut old_worker).await;
	assert_eq!(kube.executions.load(std::sync::atomic::Ordering::SeqCst), 1);

	// 2. While job 1 is paused at settlement, cancel + ACK (release_on_ack=true) removes its record.
	let cancel_path = format!("/v2/document-jobs/{op}/cancel");
	let ack_path = format!("/v2/document-jobs/{op}/ack");
	let (cs, cancelled) = http_exchange(addr, "POST", &cancel_path, Some(&json!({}))).await;
	assert_eq!(cs, 200, "{cancelled}");
	assert_eq!(cancelled["status"], "cancelled", "{cancelled}");
	assert_eq!(cancelled["termination_confirmed"], true, "{cancelled}");
	let (as_, acked) = http_exchange(
		addr,
		"POST",
		&ack_path,
		Some(&json!({"result_digest": cancelled["result_digest"]})),
	)
	.await;
	assert_eq!(as_, 200, "{acked}");
	assert!(
		!root
			.path()
			.join("isolated")
			.join(format!("document-{op}.json"))
			.exists()
	);

	// 3. Submit replacement job 2 reusing the same operation ID, held at Pause::Verify
	// before its own execution begins.
	let new_payload = b"replacement-submission-payload-bytes";
	let mut new_job = extraction(op, new_payload, new_payload.len());
	new_job.release_on_ack = true;
	let new_body = serde_json::to_value(&new_job).unwrap();
	let mut new_verify = Held::new(Pause::Verify, op);
	let mut new_worker = tokio::spawn(async move {
		http_exchange(addr, "POST", "/v2/document-jobs", Some(&new_body)).await
	});
	new_verify.reached(&mut new_worker).await;

	// 4. Release old job 1's settlement: it MUST detect the superseded submission_id/digest,
	// refuse with 409 conflict, leave job 2 pending with intact staged input and zero old outputs.
	drop(old_settle);
	let (old_status, old_reply) = timeout(Duration::from_secs(5), old_worker)
		.await
		.unwrap()
		.unwrap();
	assert_eq!(old_status, 409, "{old_reply}");

	let job_path = format!("/v2/document-jobs/{op}");
	let (gs, during) = http_exchange(addr, "GET", &job_path, None).await;
	assert_eq!(gs, 200, "{during}");
	assert_eq!(during["status"], "running", "{during}");
	assert_eq!(during["termination_confirmed"], false, "{during}");
	assert!(during.get("result_digest").is_none(), "{during}");
	assert_eq!(
		fs::read(controller.isolated_input_path(op)).unwrap(),
		new_payload,
		"stale settlement must not delete or corrupt replacement input"
	);
	assert!(
		!controller.isolated_output_dir(op).exists()
			|| fs::read_dir(controller.isolated_output_dir(op))
				.unwrap()
				.next()
				.is_none(),
		"stale settlement must not copy old outputs into replacement"
	);

	// 5. Release replacement job 2: it executes independently and produces its own receipt.
	drop(new_verify);
	let (ns, new_settled) = timeout(Duration::from_secs(5), new_worker)
		.await
		.unwrap()
		.unwrap();
	assert_eq!(ns, 200, "{new_settled}");
	assert_eq!(new_settled["status"], "completed", "{new_settled}");
	assert_eq!(new_settled["termination_confirmed"], true, "{new_settled}");
	assert_ne!(
		new_settled["result_digest"], cancelled["result_digest"],
		"replacement must settle with its own independent receipt"
	);
	assert_eq!(kube.executions.load(std::sync::atomic::Ordering::SeqCst), 2);

	server.abort();
}

#[tokio::test]
async fn stale_cancel_settler_and_cancel_request_do_not_retire_live_replacement_pod() {
	// Scenario A: old worker enters settle_work, sees cancel=true under isolated_lock,
	// pauses immediately after the cancelled-in-flight check (before retire_isolated_for).
	// Meanwhile cancel+ACK removes the old record and a replacement submission starts a live Pod.
	// Releasing the old settler must NOT retire the replacement Pod; replacement completes cleanly.
	let root = tempfile::tempdir().unwrap();
	let kube = RaceKube::default();
	let controller = admitted(&kube, root.path()).await;
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let addr = listener.local_addr().unwrap();
	let server = tokio::spawn(
		axum::serve(
			listener,
			crate::routes(controller.clone()).layer(axum::Extension(crate::listener::Access::Full)),
		)
		.into_future(),
	);

	let op = Uuid::new_v4();
	let pod_name = format!("operation-{op}");
	let cancel_path = format!("/v2/document-jobs/{op}/cancel");
	let ack_path = format!("/v2/document-jobs/{op}/ack");
	let job_path = format!("/v2/document-jobs/{op}");

	// 1. Start old job 1 (release_on_ack=true) and hold it with its Pod live.
	let old_payload = b"old-cancel-retire-payload";
	let mut old_job = extraction(op, old_payload, old_payload.len());
	old_job.release_on_ack = true;
	let old_body = serde_json::to_value(&old_job).unwrap();
	let mut old_sandbox = Held::new(Pause::InSandbox, op);
	let mut old_worker = tokio::spawn(async move {
		http_exchange(addr, "POST", "/v2/document-jobs", Some(&old_body)).await
	});
	old_sandbox.reached(&mut old_worker).await;
	let old_uid = kube
		.pods
		.lock()
		.unwrap()
		.get(&pod_name)
		.and_then(|p| p.metadata.uid.clone())
		.expect("old pod live");

	// 2. Real cancel finishes retiring Pod 1 and publishes confirmed cancellation (not yet ACKed).
	let (cs, cancelled) = http_exchange(addr, "POST", &cancel_path, Some(&json!({}))).await;
	assert_eq!(cs, 200, "{cancelled}");
	assert_eq!(cancelled["status"], "cancelled", "{cancelled}");
	assert_eq!(cancelled["termination_confirmed"], true, "{cancelled}");

	// 3. Release old worker from sandbox and pause its settler immediately after its
	// cancelled-in-flight check (before retirement).
	let mut old_cancel_retire = Held::new(Pause::CancelRetire, op);
	drop(old_sandbox);
	old_cancel_retire.reached(&mut old_worker).await;

	// 4. ACK removes old record (release_on_ack=true) and replacement starts a LIVE Pod.
	let (as_, acked) = http_exchange(
		addr,
		"POST",
		&ack_path,
		Some(&json!({"result_digest": cancelled["result_digest"]})),
	)
	.await;
	assert_eq!(as_, 200, "{acked}");
	assert!(
		!root
			.path()
			.join("isolated")
			.join(format!("document-{op}.json"))
			.exists()
	);

	let rep_payload = b"replacement-live-pod-payload-bytes";
	let mut rep_job = extraction(op, rep_payload, rep_payload.len());
	rep_job.release_on_ack = true;
	let rep_body = serde_json::to_value(&rep_job).unwrap();
	let mut rep_sandbox = Held::new(Pause::InSandbox, op);
	let mut rep_worker = tokio::spawn(async move {
		http_exchange(addr, "POST", "/v2/document-jobs", Some(&rep_body)).await
	});
	rep_sandbox.reached(&mut rep_worker).await;
	let rep_uid = kube
		.pods
		.lock()
		.unwrap()
		.get(&pod_name)
		.and_then(|p| p.metadata.uid.clone())
		.expect("replacement pod live");
	assert_ne!(rep_uid, old_uid);

	// 5. Release old cancellation settler: MUST fail with 409 conflict and leave the
	// replacement Pod UID untouched and running.
	drop(old_cancel_retire);
	let (old_status, old_reply) = timeout(Duration::from_secs(5), old_worker)
		.await
		.unwrap()
		.unwrap();
	assert_eq!(old_status, 409, "{old_reply}");
	{
		let pods = kube.pods.lock().unwrap();
		let live = pods
			.get(&pod_name)
			.expect("replacement pod must still exist");
		assert_eq!(live.metadata.uid.as_deref(), Some(rep_uid.as_str()));
		assert!(
			live.metadata.deletion_timestamp.is_none(),
			"old settler must not request deletion of replacement pod"
		);
	}
	assert!(
		!kube.terminated_uids.lock().unwrap().contains(&rep_uid),
		"old settler must never terminate replacement pod UID"
	);

	// 6. Release replacement job: settles independently with its own receipt.
	drop(rep_sandbox);
	let (rs, rep_settled) = timeout(Duration::from_secs(5), rep_worker)
		.await
		.unwrap()
		.unwrap();
	assert_eq!(rs, 200, "{rep_settled}");
	assert_eq!(rep_settled["status"], "completed", "{rep_settled}");
	assert_eq!(rep_settled["termination_confirmed"], true, "{rep_settled}");
	assert_ne!(rep_settled["result_digest"], cancelled["result_digest"]);
	let (ra, rep_acked) = http_exchange(
		addr,
		"POST",
		&ack_path,
		Some(&json!({"result_digest": rep_settled["result_digest"]})),
	)
	.await;
	assert_eq!(ra, 200, "{rep_acked}");

	// Scenario B: a stale cancel_document request paused before retirement must also
	// neither stop a replacement Pod nor overwrite the replacement record.
	let op2 = Uuid::new_v4();
	let pod2_name = format!("operation-{op2}");
	let cancel2_path = format!("/v2/document-jobs/{op2}/cancel");
	let ack2_path = format!("/v2/document-jobs/{op2}/ack");
	let job2_path = format!("/v2/document-jobs/{op2}");

	let p1 = b"cancel-race-old-payload";
	let mut j1 = extraction(op2, p1, p1.len());
	j1.release_on_ack = true;
	let j1_body = serde_json::to_value(&j1).unwrap();
	let mut j1_sandbox = Held::new(Pause::InSandbox, op2);
	let mut j1_worker = tokio::spawn(async move {
		http_exchange(addr, "POST", "/v2/document-jobs", Some(&j1_body)).await
	});
	j1_sandbox.reached(&mut j1_worker).await;

	// Hold stale cancel_1 right before its retirement step.
	let mut stale_cancel_pause = Held::new(Pause::CancelDocumentRetire, op2);
	let cancel2_path_clone = cancel2_path.clone();
	let mut stale_cancel = tokio::spawn(async move {
		http_exchange(addr, "POST", &cancel2_path_clone, Some(&json!({}))).await
	});
	stale_cancel_pause.reached(&mut stale_cancel).await;

	// A second cancel completes retirement + settlement and ACK removes job 1.
	let (cs2, cancelled2) = http_exchange(addr, "POST", &cancel2_path, Some(&json!({}))).await;
	assert_eq!(cs2, 200, "{cancelled2}");
	let (as2, acked2) = http_exchange(
		addr,
		"POST",
		&ack2_path,
		Some(&json!({"result_digest": cancelled2["result_digest"]})),
	)
	.await;
	assert_eq!(as2, 200, "{acked2}");
	drop(j1_sandbox);
	let _ = timeout(Duration::from_secs(5), j1_worker)
		.await
		.unwrap()
		.unwrap();

	// Replacement job 2 starts and holds a LIVE Pod.
	let p2 = b"cancel-race-replacement-payload-bytes";
	let mut j2 = extraction(op2, p2, p2.len());
	j2.release_on_ack = true;
	let j2_body = serde_json::to_value(&j2).unwrap();
	let mut j2_sandbox = Held::new(Pause::InSandbox, op2);
	let mut j2_worker = tokio::spawn(async move {
		http_exchange(addr, "POST", "/v2/document-jobs", Some(&j2_body)).await
	});
	j2_sandbox.reached(&mut j2_worker).await;
	let j2_uid = kube
		.pods
		.lock()
		.unwrap()
		.get(&pod2_name)
		.and_then(|p| p.metadata.uid.clone())
		.expect("j2 pod live");

	// Releasing stale cancel_1 must get 409 and leave j2's live Pod and running record intact.
	drop(stale_cancel_pause);
	let (sc_status, sc_body) = timeout(Duration::from_secs(5), stale_cancel)
		.await
		.unwrap()
		.unwrap();
	assert_eq!(sc_status, 409, "{sc_body}");
	{
		let pods = kube.pods.lock().unwrap();
		let live = pods.get(&pod2_name).expect("j2 pod must stay live");
		assert_eq!(live.metadata.uid.as_deref(), Some(j2_uid.as_str()));
		assert!(live.metadata.deletion_timestamp.is_none());
	}
	assert!(!kube.terminated_uids.lock().unwrap().contains(&j2_uid));
	let (gs2, state2) = http_exchange(addr, "GET", &job2_path, None).await;
	assert_eq!(gs2, 200, "{state2}");
	assert_eq!(state2["status"], "running", "{state2}");
	assert_eq!(state2["termination_confirmed"], false, "{state2}");

	drop(j2_sandbox);
	let (r2s, r2_settled) = timeout(Duration::from_secs(5), j2_worker)
		.await
		.unwrap()
		.unwrap();
	assert_eq!(r2s, 200, "{r2_settled}");
	assert_eq!(r2_settled["status"], "completed", "{r2_settled}");
	assert_eq!(r2_settled["termination_confirmed"], true, "{r2_settled}");
	let _ = job_path;

	server.abort();
}

#[tokio::test]
async fn replayed_release_on_ack_while_previous_pod_is_terminating_does_not_strand_intent() {
	let root = tempfile::tempdir().unwrap();
	let kube = RaceKube::default();
	let controller = admitted(&kube, root.path()).await;
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let addr = listener.local_addr().unwrap();
	let server = tokio::spawn(
		axum::serve(
			listener,
			crate::routes(controller.clone()).layer(axum::Extension(crate::listener::Access::Full)),
		)
		.into_future(),
	);

	let op = Uuid::new_v4();
	let pod_name = format!("operation-{op}");
	let ack_path = format!("/v2/document-jobs/{op}/ack");
	let cancel_path = format!("/v2/document-jobs/{op}/cancel");

	// 1. Run job 1 (release_on_ack=true) to completion and capture its Pod manifest before ACK.
	let first_payload = b"first-completed-payload";
	let mut first_job = extraction(op, first_payload, first_payload.len());
	first_job.release_on_ack = true;
	let first_body = serde_json::to_value(&first_job).unwrap();
	let mut first_sandbox = Held::new(Pause::InSandbox, op);
	let mut first_worker = tokio::spawn(async move {
		http_exchange(addr, "POST", "/v2/document-jobs", Some(&first_body)).await
	});
	first_sandbox.reached(&mut first_worker).await;
	let mut lingering_old_pod = kube
		.pods
		.lock()
		.unwrap()
		.get(&pod_name)
		.cloned()
		.expect("first pod live");
	drop(first_sandbox);
	let (s1, done1) = timeout(Duration::from_secs(5), first_worker)
		.await
		.unwrap()
		.unwrap();
	assert_eq!(s1, 200, "{done1}");
	assert_eq!(done1["status"], "completed", "{done1}");

	let (a1, acked1) = http_exchange(
		addr,
		"POST",
		&ack_path,
		Some(&json!({"result_digest": done1["result_digest"]})),
	)
	.await;
	assert_eq!(a1, 200, "{acked1}");

	// 2. Simulate the prior Pod still terminating in Kubernetes after dispose(..., true) returned.
	lingering_old_pod.metadata.deletion_timestamp =
		Some(serde_json::from_value(json!("2026-12-01T00:00:05Z")).unwrap());
	let old_uid = lingering_old_pod.metadata.uid.clone().unwrap();
	kube.pods
		.lock()
		.unwrap()
		.insert(pod_name.clone(), lingering_old_pod);

	// 3. Replay with the same operation ID while the old Pod still lingers: kube.create gets 409,
	// retirement sees the older Pod's attempt/submission (NOT a superseded durable submission!),
	// clears the new attempt's create-intent, leaves the old Pod untouched, and keeps job 2
	// unconfirmed rather than stranding it with an unresolved intent.
	let second_payload = b"second-replay-while-old-pod-terminates";
	let mut second_job = extraction(op, second_payload, second_payload.len());
	second_job.release_on_ack = true;
	let second_body = serde_json::to_value(&second_job).unwrap();
	let (s2, reply2) = http_exchange(addr, "POST", "/v2/document-jobs", Some(&second_body)).await;
	assert_eq!(
		s2, 200,
		"active submission must not return 409 Superseded: {reply2}"
	);
	assert_eq!(reply2["termination_confirmed"], false, "{reply2}");
	assert!(
		!root
			.path()
			.join("isolated-intents")
			.join(format!("{op}.json"))
			.exists(),
		"409 against an older attempt's Pod must not strand a pending create-intent"
	);
	assert_eq!(
		kube.pods
			.lock()
			.unwrap()
			.get(&pod_name)
			.and_then(|p| p.metadata.uid.as_deref()),
		Some(old_uid.as_str()),
		"old terminating Pod must remain untouched"
	);

	// 4. Once the old terminating Pod disappears, cancellation and stop-pending succeed cleanly.
	kube.pods.lock().unwrap().remove(&pod_name);
	assert!(!controller.isolated_stop_pending(Some(op)).unwrap());
	let (cs, cancelled) = http_exchange(addr, "POST", &cancel_path, Some(&json!({}))).await;
	assert_eq!(cs, 200, "{cancelled}");
	assert_eq!(cancelled["status"], "cancelled", "{cancelled}");
	assert_eq!(cancelled["termination_confirmed"], true, "{cancelled}");

	server.abort();
}

#[tokio::test]
async fn a_worker_that_ends_before_its_hook_fails_at_once() {
	let op = Uuid::new_v4();
	let mut held = Held::new(Pause::Settle, op);
	let watching = tokio::spawn(async move {
		held.reached(&mut tokio::spawn(async { "refused" })).await;
	});
	let failure = timeout(Duration::from_secs(3), watching).await.unwrap();
	let message = failure.unwrap_err().into_panic();
	let message = message.downcast_ref::<String>().unwrap();
	assert!(message.contains("refused"), "{message}");
	assert!(!HOOKS.lock().unwrap().contains_key(&(Pause::Settle, op)));
}

#[tokio::test]
async fn acknowledged_outputs_are_reclaimed_after_delete_failure_while_unacked_survive() {
	use crate::journal::postgres::PostgresJournal;
	use std::collections::BTreeMap;

	let entries = Arc::new(Mutex::new(BTreeMap::new()));
	let fail_delete = Arc::new(AtomicBool::new(true));
	let instance = Uuid::new_v4();
	let op_ack = Uuid::new_v4();
	let op_unacked = Uuid::new_v4();
	let make_record = |op: Uuid| {
		let mut record = json!({
			"profile": "document",
			"operation_id": op,
			"status": "succeeded",
			"termination_confirmed": true,
			"acknowledged": false,
		});
		record["result_digest"] = json!(result_digest(&record));
		record
	};
	let ack_key = format!("isolated/outputs/{op_ack}/out.json");
	let unacked_key = format!("isolated/outputs/{op_unacked}/out.json");
	{
		let mut map = entries.lock().unwrap();
		map.insert(
			format!("isolated/document-{op_ack}.json"),
			make_record(op_ack),
		);
		map.insert(
			format!("isolated/document-{op_unacked}.json"),
			make_record(op_unacked),
		);
		map.insert(ack_key.clone(), json!({ "data": "YWJj" }));
		map.insert(unacked_key.clone(), json!({ "data": "ZGVm" }));
	}

	// Runner 1 hydrates, acknowledges op_ack while PostgreSQL delete fails.
	let dir1 = tempfile::tempdir().unwrap();
	let pg1 = PostgresJournal::mock_with_entries_for_test(entries.clone(), fail_delete.clone());
	pg1.set_lease_for_test(true, 1, instance, Duration::from_secs(30));
	crate::journal::register_postgres(dir1.path(), &pg1);
	pg1.hydrate_into(dir1.path()).unwrap();
	let runner1 = Arc::new(
		Controller::new(Arc::new(RaceKube::default()), dir1.path().into(), json!({}))
			.with_postgres_journal(pg1.clone()),
	);
	let ack_local = dir1.path().join(format!("isolated/{op_ack}.files"));
	fs::create_dir_all(&ack_local).unwrap();
	fs::write(ack_local.join("out"), b"abc").unwrap();

	let acked = runner1
		.acknowledge_document(
			op_ack,
			DocumentAck {
				result_digest: result_digest(&make_record(op_ack)),
			},
		)
		.await
		.unwrap();
	assert!(acked.acknowledged);
	assert!(!ack_local.exists(), "local staging dir should be removed");
	assert!(
		!dir1
			.path()
			.join(format!("isolated/outputs/{op_ack}"))
			.exists(),
		"local hydrated output dir should be removed"
	);
	assert!(
		entries.lock().unwrap().contains_key(&ack_key),
		"injected failure keeps the persisted output in PostgreSQL for now"
	);

	// Runner 2 replaces Runner 1 after PostgreSQL recovers, hydrates, and runs GC.
	fail_delete.store(false, Ordering::Release);
	let dir2 = tempfile::tempdir().unwrap();
	let pg2 = PostgresJournal::mock_with_entries_for_test(entries.clone(), fail_delete.clone());
	pg2.set_lease_for_test(true, 2, instance, Duration::from_secs(30));
	crate::journal::register_postgres(dir2.path(), &pg2);
	pg2.hydrate_into(dir2.path()).unwrap();
	let runner2 = Arc::new(
		Controller::new(Arc::new(RaceKube::default()), dir2.path().into(), json!({}))
			.with_postgres_journal(pg2.clone()),
	);
	runner2.gc_isolated_outputs().await;

	let remaining = entries.lock().unwrap();
	assert!(
		!remaining.contains_key(&ack_key),
		"acknowledged output must be deleted by replacement Runner GC"
	);
	assert!(
		remaining.contains_key(&unacked_key),
		"unacknowledged output must survive GC"
	);
	drop(remaining);
	assert!(
		!dir2.path().join(&ack_key).exists(),
		"acknowledged hydrated mirror file must be removed"
	);
	assert!(
		dir2.path().join(&unacked_key).exists(),
		"unacknowledged hydrated mirror file must remain"
	);
}

#[tokio::test]
async fn output_gc_yields_while_postgres_stalls() {
	use crate::journal::postgres::PostgresJournal;
	use std::collections::BTreeMap;

	let entries = Arc::new(Mutex::new(BTreeMap::new()));
	let dir = tempfile::tempdir().unwrap();
	let pg = PostgresJournal::mock_with_entries_for_test(
		entries.clone(),
		Arc::new(AtomicBool::new(false)),
	);
	pg.set_lease_for_test(true, 1, Uuid::new_v4(), Duration::from_secs(30));
	let runner = Controller::new(Arc::new(RaceKube::default()), dir.path().into(), json!({}))
		.with_postgres_journal(pg);

	// Holding the entries keeps the mock database worker from replying.
	let (held_tx, held_rx) = std::sync::mpsc::channel();
	let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
	let holder = std::thread::spawn(move || {
		let _entries = entries.lock().unwrap();
		held_tx.send(()).unwrap();
		// Bounded so a blocking GC fails the assertion instead of hanging.
		let _ = release_rx.recv_timeout(Duration::from_secs(5));
	});
	held_rx.recv().unwrap();

	let stalled =
		tokio::time::timeout(Duration::from_millis(100), runner.gc_isolated_outputs()).await;
	let _ = release_tx.send(());
	holder.join().unwrap();
	assert!(
		stalled.is_err(),
		"GC must yield to lease supervision while PostgreSQL does not reply"
	);
}
