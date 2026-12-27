//! A Task Layer outlives the Pods that mount it. The server names the claim and
//! the generations on every call, and the Runner keeps no copy (ADR 0217).
use super::{
	task_pods::{accepted, refused, send, successor},
	*,
};
use aidash_runner::kube_transport::KubeTransport;
use tokio::sync::Notify;

pub const READER: &str = "aidash.run/checkpoint";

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
	/// A checkpoint request for the volume the corpus Layer holds now.
	pub fn checkpoint(&self, scenario: &str) -> Value {
		let mut case = request(scenario);
		let layer = case["body"]["placement"]["layer_id"].as_str().unwrap();
		let claim = self.cluster.claim(&format!("task-layer-{layer}"));
		if let Some(claim) = claim {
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
	let layer = "task-layer-00000000-0000-0000-0000-000000000006";
	let lost = "00000000-0000-0000-0000-0000000000aa";
	for expected in [
		ensure(Some(lost), None, false),
		ensure(Some(lost), None, true),
		ensure(Some(lost), Some("stint"), false),
	] {
		refused(&rig.server, &expected, "layer_gone").await;
		assert!(rig.cluster.claim(layer).is_none(), "{expected}");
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
	assert!(rig.cluster.claim(layer).is_none());

	// Only a fresh Layer gets a volume, and a claim of another UID is not it.
	let (pod, claim) = rig.running().await;
	assert_eq!(claim, layer);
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
async fn ending_a_pod_keeps_its_task_layer() {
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
		assert_eq!(rig.claim_uid(&claim), uid);
		// The server repeats the call until the Pod is confirmed gone.
		assert_eq!(accepted(&rig.server, &end).await, json!({"gone": true}));
		assert_eq!(rig.claim_uid(&claim), uid);

		// The ended generation stays ended; the next one gets the same volume.
		let again = ensure(Some(&uid), None, false);
		refused(&rig.server, &again, "stale_generation").await;
		accepted(&rig.server, &successor(&rig.cluster, &claim)).await;
		assert_eq!(rig.claim_uid(&claim), uid);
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
	let end = request("pod_delete");
	assert_eq!(accepted(&rig.server, &end).await, json!({"gone": true}));
	let late = ensure(Some(&uid), None, false);
	refused(&rig.server, &late, "stale_generation").await;
	assert!(rig.cluster.pod(&pod).is_none());

	let never = at(request("pod_stop"), 7, 1);
	assert_eq!(accepted(&rig.server, &never).await, json!({"gone": true}));
	let late = at(ensure(Some(&uid), None, false), 7, 1);
	refused(&rig.server, &late, "stale_generation").await;
}

#[tokio::test]
async fn a_busy_pod_is_not_quiescent() {
	let rig = Rig::new().await;
	let (pod, claim) = rig.running().await;
	accepted(&rig.server, &request("command_submit")).await;
	let quiesce = request("layer_quiesce");
	let answer = accepted(&rig.server, &quiesce).await;
	assert_eq!(answer, json!({"quiescent": false}));
	assert!(rig.cluster.pod(&pod).is_some());

	accepted(&rig.server, &request("pod_stop")).await;
	let answer = accepted(&rig.server, &quiesce).await;
	assert_eq!(answer, json!({"quiescent": true}));
	assert!(rig.cluster.claim(&claim).is_some());
}

/// The archive is larger than any request the Runner accepts. Its first bytes
/// reach the server while the helper still reads the rest.
#[tokio::test]
async fn a_checkpoint_streams_the_layer_and_leaves_no_copy() {
	let content: Vec<u8> = (0..20_u32 << 20).map(|i| (i % 251) as u8).collect();
	let archive = cluster::archive_of(&content);
	for state in ["running", "stopped", "crashed"] {
		let rig = Rig::new().await;
		let (pod, claim) = rig.running().await;
		match state {
			"stopped" => drop(accepted(&rig.server, &request("pod_stop")).await),
			"crashed" => rig.cluster.crash(&pod),
			_ => {}
		}
		*rig.cluster.layer.lock().unwrap() = Some(archive.clone());
		let (mut conn, mut raw, gate) = rig
			.start_copy(&rig.checkpoint("layer_checkpoint_final"))
			.await;
		// Without a sandbox that runs, a Pod that can only read mounts the volume.
		let readers = pods(&rig.cluster, READER).await;
		assert_eq!(readers.len(), usize::from(state != "running"), "{state}");
		for reader in readers {
			let spec = &reader["spec"];
			assert_eq!(spec["containers"][0]["volumeMounts"][0]["readOnly"], true);
			assert_eq!(
				spec["volumes"][0]["persistentVolumeClaim"]["claimName"],
				json!(claim)
			);
		}

		gate.notify_one();
		timeout(Duration::from_secs(20), conn.read_to_end(&mut raw))
			.await
			.unwrap()
			.unwrap();
		let answer = Answer::read(&raw);
		assert_eq!(answer.status, 200, "{state}");
		assert!(answer.head.contains("content-type: application/x-tar"));
		assert!(answer.head.contains("transfer-encoding: chunked"));
		assert!(answer.head.contains("cache-control: no-store"));
		assert!(answer.complete, "{state}");
		assert!(answer.body == archive, "{state}: other bytes");
		let mut files = tar::Archive::new(&answer.body[..]);
		let sizes: Vec<u64> = files
			.entries()
			.unwrap()
			.map(|file| file.unwrap().size())
			.collect();
		assert_eq!(sizes, [content.len() as u64], "{state}");

		assert_eq!(pods(&rig.cluster, READER).await.len(), 0, "{state}");
		assert!(rig.cluster.claim(&claim).is_some());
		assert!(stored(rig.root.path()) < 1 << 20, "{state}: a copy stayed");
	}
}

/// The server saves what it received, so a copy that broke off must not end
/// like a whole one.
#[tokio::test]
async fn a_copy_that_breaks_off_is_no_whole_archive() {
	let rig = Rig::new().await;
	rig.running().await;
	accepted(&rig.server, &request("pod_stop")).await;
	let archive = cluster::archive_of(&vec![7; 1 << 20]);
	*rig.cluster.layer.lock().unwrap() = Some(archive.clone());
	let case = rig.checkpoint("layer_checkpoint_stint");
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
	assert_eq!(pods(&rig.cluster, READER).await.len(), 0);

	// Before the first byte there is still a status to answer with.
	*rig.cluster.break_copy.lock().unwrap() = Some(0);
	let (status, refusal) = send(&rig.server, &case).await;
	assert_eq!(status, 503, "{refusal}");
	assert_eq!(refusal["code"], "pod_unavailable");
	assert_eq!(pods(&rig.cluster, READER).await.len(), 0);
	*rig.cluster.break_copy.lock().unwrap() = None;

	// A server that hangs up ends the copy and its Pod.
	let (conn, _, gate) = rig.start_copy(&case).await;
	assert_eq!(pods(&rig.cluster, READER).await.len(), 1);
	drop(conn);
	gate.notify_one();
	timeout(Duration::from_secs(5), async {
		while !pods(&rig.cluster, READER).await.is_empty() {
			tokio::time::sleep(Duration::from_millis(20)).await;
		}
	})
	.await
	.expect("the reader outlived its request");

	let whole = rig.server.fetch(path, Some(&case["body"])).await;
	assert!(whole.complete && whole.body == archive);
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

/// An empty archive is right only while no Pod ever used the volume.
#[tokio::test]
async fn a_volume_that_binds_during_the_checks_is_not_read_as_empty() {
	let rig = Rig::new().await;
	let (_, claim) = rig.running().await;
	accepted(&rig.server, &request("pod_stop")).await;
	rig.cluster.unbind(&claim);
	let case = rig.checkpoint("layer_checkpoint_stint");
	let path = case["path"].as_str().unwrap();
	let empty = rig.server.fetch(path, Some(&case["body"])).await;
	assert!(empty.complete && empty.body == vec![0; 10240]);

	*rig.cluster.bind_on_list.lock().unwrap() = Some(claim);
	refused(&rig.server, &case, "stale_generation").await;
	let whole = rig.server.fetch(path, Some(&case["body"])).await;
	assert!(whole.complete && whole.body != empty.body);
}

/// The deletion of a reader can fail after its request was answered.
#[tokio::test]
async fn the_monitor_removes_a_reader_that_no_request_uses() {
	let rig = Rig::new().await;
	rig.running().await;
	accepted(&rig.server, &request("pod_stop")).await;
	*rig.cluster.layer.lock().unwrap() = Some(cluster::archive_of(&vec![7; 1 << 20]));
	let case = rig.checkpoint("layer_checkpoint_stint");
	let (_conn, _, gate) = rig.start_copy(&case).await;
	let mut left: k8s_openapi::api::core::v1::Pod =
		serde_json::from_value(pods(&rig.cluster, READER).await[0].clone()).unwrap();
	let used = left.metadata.name.clone().unwrap();
	let other = uuid::Uuid::new_v4().to_string();
	left.metadata.name = Some(format!("layer-read-{other}"));
	left.metadata
		.labels
		.as_mut()
		.unwrap()
		.insert(READER.into(), other);
	rig.cluster.create(&left).await.unwrap();

	rig.server.monitor();
	timeout(Duration::from_secs(5), async {
		while pods(&rig.cluster, READER).await.len() > 1 {
			tokio::time::sleep(Duration::from_millis(20)).await;
		}
	})
	.await
	.expect("the abandoned reader stayed");
	assert!(rig.cluster.pod(&used).is_some());
	gate.notify_one();
}

#[tokio::test]
async fn a_release_deletes_only_the_claim_it_names() {
	let rig = Rig::new().await;
	let (_, claim) = rig.running().await;
	let uid = rig.claim_uid(&claim);
	let release = rig.release(&uid);
	let gone = json!({"gone": true});

	// A Pod still writes to the volume.
	refused(&rig.server, &release, "purge_unconfirmed").await;
	assert_eq!(rig.claim_uid(&claim), uid);
	accepted(&rig.server, &request("pod_stop")).await;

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
	accepted(&rig.server, &request("pod_stop")).await;
	rig.cluster
		.keep_deleted_claims
		.store(true, Ordering::SeqCst);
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
	let (_, claim) = rig.running().await;
	let release = rig.release(&rig.claim_uid(&claim));
	accepted(&rig.server, &request("pod_stop")).await;
	let answer = accepted(&rig.server, &release).await;
	assert_eq!(answer, json!({"released": true}));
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
	let before = (rig.cluster.pod(pod), rig.cluster.claim(&claim));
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
		rig.checkpoint("layer_checkpoint_final"),
		rig.release(&uid),
	] {
		refused(&rig.server, &late, "stale_generation").await;
	}
	assert_eq!((rig.cluster.pod(pod), rig.cluster.claim(&claim)), before);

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
	accepted(&rig.server, &at(rig.release(&uid), 2, 2)).await;
	let mut fresh = at(current.clone(), 3, 3);
	fresh["body"]["claim_uid"] = Value::Null;
	fresh["body"]["fresh"] = json!(true);
	let receipt = accepted(&rig.server, &fresh).await;
	let pod = receipt["pod"].as_str().unwrap();
	let before = (rig.cluster.pod(pod), rig.cluster.claim(&claim));
	assert_ne!(rig.claim_uid(&claim), uid);
	let late = at(rig.release(&uid), 3, 3);
	assert_eq!(accepted(&rig.server, &late).await, json!({"gone": true}));
	let late = at(current, 3, 3);
	refused(&rig.server, &late, "layer_gone").await;
	assert_eq!((rig.cluster.pod(pod), rig.cluster.claim(&claim)), before);
}

/// The list was computed from the files one incarnation left behind.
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
	refused(&rig.server, &prune, "stale_generation").await;
	accepted(&rig.server, &request("pod_stop")).await;
	let later = at(prune.clone(), 2, 1);
	refused(&rig.server, &later, "unconfirmed_layer_volume").await;
	assert_eq!(accepted(&rig.server, &prune).await, true);
	assert_eq!(pods(&rig.cluster, READER).await.len(), 0);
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
