//! What a Task Layer holds: the bytes it uses, and the Thread files the server
//! has deleted from its Pod-owned ephemeral volume (ADR 0278).
use super::{
	task_layers::{Rig, at},
	task_pods::{accepted, refused, send, successor},
	*,
};

/// A file call on the Task Pod that `pod_ensure` starts.
fn files(route: &str, body: Value) -> Value {
	let mut case = request("command_result");
	let envelope = case["body"].take();
	case["path"] = json!(format!(
		"/v3/tasks/00000000-0000-0000-0000-000000000004/files/{route}"
	));
	case["body"] = body;
	for part in ["placement", "lease_expires_at"] {
		case["body"][part] = envelope[part].clone();
	}
	case
}
fn status(thread: Uuid, ticket: &str) -> Value {
	let body = json!({"thread_id":thread,"wipe_ticket":ticket,"include_precondition":true});
	files("clear-status", body)
}
/// Clear a Thread from the volume that `probe` described.
fn clear(thread: Uuid, ticket: &str, probe: &Value) -> Value {
	let mut wipe = probe["precondition"].clone();
	wipe["ticket"] = json!(ticket);
	let mut case = clear_now(thread);
	case["body"]["wipe_ticket"] = wipe;
	case
}
fn clear_now(thread: Uuid) -> Value {
	let mut settings = request("pod_ensure")["body"].clone();
	for part in ["placement", "lease_expires_at"] {
		settings.as_object_mut().unwrap().remove(part);
	}
	files(
		"clear-thread",
		json!({"thread_id":thread,"settings":settings}),
	)
}
fn ran(cluster: &Cluster, operation: &str) -> usize {
	let commands = cluster.commands.lock().unwrap();
	let operation = operation.to_owned();
	commands.iter().filter(|c| c.contains(&operation)).count()
}
fn cleared(cluster: &Cluster) -> usize {
	ran(cluster, "clear_thread") + ran(cluster, "wipe_thread")
}
/// The corpus patch, claimed on the volume that `receipt` names.
fn patch(receipt: &Value) -> Value {
	let mut case = request("file_patch");
	case["body"]["claim_uid"] = receipt["claim_uid"].clone();
	if let Some(clears) = receipt.get("clears") {
		case["body"]["clears"] = clears.clone();
	}
	case
}
/// The Thread wipes counted on the volume.
fn counted(cluster: &Cluster, claim: &str) -> String {
	let annotations = cluster.claim(claim).unwrap().metadata.annotations;
	annotations.unwrap()["aidash.run/thread-clears"].clone()
}

/// The server repeats a wipe until it is answered. The receipt is on the
/// Pod-owned CSI ephemeral claim, so a restarted Runner finds it too.
#[tokio::test]
async fn a_thread_is_wiped_once_from_the_volume_the_server_probed() {
	let rig = Rig::new().await;
	let (_, claim) = rig.running().await;
	let uid = rig.claim_uid(&claim);
	let thread = Uuid::new_v4();
	let before = accepted(&rig.server, &status(thread, "1")).await;
	assert_eq!(
		before,
		json!({"wiped":false,"volume":"present","precondition":{"claim_uid":uid,"receipt":null}})
	);
	for _ in 0..2 {
		let answer = accepted(&rig.server, &clear(thread, "1", &before)).await;
		assert_eq!(answer, json!({"cleared":true}));
		assert_eq!(cleared(&rig.cluster), 1);
		assert_eq!(counted(&rig.cluster, &claim), "1");
	}
	let after = accepted(&rig.server, &status(thread, "1")).await;
	assert_eq!(
		(&after["wiped"], &after["volume"]),
		(&json!(true), &json!("present"))
	);
	let other = accepted(&rig.server, &status(Uuid::new_v4(), "1")).await;
	assert_eq!(other["wiped"], false);

	// A restarted Runner reads the wipe receipt from the live Pod's ephemeral claim.
	let root = tempfile::tempdir().unwrap();
	let fresh = Server::start(&rig.cluster, root.path()).await;
	accepted(&fresh, &request("pod_ensure")).await;
	let probe = accepted(&fresh, &status(thread, "2")).await;
	assert_eq!(probe["wiped"], false);
	assert_eq!(
		probe["precondition"],
		json!({"claim_uid":uid,"receipt":"1"})
	);
	let kept = accepted(&fresh, &status(thread, "1")).await;
	assert_eq!(kept["wiped"], true);

	// What the server saw before the last wipe no longer holds.
	refused(&fresh, &clear(thread, "2", &before), "stale_generation").await;
	let mut lost = probe.clone();
	lost["precondition"]["claim_uid"] = json!(Uuid::new_v4());
	refused(&fresh, &clear(thread, "2", &lost), "stale_generation").await;
	assert_eq!(cleared(&rig.cluster), 1);
	accepted(&fresh, &clear(thread, "2", &probe)).await;
	assert_eq!(cleared(&rig.cluster), 2);
}

/// A patch names the volume it was claimed for. A restored or recreated volume
/// holds no receipt of it, so applying it there could apply it twice (#2188).
#[tokio::test]
async fn a_patch_claimed_for_another_volume_never_reaches_the_guest() {
	let rig = Rig::new().await;
	let receipt = accepted(&rig.server, &request("pod_ensure")).await;
	let uid = rig.claim_uid(receipt["claim"].as_str().unwrap());
	assert_eq!(receipt["claim_uid"], json!(uid));

	let other = json!({"claim_uid":Uuid::new_v4()});
	refused(&rig.server, &patch(&other), "layer_gone").await;
	assert_eq!(ran(&rig.cluster, "patch"), 0);
}

/// A Thread wipe removes files from the same volume and keeps the patch
/// receipts, so the volume's identity counts wipes beside the claim UID.
#[tokio::test]
async fn a_patch_claimed_before_a_thread_wipe_never_reaches_the_guest() {
	let rig = Rig::new().await;
	let first = accepted(&rig.server, &request("pod_ensure")).await;
	assert_eq!(first["clears"], Value::Null);
	let claim = first["claim"].as_str().unwrap();
	accepted(&rig.server, &patch(&first)).await;

	accepted(&rig.server, &clear_now(Uuid::new_v4())).await;
	refused(&rig.server, &patch(&first), "layer_gone").await;
	assert_eq!(ran(&rig.cluster, "patch"), 1);

	// A restarted Runner sees the updated wipe count on the live Pod's claim.
	let root = tempfile::tempdir().unwrap();
	let fresh = Server::start(&rig.cluster, root.path()).await;
	let refreshed = accepted(&fresh, &request("pod_ensure")).await;
	assert_eq!(refreshed["claim_uid"], first["claim_uid"]);
	assert_eq!(refreshed["clears"], 1);
	accepted(&fresh, &patch(&refreshed)).await;

	// A replacement Pod gets a fresh Pod-owned ephemeral volume (ADR 0278).
	accepted(&fresh, &request("pod_stop")).await;
	let replaced = accepted(&fresh, &successor(&rig.cluster, claim)).await;
	assert_ne!(replaced["claim_uid"], first["claim_uid"]);
	assert_eq!(replaced["clears"], Value::Null);
	accepted(&fresh, &at(patch(&replaced), 2, 1)).await;
}

/// The Runner's check and the patch are two steps, and no lock spans them. A wipe that
/// falls between them is refused by the helper, which keeps its count (#2199).
#[tokio::test]
async fn a_patch_checked_before_a_thread_wipe_is_refused_by_the_helper() {
	let rig = Rig::new().await;
	let first = accepted(&rig.server, &request("pod_ensure")).await;
	let hold = Cluster::arm(&rig.cluster.patch_exec);
	let case = patch(&first);
	let (answered, ()) = tokio::join!(send(&rig.server, &case), async {
		hold.entered().await;
		accepted(&rig.server, &clear_now(Uuid::new_v4())).await;
		hold.release();
	});
	assert_eq!(
		(answered.0, &answered.1["code"]),
		(409, &json!("layer_gone"))
	);
}

/// Without its receipt a wipe is not proven, so the server must send it again.
#[tokio::test]
async fn a_wipe_without_a_receipt_is_no_wipe() {
	let rig = Rig::new().await;
	rig.running().await;
	let thread = Uuid::new_v4();
	let probe = accepted(&rig.server, &status(thread, "7")).await;
	let wipe = clear(thread, "7", &probe);
	for (code, status, want) in [
		(409, 409, "stale_generation"),
		(404, 409, "stale_generation"),
		(500, 503, "pod_unavailable"),
	] {
		*rig.cluster.refuse_claim_patch.lock().unwrap() = Some(code);
		let (answered, refusal) = send(&rig.server, &wipe).await;
		assert_eq!(
			(answered, &refusal["code"]),
			(status, &json!(want)),
			"{code}"
		);
	}
	*rig.cluster.refuse_claim_patch.lock().unwrap() = None;
	let still = accepted(&rig.server, &status(thread, "7")).await;
	assert_eq!(still, probe);
	accepted(&rig.server, &wipe).await;

	for ticket in ["", "x", "-1"] {
		let (answered, _) = send(&rig.server, &status(thread, ticket)).await;
		assert_eq!(answered, 400, "{ticket}");
		let (answered, _) = send(&rig.server, &clear(thread, ticket, &probe)).await;
		assert_eq!(answered, 400, "{ticket}");
	}
	let mut foreign = wipe;
	foreign["body"]["settings"]["scratch_space_id"] = json!(Uuid::new_v4());
	assert_eq!(send(&rig.server, &foreign).await.0, 400);
}

/// A stored copy of the Layer may still hold the files of a Thread, so a volume
/// that is not there proves no wipe.
#[tokio::test]
async fn an_absent_volume_is_reported_absent() {
	let rig = Rig::new().await;
	let thread = Uuid::new_v4();
	let absent = accepted(&rig.server, &status(thread, "1")).await;
	assert_eq!(absent, json!({"wiped":false,"volume":"absent"}));
	let probe = json!({"precondition":{"claim_uid":Uuid::new_v4(),"receipt":null}});
	let wipe = clear(thread, "1", &probe);
	refused(&rig.server, &wipe, "stale_generation").await;
	// Without a ticket the server only wants the files gone.
	let answer = accepted(&rig.server, &clear_now(thread)).await;
	assert_eq!(answer, json!({"cleared":true}));
	assert_eq!(cleared(&rig.cluster), 0);
}

/// Under ADR 0278, storage usage is measured from the live Execution Pod.
/// Once the Pod stops, its Pod-owned ephemeral volume is gone and usage is 0
/// with no offline reader Pods created.
#[tokio::test]
async fn a_layer_is_measured_from_its_live_pod_only() {
	let rig = Rig::new().await;
	let space = request("pod_stop")["body"]["scratch_space_id"].clone();
	let usage = files("usage", json!({"scratch_space_id":space}));
	assert_eq!(
		accepted(&rig.server, &usage).await,
		json!({"bytes":0,"root_bytes":0})
	);

	let (pod, _) = rig.running().await;
	assert_eq!(
		accepted(&rig.server, &usage).await,
		json!({"bytes":2048,"root_bytes":321})
	);
	accepted(&rig.server, &request("pod_stop")).await;
	assert!(rig.cluster.pod(&pod).is_none());
	assert_eq!(
		accepted(&rig.server, &usage).await,
		json!({"bytes":0,"root_bytes":0})
	);

	let mut foreign = usage.clone();
	foreign["body"]["scratch_space_id"] = json!(Uuid::new_v4());
	assert_eq!(send(&rig.server, &foreign).await.0, 400);
}
