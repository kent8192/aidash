//! Every Task Layer volume is owned by its Execution Pod (ADR 0278): CSI
//! Generic Ephemeral Volumes (with size-bounded disk `emptyDir` fallback) are
//! created and deleted with their Pod, checkpoints stream directly from the
//! live Pod with zero offline reader Pods, and the Runner keeps no layer state.
use super::{
	task_pods::{accepted, refused, send, successor},
	*,
};
use aidash_runner::kube_transport::KubeTransport;
use tokio::sync::Notify;

const FIRST_CLAIM: &str = "scratch-84b84d4b5bbd86af8aa6790a9db9e9bc8cd9ae64f256c8c7-scratch";

/// `EnsurePod` for the first generation, as the server's outbox sends it.
fn ensure(claim_uid: Option<&str>, restore: Option<&str>, fresh: bool) -> Value {
	let mut case = request("pod_ensure_next_generation");
	let body = &mut case["body"];
	body["pod_generation"] = json!(1);
	body["placement"]["pod_generation"] = json!(1);
	body["claim_uid"] = json!(claim_uid);
	body["restore"] = json!(restore);
	body["fresh"] = json!(fresh);
	case
}

/// The same call for other generations of the Pod and the Task.
pub fn at(mut case: Value, pod_generation: u64, task_generation: u64) -> Value {
	let body = &mut case["body"];
	for (key, value) in [
		("pod_generation", pod_generation),
		("task_generation", task_generation),
	] {
		body["placement"][key] = json!(value);
		if body.get(key).is_some() {
			body[key] = json!(value);
		}
	}
	case
}

pub async fn pods(cluster: &Cluster, labels: &str) -> Vec<Value> {
	let pods = cluster.list(labels).await.unwrap();
	pods.into_iter().map(|pod| json!(pod)).collect()
}

fn stored(root: &Path) -> u64 {
	fs::read_dir(root)
		.unwrap()
		.map(|entry| {
			let entry = entry.unwrap();
			let meta = entry.metadata().unwrap();
			if meta.is_dir() {
				stored(&entry.path())
			} else {
				meta.len()
			}
		})
		.sum()
}

pub struct Rig {
	pub root: tempfile::TempDir,
	pub cluster: Cluster,
	pub server: Server,
}
impl Rig {
	pub async fn new() -> Self {
		let (root, cluster) = (tempfile::tempdir().unwrap(), Cluster::default());
		let server = Server::start(&cluster, root.path()).await;
		Self {
			root,
			cluster,
			server,
		}
	}
	/// A running Pod on a volume of its own: the names of both.
	pub async fn running(&self) -> (String, String) {
		let receipt = accepted(&self.server, &ensure(None, None, true)).await;
		let name = |key: &str| receipt[key].as_str().unwrap().to_owned();
		(name("pod"), name("claim"))
	}
	pub fn claim_uid(&self, claim: &str) -> String {
		self.cluster.claim(claim).unwrap().metadata.uid.unwrap()
	}
	/// A checkpoint request for the Pod-owned ephemeral volume held now.
	pub fn checkpoint(&self, scenario: &str, claim: &str) -> Value {
		let mut case = request(scenario);
		if let Some(claim) = self.cluster.claim(claim) {
			case["body"]["claim_uid"] = json!(claim.metadata.uid);
		}
		case
	}
	/// Start a copy and wait for its first bytes. The helper reads the rest
	/// after the notification.
	pub async fn start_copy(&self, case: &Value) -> (TcpStream, Vec<u8>, Arc<Notify>) {
		let gate = Arc::new(Notify::new());
		*self.cluster.hold_copy.lock().unwrap() = Some(gate.clone());
		let path = case["path"].as_str().unwrap();
		let mut conn = self.server.send(path, Some(&case["body"])).await;
		let mut raw = vec![0; 32 << 10];
		timeout(Duration::from_secs(10), conn.read_exact(&mut raw))
			.await
			.expect("nothing was sent while the helper reads")
			.unwrap();
		*self.cluster.hold_copy.lock().unwrap() = None;
		(conn, raw, gate)
	}
	fn release(&self, claim_uid: &str) -> Value {
		let mut case = request("layer_release");
		case["body"]["claim_uid"] = json!(claim_uid);
		case
	}
}

/// A lost volume must reach the server as lost. An empty one in its place
/// would look like a Task whose files vanished.
#[tokio::test]
async fn a_missing_volume_the_server_expects_is_never_created_again() {
	let rig = Rig::new().await;
	let lost = "00000000-0000-0000-0000-0000000000aa";
	for expected in [
		ensure(Some(lost), None, false),
		ensure(Some(lost), None, true),
		ensure(Some(lost), Some("stint"), false),
	] {
		refused(&rig.server, &expected, "layer_gone").await;
		assert!(rig.cluster.claim(FIRST_CLAIM).is_none(), "{expected}");
		assert!(pods(&rig.cluster, "").await.is_empty(), "{expected}");
	}
	// Half an incarnation is no request without one.
	for key in ["fresh", "pod_generation", "task_generation"] {
		let mut partial = ensure(Some(lost), None, false);
		partial["body"].as_object_mut().unwrap().remove(key);
		let (status, refusal) = send(&rig.server, &partial).await;
		assert_eq!(status, 400, "{key}: {refusal}");
		assert_eq!(refusal["code"], "invalid_request");
	}
	assert!(rig.cluster.claim(FIRST_CLAIM).is_none());

	// Only a fresh Layer gets a volume, and a claim of another UID is not it.
	let (pod, claim) = rig.running().await;
	assert_eq!(claim, FIRST_CLAIM);
	let uid = rig.claim_uid(&claim);
	refused(&rig.server, &ensure(Some(lost), None, false), "layer_gone").await;
	accepted(&rig.server, &ensure(Some(&uid), None, false)).await;
	assert_eq!(rig.claim_uid(&claim), uid);

	// Neither the server nor a worker gets a new volume under a running Pod.
	let running = rig.cluster.pod(&pod);
	rig.cluster.lose_claim(&claim);
	for case in [ensure(Some(&uid), None, false), request("pod_ensure")] {
		refused(&rig.server, &case, "layer_gone").await;
	}
	assert!(rig.cluster.claim(&claim).is_none());
	assert_eq!(rig.cluster.pod(&pod), running);
	// After losing both the Pod and the Runner journal, only the server's
	// persisted claim identity can prevent recreation.
	rig.cluster.evict(&pod);
	let root = tempfile::tempdir().unwrap();
	let restarted = Server::start(&rig.cluster, root.path()).await;
	refused(&restarted, &ensure(Some(&uid), None, false), "layer_gone").await;
	assert!(rig.cluster.claim(&claim).is_none());
}

/// The outbox names no claim until a Pod reported one, and no sandbox wrote to a
/// volume before that.
#[tokio::test]
async fn the_first_command_of_a_layer_creates_its_volume() {
	let rig = Rig::new().await;
	let first = ensure(None, None, false);
	let receipt = accepted(&rig.server, &first).await;
	let claim = receipt["claim"].as_str().unwrap();
	let uid = rig.claim_uid(claim);
	accepted(&rig.server, &first).await;
	assert_eq!(rig.claim_uid(claim), uid);
}

/// A stowed Layer has no volume, and its files arrive as the placement's patch.
#[tokio::test]
async fn a_layer_that_resumes_from_a_saved_copy_gets_a_volume() {
	let rig = Rig::new().await;
	let resumed = ensure(None, Some("stint"), false);
	let receipt = accepted(&rig.server, &resumed).await;
	let uid = rig.claim_uid(receipt["claim"].as_str().unwrap());
	// A repeated command finds the volume the first one created.
	accepted(&rig.server, &resumed).await;
	assert_eq!(rig.claim_uid(receipt["claim"].as_str().unwrap()), uid);
	let mut both = resumed;
	both["body"]["fresh"] = json!(true);
	assert_eq!(send(&rig.server, &both).await.0, 400);
}

#[tokio::test]
async fn ending_a_pod_deletes_its_ephemeral_task_layer() {
	for (call, ended) in [("pod_stop", "stopped"), ("pod_delete", "deleted")] {
		let rig = Rig::new().await;
		let (pod, claim) = rig.running().await;
		let uid = rig.claim_uid(&claim);

		let mut other = request(call);
		other["body"]["pod_generation"] = json!(2);
		assert_eq!(send(&rig.server, &other).await.0, 400);
		assert!(rig.cluster.pod(&pod).is_some());

		let end = request(call);
		assert_eq!(accepted(&rig.server, &end).await, json!({ended: true}));
		assert!(rig.cluster.pod(&pod).is_none());
		// Deleting the Pod garbage-collects its Pod-owned CSI ephemeral claim (ADR 0278).
		assert!(rig.cluster.claim(&claim).is_none());
		// The server repeats the call until the Pod is confirmed gone.
		assert_eq!(accepted(&rig.server, &end).await, json!({"gone": true}));
		assert!(rig.cluster.claim(&claim).is_none());

		// The ended generation stays ended and its ephemeral claim is gone; the
		// next generation gets a fresh ephemeral volume.
		let again = ensure(Some(&uid), None, false);
		refused(&rig.server, &again, "pod_discarded").await;
		let repeat_fresh = ensure(None, None, true);
		refused(&rig.server, &repeat_fresh, "pod_discarded").await;
		let next = accepted(&rig.server, &successor(&rig.cluster, &claim)).await;
		let next_claim = next["claim"].as_str().unwrap();
		assert_ne!(next_claim, claim);
		assert_ne!(rig.claim_uid(next_claim), uid);
	}
}

/// A Pod that was gone before anyone stopped it is an answer, not an error,
/// and its generation cannot come back from a delayed command.
#[tokio::test]
async fn a_pod_that_is_already_gone_is_reported_gone() {
	let rig = Rig::new().await;
	let (pod, claim) = rig.running().await;
	let uid = rig.claim_uid(&claim);
	rig.cluster.evict(&pod);
	assert!(rig.cluster.claim(&claim).is_none());
	let end = request("pod_delete");
	assert_eq!(accepted(&rig.server, &end).await, json!({"gone": true}));
	let late = ensure(Some(&uid), None, false);
	refused(&rig.server, &late, "pod_discarded").await;
	assert!(rig.cluster.pod(&pod).is_none());

	let never = at(request("pod_stop"), 7, 1);
	assert_eq!(accepted(&rig.server, &never).await, json!({"gone": true}));
	let late = at(ensure(None, None, true), 7, 1);
	refused(&rig.server, &late, "pod_discarded").await;
}

/// Under ADR 0278, quiescing a busy Pod returns `false`, and quiescing an idle
/// live Pod freezes command admission while keeping the live Pod and its
/// Pod-owned ephemeral volume alive for pre-stop checkpoint capture.
#[tokio::test]
async fn a_busy_pod_is_not_quiescent_and_an_idle_pod_stays_live_for_checkpoint() {
	let rig = Rig::new().await;
	let (pod, claim) = rig.running().await;
	let submit = accepted(&rig.server, &request("command_submit")).await;
	let quiesce = request("layer_quiesce");
	let answer = accepted(&rig.server, &quiesce).await;
	assert_eq!(answer, json!({"quiescent": false}));
	assert!(rig.cluster.pod(&pod).is_some());

	// Finish the active command so the live Pod becomes idle.
	let id = submit["operation_id"].as_str().unwrap();
	rig.cluster.finish(id);
	let mut poll = request("command_result");
	poll["body"]["operation_id"] = json!(id);
	assert_eq!(accepted(&rig.server, &poll).await["status"], "stopped");

	let answer = accepted(&rig.server, &quiesce).await;
	assert_eq!(answer, json!({"quiescent": true}));
	assert!(rig.cluster.pod(&pod).is_some());
	assert!(rig.cluster.claim(&claim).is_some());

	// Quiesce also succeeds after the Pod has already stopped.
	accepted(&rig.server, &request("pod_stop")).await;
	let answer = accepted(&rig.server, &quiesce).await;
	assert_eq!(answer, json!({"quiescent": true}));
}

/// The server stops a Pod by the idle time the Runner reports (ADR 0181). A
/// command holds the Pod, and what an ended command left behind does not.
#[tokio::test]
async fn the_snapshot_reports_how_long_a_pod_ran_no_command() {
	let rig = Rig::new().await;
	let idle = async || {
		let poll = "/v3/task-pods/observations?boot=00000000-0000-0000-0000-000000000000&after=0";
		let reply = rig.server.call(poll, None).await;
		reply["snapshot"]["pods"][0]["idle_seconds"].clone()
	};
	let (pod, _) = rig.running().await;
	assert!(idle().await.as_u64().unwrap() < 60);

	let submit = request("command_submit");
	let id = submit["body"]["operation_id"].as_str().unwrap().to_owned();
	accepted(&rig.server, &submit).await;
	let age = || {
		let placement = &submit["body"]["placement"];
		let id = placement["pod_id"].as_str().unwrap();
		let journal = rig.root.path().join(format!(
			"task-pods/{id}/task-{id}-1/execution-v2-spaces/{pod}.json"
		));
		let mut state: Value = serde_json::from_slice(&fs::read(&journal).unwrap()).unwrap();
		let last = state["last_command_at"].as_f64().unwrap();
		state["last_command_at"] = json!(last - 600.);
		fs::write(&journal, state.to_string()).unwrap();
	};
	age();
	assert_eq!(idle().await, 0, "a command holds the Pod");

	*rig.cluster.leaves_processes.lock().unwrap() = Some(id.clone());
	rig.cluster.finish(&id);
	let mut poll = request("command_result");
	poll["body"]["operation_id"] = json!(id);
	let ended = accepted(&rig.server, &poll).await;
	assert_eq!(ended["left_running"], format!("{id}.left"), "{ended}");
	assert!(idle().await.as_u64().unwrap() < 60);
	age();
	assert!((600..660).contains(&idle().await.as_u64().unwrap()));
	let answer = accepted(&rig.server, &request("layer_quiesce")).await;
	assert_eq!(answer, json!({"quiescent": true}));
}

/// The archive is larger than any request the Runner accepts. Its first bytes
/// reach the server directly from the live Execution Pod with zero offline
/// reader Pods, and stopped or crashed Pods refuse with `layer_gone` (ADR 0278).
#[tokio::test]
async fn a_checkpoint_streams_from_live_pod_only_and_leaves_no_copy() {
	let content: Vec<u8> = (0..20_u32 << 20).map(|i| (i % 251) as u8).collect();
	let archive = cluster::archive_of(&content);

	let rig = Rig::new().await;
	let (_, claim) = rig.running().await;
	*rig.cluster.layer.lock().unwrap() = Some(archive.clone());
	let (mut conn, mut raw, gate) = rig
		.start_copy(&rig.checkpoint("layer_checkpoint_final", &claim))
		.await;
	assert_eq!(pods(&rig.cluster, "aidash.run/checkpoint").await.len(), 0);

	gate.notify_one();
	timeout(Duration::from_secs(20), conn.read_to_end(&mut raw))
		.await
		.unwrap()
		.unwrap();
	let answer = Answer::read(&raw);
	assert_eq!(answer.status, 200);
	assert!(answer.head.contains("content-type: application/x-tar"));
	assert!(answer.head.contains("transfer-encoding: chunked"));
	assert!(answer.head.contains("cache-control: no-store"));
	assert!(answer.complete);
	assert!(answer.body == archive, "other bytes");
	let mut files = tar::Archive::new(&answer.body[..]);
	let sizes: Vec<u64> = files
		.entries()
		.unwrap()
		.map(|file| file.unwrap().size())
		.collect();
	assert_eq!(sizes, [content.len() as u64]);

	assert_eq!(pods(&rig.cluster, "aidash.run/checkpoint").await.len(), 0);
	assert!(rig.cluster.claim(&claim).is_some());
	assert!(stored(rig.root.path()) < 1 << 20, "a copy stayed");

	// Stopped or crashed Pods never spawn offline reader Pods.
	for state in ["stopped", "crashed"] {
		let rig = Rig::new().await;
		let (pod, claim) = rig.running().await;
		let case = rig.checkpoint("layer_checkpoint_final", &claim);
		match state {
			"stopped" => drop(accepted(&rig.server, &request("pod_stop")).await),
			"crashed" => rig.cluster.crash(&pod),
			_ => {}
		}
		refused(&rig.server, &case, "layer_gone").await;
		assert_eq!(
			pods(&rig.cluster, "aidash.run/checkpoint").await.len(),
			0,
			"{state}"
		);
	}
}

/// The server saves what it received, so a copy that broke off must not end
/// like a whole one.
#[tokio::test]
async fn a_copy_that_breaks_off_is_no_whole_archive() {
	let rig = Rig::new().await;
	let (_, claim) = rig.running().await;
	let archive = cluster::archive_of(&vec![7; 1 << 20]);
	*rig.cluster.layer.lock().unwrap() = Some(archive.clone());
	let case = rig.checkpoint("layer_checkpoint_stint", &claim);
	let path = case["path"].as_str().unwrap();

	*rig.cluster.break_copy.lock().unwrap() = Some(200 << 10);
	let (mut conn, mut raw, gate) = rig.start_copy(&case).await;
	gate.notify_one();
	// A reset and a close both end it here; the framing tells what is missing.
	let _ = timeout(Duration::from_secs(10), conn.read_to_end(&mut raw))
		.await
		.unwrap();
	let broken = Answer::read(&raw);
	assert_eq!(broken.status, 200);
	assert!(!broken.complete);
	assert!(broken.body.len() < archive.len());
	assert_eq!(pods(&rig.cluster, "aidash.run/checkpoint").await.len(), 0);

	// Before the first byte there is still a status to answer with.
	*rig.cluster.break_copy.lock().unwrap() = Some(0);
	let (status, refusal) = send(&rig.server, &case).await;
	assert_eq!(status, 503, "{refusal}");
	assert_eq!(refusal["code"], "pod_unavailable");
	assert_eq!(pods(&rig.cluster, "aidash.run/checkpoint").await.len(), 0);
	*rig.cluster.break_copy.lock().unwrap() = None;

	// A server that hangs up ends the copy cleanly without reader Pods.
	let (conn, _, gate) = rig.start_copy(&case).await;
	drop(conn);
	gate.notify_one();

	let whole = rig.server.fetch(path, Some(&case["body"])).await;
	assert!(whole.complete && whole.body == archive);
}

/// Non-final `SnapshotRequest::Layer` checkpoints (`Checkpoint::Stint` /
/// `Copy`, as emitted by `ports::capabilities::runner::layer_snapshot`) must
/// leave active commands running and command admission open; only
/// `Checkpoint::Final` closes admission and quiesces active commands before
/// streaming the first byte (ADR 0278).
#[tokio::test]
async fn a_non_final_layer_checkpoint_keeps_commands_running_and_admission_open() {
	let rig = Rig::new().await;
	let (pod, claim) = rig.running().await;
	let first = accepted(&rig.server, &request("command_submit")).await;
	let first_id = first["operation_id"].as_str().unwrap().to_owned();
	*rig.cluster.layer.lock().unwrap() = Some(cluster::archive_of(&vec![3; 64 << 10]));

	let mut stint_layer = rig.checkpoint("layer_checkpoint_final", &claim);
	stint_layer["body"]["checkpoint"] = json!({"of": "stint", "id": Uuid::from_u128(99)});
	let (mut conn, mut raw, gate) = rig.start_copy(&stint_layer).await;
	gate.notify_one();
	timeout(Duration::from_secs(10), conn.read_to_end(&mut raw))
		.await
		.unwrap()
		.unwrap();
	let answer = Answer::read(&raw);
	assert_eq!(answer.status, 200);
	assert!(answer.complete);

	// No helper `stop` call was sent for the active command, and the Pod's
	// command-admission annotation was never flipped to "0".
	let commands = rig.cluster.commands.lock().unwrap().clone();
	assert!(
		!commands
			.iter()
			.any(|cmd| cmd.iter().any(|s| s == "stop") && cmd.iter().any(|s| s == &first_id)),
		"non-final Layer checkpoint must not stop active commands: {commands:?}"
	);
	let admission = rig
		.cluster
		.pod(&pod)
		.unwrap()
		.metadata
		.annotations
		.unwrap_or_default()
		.get("aidash.run/command-admission")
		.cloned();
	assert_ne!(
		admission.as_deref(),
		Some("0"),
		"non-final Layer checkpoint must not close command admission"
	);

	// A new command is still accepted afterwards.
	let mut second_req = request("command_submit");
	second_req["body"]["operation_id"] = json!(Uuid::from_u128(100));
	let second = accepted(&rig.server, &second_req).await;
	assert_eq!(second["status"], "running");
}

#[tokio::test]
async fn a_final_layer_checkpoint_closes_admission_and_quiesces_before_first_byte() {
	let rig = Rig::new().await;
	let (pod, claim) = rig.running().await;
	let first = accepted(&rig.server, &request("command_submit")).await;
	let first_id = first["operation_id"].as_str().unwrap().to_owned();
	*rig.cluster.layer.lock().unwrap() = Some(cluster::archive_of(&vec![5; 64 << 10]));

	let final_layer = rig.checkpoint("layer_checkpoint_final", &claim);
	let (mut conn, mut raw, gate) = rig.start_copy(&final_layer).await;
	// Already closed and quiesced before releasing the rest of the stream.
	let commands = rig.cluster.commands.lock().unwrap().clone();
	assert!(
		commands
			.iter()
			.any(|cmd| cmd.iter().any(|s| s == "stop") && cmd.iter().any(|s| s == &first_id)),
		"final Layer checkpoint must quiesce active commands before first byte: {commands:?}"
	);
	let admission = rig
		.cluster
		.pod(&pod)
		.unwrap()
		.metadata
		.annotations
		.unwrap_or_default()
		.get("aidash.run/command-admission")
		.cloned();
	assert_eq!(admission.as_deref(), Some("0"));
	let mut second_req = request("command_submit");
	second_req["body"]["operation_id"] = json!(Uuid::from_u128(101));
	assert_eq!(send(&rig.server, &second_req).await.0, 409);

	gate.notify_one();
	timeout(Duration::from_secs(10), conn.read_to_end(&mut raw))
		.await
		.unwrap()
		.unwrap();
	let answer = Answer::read(&raw);
	assert_eq!(answer.status, 200);
	assert!(answer.complete);
}

#[tokio::test]
async fn a_checkpoint_needs_the_layer_and_the_current_generation() {
	let rig = Rig::new().await;
	let case = request("layer_checkpoint_final");
	refused(&rig.server, &case, "layer_gone").await;

	rig.running().await;
	let mut other = case.clone();
	other["body"]["task_generation"] = json!(2);
	refused(&rig.server, &other, "stale_generation").await;
	assert!(
		!rig.cluster
			.commands
			.lock()
			.unwrap()
			.iter()
			.any(|c| c.iter().any(|s| s == "checkpoint"))
	);
}

/// Clusters without a CSI storage class fall back to a size-bounded disk
/// `emptyDir` volume (`ephemeral-<pod-uid>`) with zero PVC creation (ADR 0278).
#[tokio::test]
async fn an_empty_dir_fallback_runs_without_csi_claims() {
	let root = tempfile::tempdir().unwrap();
	let cluster = Cluster::default();
	let server = Server::start_with(&cluster, root.path(), json!({"storage_class": null})).await;

	let receipt = accepted(&server, &ensure(None, None, true)).await;
	let pod_name = receipt["pod"].as_str().unwrap();
	let pod = cluster.pod(pod_name).unwrap();
	let pod_uid = pod.metadata.uid.as_deref().unwrap();
	assert!(cluster.claim_names().is_empty());
	assert_eq!(receipt["claim_uid"], json!(format!("ephemeral-{pod_uid}")));
	let scratch = pod
		.spec
		.as_ref()
		.unwrap()
		.volumes
		.as_ref()
		.unwrap()
		.iter()
		.find(|v| v.name == "scratch")
		.unwrap();
	assert!(scratch.ephemeral.is_none());
	assert!(scratch.persistent_volume_claim.is_none());
	let empty_dir = scratch.empty_dir.as_ref().unwrap();
	assert_eq!(empty_dir.medium, None);
	assert!(empty_dir.size_limit.is_some());

	// Live checkpoint streams directly from the emptyDir Pod.
	let archive = cluster::archive_of(b"local emptyDir layer");
	*cluster.layer.lock().unwrap() = Some(archive.clone());
	let mut cp = request("layer_checkpoint_final");
	cp["body"]["claim_uid"] = receipt["claim_uid"].clone();
	let answer = server
		.fetch(cp["path"].as_str().unwrap(), Some(&cp["body"]))
		.await;
	assert_eq!(answer.status, 200);
	assert!(answer.complete && answer.body == archive);

	// Observations report the emptyDir volume by its ephemeral UID.
	let obs = server.call("/v3/task-pods/observations", None).await;
	assert_eq!(
		obs["snapshot"]["pods"][0]["claim_uid"],
		json!(format!("ephemeral-{pod_uid}"))
	);
	assert_eq!(
		obs["snapshot"]["volumes"][0]["claim_uid"],
		json!(format!("ephemeral-{pod_uid}"))
	);

	// Stopping the Pod ends the emptyDir volume cleanly.
	assert_eq!(
		accepted(&server, &request("pod_stop")).await,
		json!({"stopped": true})
	);
	assert!(cluster.pod(pod_name).is_none());
	let mut release = request("layer_release");
	release["body"]["claim_uid"] = receipt["claim_uid"].clone();
	assert_eq!(accepted(&server, &release).await, json!({"gone": true}));
}

#[tokio::test]
async fn a_release_deletes_only_the_claim_it_names() {
	let rig = Rig::new().await;
	let (pod, claim) = rig.running().await;
	let uid = rig.claim_uid(&claim);
	let release = rig.release(&uid);
	let gone = json!({"gone": true});

	// A live Pod still writes to the volume.
	refused(&rig.server, &release, "purge_unconfirmed").await;
	assert_eq!(rig.claim_uid(&claim), uid);

	// Keep the Pod-owned claim around in deleting/uncollected state so release
	// tests explicit claim verification after Pod termination.
	rig.cluster.crash(&pod);
	rig.cluster
		.keep_deleted_claims
		.store(true, Ordering::SeqCst);
	accepted(&rig.server, &request("pod_stop")).await;
	rig.cluster
		.keep_deleted_claims
		.store(false, Ordering::SeqCst);
	// Clear deletionTimestamp so we test the full delete_claim checks below.
	let mut lingering = rig.cluster.claim(&claim).unwrap();
	lingering.metadata.deletion_timestamp = None;
	rig.cluster.put_claim(lingering);

	// An incomplete read does not identify a replacement.
	let held = rig.cluster.claim(&claim).unwrap();
	let mut partial = held.clone();
	partial.metadata.uid = Some(String::new());
	rig.cluster.put_claim(partial);
	assert_eq!(send(&rig.server, &release).await.0, 503);
	rig.cluster.put_claim(held);

	// The claim it means is gone already; the one in its place stays.
	let other = rig.release("00000000-0000-0000-0000-0000000000aa");
	assert_eq!(accepted(&rig.server, &other).await, gone);
	assert_eq!(rig.claim_uid(&claim), uid);

	let mut mixed = release.clone();
	mixed["body"]["task_generation"] = json!(2);
	refused(&rig.server, &mixed, "stale_generation").await;

	// Deleting this claim would leave its volume behind.
	rig.cluster.retain_volumes.store(true, Ordering::SeqCst);
	refused(&rig.server, &release, "purge_unsupported").await;
	assert_eq!(rig.claim_uid(&claim), uid);
	rig.cluster.retain_volumes.store(false, Ordering::SeqCst);

	// Kubernetes accepted the deletion, but the volume is still there.
	rig.cluster
		.keep_deleted_claims
		.store(true, Ordering::SeqCst);
	refused(&rig.server, &release, "purge_unconfirmed").await;
	assert!(rig.cluster.claim(&claim).is_some());
	rig.cluster
		.keep_deleted_claims
		.store(false, Ordering::SeqCst);
	rig.cluster.lose_claim(&claim);
	assert_eq!(accepted(&rig.server, &release).await, gone);
}

#[tokio::test]
async fn a_deleting_claim_without_a_uid_does_not_confirm_release() {
	let rig = Rig::new().await;
	let (_, claim) = rig.running().await;
	let release = rig.release(&rig.claim_uid(&claim));
	rig.cluster
		.keep_deleted_claims
		.store(true, Ordering::SeqCst);
	accepted(&rig.server, &request("pod_stop")).await;
	rig.cluster
		.omit_deleting_claim_uid
		.store(true, Ordering::SeqCst);
	refused(&rig.server, &release, "purge_unconfirmed").await;
	assert!(
		rig.cluster
			.claim(&claim)
			.unwrap()
			.metadata
			.deletion_timestamp
			.is_some()
	);
}

#[tokio::test]
async fn a_released_layer_is_gone() {
	let rig = Rig::new().await;
	let (pod, claim) = rig.running().await;
	let uid = rig.claim_uid(&claim);
	let release = rig.release(&uid);
	// A crashed Pod still holds its ephemeral claim until release_layer cleans
	// up the ended Pod and waits for its claim to vanish.
	rig.cluster.crash(&pod);
	let answer = accepted(&rig.server, &release).await;
	assert_eq!(answer, json!({"released": true}));
	assert!(rig.cluster.pod(&pod).is_none());
	assert!(rig.cluster.claim(&claim).is_none());
	assert_eq!(accepted(&rig.server, &release).await, json!({"gone": true}));
}

/// The outbox repeats commands and the network delays them, so any of them can
/// arrive after the Task moved on.
#[tokio::test]
async fn a_late_command_never_reaches_a_newer_incarnation() {
	let logs = Logs::default();
	let captured = logs.clone();
	let _subscriber = tracing::subscriber::set_default(
		tracing_subscriber::fmt()
			.with_ansi(false)
			.with_writer(move || captured.clone())
			.finish(),
	);
	let rig = Rig::new().await;
	let (_, claim) = rig.running().await;
	let uid = rig.claim_uid(&claim);
	accepted(&rig.server, &request("pod_stop")).await;
	let current = at(successor(&rig.cluster, &claim), 2, 2);
	let receipt = accepted(&rig.server, &current).await;
	let pod = receipt["pod"].as_str().unwrap();
	let claim2 = receipt["claim"].as_str().unwrap().to_owned();
	let uid2 = rig.claim_uid(&claim2);
	let before = (rig.cluster.pod(pod), rig.cluster.claim(&claim2));
	assert!(before.0.is_some());

	// The server retires an old generation under the current Task generation.
	for call in ["pod_stop", "pod_delete"] {
		for task_generation in [1, 2] {
			let late = at(request(call), 1, task_generation);
			assert_eq!(accepted(&rig.server, &late).await, json!({"gone": true}));
		}
	}
	for late in [
		ensure(Some(&uid), None, false),
		ensure(None, None, true),
		request("pod_ensure"),
		request("layer_quiesce"),
		rig.checkpoint("layer_checkpoint_final", &claim2),
		rig.release(&uid),
	] {
		refused(&rig.server, &late, "stale_generation").await;
	}
	assert_eq!((rig.cluster.pod(pod), rig.cluster.claim(&claim2)), before);

	let log = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
	assert!(
		log.lines()
			.any(|line| line.contains("stale_generation refused")
				&& line.contains("reason=newer_journal")
				&& line.contains("pod_generation=1")
				&& line.contains(current["body"]["placement"]["pod_id"].as_str().unwrap())),
		"{log}"
	);

	// The claim was replaced: a command for the old one does not find it.
	accepted(&rig.server, &at(request("pod_stop"), 2, 2)).await;
	accepted(&rig.server, &at(rig.release(&uid2), 2, 2)).await;
	let mut fresh = at(current.clone(), 3, 3);
	fresh["body"]["claim_uid"] = Value::Null;
	fresh["body"]["restore"] = Value::Null;
	fresh["body"]["fresh"] = json!(true);
	let receipt = accepted(&rig.server, &fresh).await;
	let pod3 = receipt["pod"].as_str().unwrap();
	let claim3 = receipt["claim"].as_str().unwrap();
	let before = (rig.cluster.pod(pod3), rig.cluster.claim(claim3));
	assert_ne!(rig.claim_uid(claim3), uid2);
	let late = at(rig.release(&uid2), 3, 3);
	assert_eq!(accepted(&rig.server, &late).await, json!({"gone": true}));
	let mut late_named = at(current, 3, 3);
	late_named["body"]["claim_uid"] = json!(uid2);
	refused(&rig.server, &late_named, "layer_gone").await;
	assert_eq!((rig.cluster.pod(pod3), rig.cluster.claim(claim3)), before);
}

/// Prune runs directly inside the live Execution Pod; once the Pod stops its
/// ephemeral volume is gone (ADR 0278).
#[tokio::test]
async fn only_the_last_incarnation_of_a_layer_is_pruned() {
	let rig = Rig::new().await;
	let prune = request("layer_prune");
	let mut probe = prune.clone();
	probe["body"].as_object_mut().unwrap().remove("digest");
	assert_eq!(send(&rig.server, &probe).await.0, 400);
	probe["body"]["confirm_missing"] = json!(true);
	refused(&rig.server, &probe, "layer_gone").await;

	rig.running().await;
	refused(&rig.server, &probe, "layer_present").await;
	for chunk in ["layer_prune_chunk", "layer_prune_chunk_complete"] {
		assert_eq!(accepted(&rig.server, &request(chunk)).await, true);
	}
	assert_eq!(accepted(&rig.server, &prune).await, true);
	assert_eq!(pods(&rig.cluster, "aidash.run/checkpoint").await.len(), 0);

	accepted(&rig.server, &request("pod_stop")).await;
	refused(&rig.server, &prune, "layer_gone").await;
}

/// The routes from before #1731 let a caller without a placement touch a Task
/// Layer, so they are gone and not only unused.
#[tokio::test]
async fn the_routes_before_the_server_owned_the_layer_are_gone() {
	let rig = Rig::new().await;
	let (pod, claim) = rig.running().await;
	let body = &request("pod_stop")["body"];
	let task = "/v3/tasks/00000000-0000-0000-0000-000000000004";
	let seen = rig.cluster.commands.lock().unwrap().len();
	let mut gone: Vec<String> = ["prior", "read", "manifest"]
		.map(|route| format!("{task}/layer/{route}"))
		.into();
	for route in ["base/has", "base/chunk"] {
		gone.push(format!("{task}/{route}"));
		gone.push(format!("/v2/{route}"));
	}
	for route in ["quiesce", "checkpoint", "release", "prune", "prune-chunk"] {
		gone.push(format!("/v2/layer/{route}"));
	}
	for route in ["ensure", "stop", "delete"] {
		gone.push(format!("/v2/pods/{route}"));
	}
	// Every call names a Task and its placement now.
	for route in [
		"health",
		"commands/submit",
		"commands/stop",
		"runs/stop",
		"background/list",
		"files/write",
		"files/clear-thread",
		"python/cell",
		"mcp/call",
		"browser/stop",
		"previews/stop",
		"changes",
		"viewers/heartbeat",
	] {
		gone.push(format!("/v2/{route}"));
	}
	for path in gone {
		assert_eq!(
			rig.server.exchange(&path, Some(body)).await.0,
			404,
			"{path}"
		);
	}
	assert_eq!(rig.cluster.commands.lock().unwrap().len(), seen);
	assert!(rig.cluster.pod(&pod).is_some() && rig.cluster.claim(&claim).is_some());

	// The server resets a Task Layer itself, so nothing here changes one.
	let uid = json!(rig.cluster.pod(&pod).unwrap().metadata.uid);
	let reset = json!({"scratch_space_id": body["scratch_space_id"], "pod_uid": uid});
	let path = "/v2/pods/request-system-reset";
	let (status, refusal) = rig.server.exchange(path, Some(&reset)).await;
	assert_eq!(
		(status, &refusal["code"], &refusal["message"]),
		(
			409,
			&json!("settings_mismatch"),
			&json!("Reset the affected Task Layer from the Scratch Space")
		)
	);
	assert_eq!(rig.cluster.commands.lock().unwrap().len(), seen);
	assert_eq!(json!(rig.cluster.pod(&pod).unwrap().metadata.uid), uid);
}

/// The server asks by Space, and only one Task Pod can answer for it.
#[tokio::test]
async fn the_health_of_a_space_is_that_of_its_only_pod() {
	let rig = Rig::new().await;
	let space = request("pod_stop")["body"]["scratch_space_id"].clone();
	let health = async |space: &Value| {
		let body = json!({"scratch_space_id": space});
		rig.server.call("/v2/pods/health", Some(&body)).await
	};
	let none = |space: &Value| json!({"scratch_space_id":space,"pod_uid":null,"cause":null,"asked":null,"detail":null});
	assert_eq!(health(&space).await, none(&space));

	let (pod, _) = rig.running().await;
	let row = health(&space).await;
	assert_eq!(
		row["pod_uid"],
		json!(rig.cluster.pod(&pod).unwrap().metadata.uid)
	);
	let rows = rig.server.call("/v2/allocations", None).await;
	assert_eq!(rows, json!([row]));
	let other = json!(Uuid::new_v4());
	assert_eq!(health(&other).await, none(&other));

	// A second Task of the Space makes the question ambiguous.
	let mut second = request("pod_ensure");
	for part in ["task_id", "pod_id", "layer_id"] {
		second["body"]["placement"][part] = json!(Uuid::new_v4());
	}
	let task = second["body"]["placement"]["task_id"].as_str().unwrap();
	second["path"] = json!(format!("/v3/tasks/{task}/pods/ensure"));
	accepted(&rig.server, &second).await;
	assert_eq!(health(&space).await, none(&space));
}
