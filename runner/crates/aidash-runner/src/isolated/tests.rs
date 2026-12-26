use super::*;
use crate::kube_transport::{Exec, Execution, KubeTransport, Outcome, Output, Watch};
use k8s_openapi::{api::networking::v1::NetworkPolicy, apimachinery::pkg::apis::meta::v1::Status};
use std::{
	collections::{HashMap, HashSet},
	sync::{Arc, LazyLock, Mutex},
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
}

#[async_trait::async_trait]
impl KubeTransport for RaceKube {
	fn namespace(&self, _: &str) -> Option<Arc<dyn KubeTransport>> {
		Some(Arc::new(self.clone()))
	}
	async fn create(&self, pod: &Pod) -> anyhow::Result<Pod> {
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
		self.pods
			.lock()
			.unwrap()
			.insert(p.metadata.name.clone().unwrap(), p.clone());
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
	async fn delete(&self, name: &str, _: &str, _: Duration) -> anyhow::Result<()> {
		let mut pods = self.pods.lock().unwrap();
		let Some(pod) = pods.get_mut(name) else {
			return Ok(());
		};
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
			json!({"protocol_version":"1.0.0","capabilities":["limits","freeze","read","terminate","v2_limits","v2_ready","node-cache"]})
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
				"terminate" => json!({"termination_confirmed":true}),
				_ => json!({}),
			}
		} else if cmd.contains("probe.py") {
			json!({"protocol":"aidash-admission-probe/2","kernel":"gVisor","python":"3.12.0","uid":10000,"process_limit":128,"physical_page_size":4096,"service_account_absent":true,"host_sockets_absent":true,"root_read_only":true,"egress_denied":{"1.1.1.1":true,"169.254.169.254":true},"environment":[],"disk_enforced":{"/work":true,"/tmp":true},"guest_capacity_target":112,"guest_capacity_verified":112,"fork_probe_limit":8,"fork_denied":true,"fork_error":"EAGAIN","children_before_limit":7,"base_packages":{}})
		} else if cmd.contains("extract.py") {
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

#[tokio::test]
async fn a_full_state_volume_only_delays_how_an_operation_ends() {
	for at in [Pause::Verify, Pause::Settle] {
		let root = tempfile::tempdir().unwrap();
		let controller = admitted(&RaceKube::default(), root.path()).await;
		let op = Uuid::new_v4();
		let mut held = Held::new(at, op);
		let mut worker = submit(&controller, extraction(op, b"hello", 5));
		held.reached(&mut worker).await;
		FULL.lock().unwrap().insert(root.path().into());
		drop(held);
		let waiting = timeout(Duration::from_millis(1500), &mut worker).await;
		assert!(waiting.is_err(), "the outcome was dropped: {waiting:?}");
		assert_eq!(promptly(controller.document(op)).await.status, "running");
		FULL.lock().unwrap().remove(root.path());
		let settled = timeout(Duration::from_secs(20), worker).await.unwrap();
		let settled = settled.unwrap().unwrap();
		assert!(settled.termination_confirmed, "{settled:?}");
		assert_eq!(controller.document(op).await.unwrap(), settled);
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
