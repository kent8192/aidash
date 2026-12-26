//! The Runner keeps no Task Pod state of its own (ADR 0217): Kubernetes holds
//! the placement, and the server decides which Pod starts and stops.
use super::*;
use aidash_runner::kube_transport::KubeTransport;

const OBSERVATIONS: &str = "/v3/task-pods/observations";

pub async fn send(server: &Server, case: &Value) -> (u16, Value) {
	server
		.exchange(case["path"].as_str().unwrap(), Some(&case["body"]))
		.await
}
pub async fn accepted(server: &Server, case: &Value) -> Value {
	let (status, answer) = send(server, case).await;
	assert_eq!(status, 200, "{}: {answer}", case["path"]);
	answer
}
pub async fn refused(server: &Server, case: &Value, code: &str) {
	let (status, refusal) = send(server, case).await;
	assert_eq!(status, 409, "{}: {refusal}", case["path"]);
	assert_eq!(refusal["code"], code, "{}", case["path"]);
}
async fn refused_as_stale(server: &Server, case: &Value) {
	refused(server, case, "stale_generation").await;
}
/// The next Pod of the Task, on the claim the server knows by its UID.
pub fn successor(cluster: &Cluster, claim: &str) -> Value {
	let mut case = request("pod_ensure_next_generation");
	case["body"]["claim_uid"] = json!(cluster.claim(claim).unwrap().metadata.uid);
	case["body"]["fresh"] = json!(false);
	case
}

#[tokio::test]
async fn a_successor_waits_until_the_server_stops_the_incumbent() {
	let root = tempfile::tempdir().unwrap();
	let cluster = Cluster::default();
	let server = Server::start(&cluster, root.path()).await;
	let first = request("pod_ensure");
	let old = accepted(&server, &first).await;
	let (old_name, claim) = (old["pod"].as_str().unwrap(), old["claim"].as_str().unwrap());
	let second = successor(&cluster, claim);
	let uid = cluster.pod(old_name).unwrap().metadata.uid;
	let labels = cluster.claim(claim).unwrap().metadata.labels;
	let keys: Vec<_> = labels.as_ref().unwrap().keys().collect();
	assert_eq!(keys, ["aidash.run/scratch-space", "aidash.run/task-layer"]);

	refused_as_stale(&server, &second).await;
	assert_eq!(cluster.pod(old_name).unwrap().metadata.uid, uid);

	accepted(&server, &request("pod_stop")).await;
	let new = accepted(&server, &second).await;
	// A claim outlives its Pods, so its labels never change (ADR 0217).
	assert_eq!(cluster.claim(claim).unwrap().metadata.labels, labels);

	refused_as_stale(&server, &first).await;
	assert!(cluster.pod(old_name).is_none());
	assert!(cluster.pod(new["pod"].as_str().unwrap()).is_some());
}

#[tokio::test]
async fn a_runner_that_lost_its_journal_reads_the_fences_from_kubernetes() {
	let cluster = Cluster::default();
	let (lost, fresh) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
	let server = Server::start(&cluster, lost.path()).await;
	let first = accepted(&server, &request("pod_ensure")).await;
	accepted(&server, &request("pod_stop")).await;
	let second = successor(&cluster, first["claim"].as_str().unwrap());
	let pod = accepted(&server, &second).await["pod"]
		.as_str()
		.unwrap()
		.to_owned();
	let uid = cluster.pod(&pod).unwrap().metadata.uid;
	server.shutdown().await;

	let server = Server::start(&cluster, fresh.path()).await;
	refused_as_stale(&server, &request("pod_ensure")).await;
	let poll = server.call(OBSERVATIONS, None).await;
	let listed = poll["snapshot"]["pods"].as_array().unwrap();
	assert_eq!(listed.len(), 1);
	assert_eq!(listed[0]["pod_generation"], 2);
	assert_eq!(listed[0]["uid"], json!(uid));
	assert_eq!(accepted(&server, &second).await["pod"], pod);
	assert_eq!(cluster.pod(&pod).unwrap().metadata.uid, uid);
}

#[tokio::test]
async fn a_task_claims_a_warm_pod_and_the_pool_lets_go_of_it() {
	let root = tempfile::tempdir().unwrap();
	let cluster = Cluster::default();
	let server = Server::start(&cluster, root.path()).await;
	let (warm, retire) = (request("warm_pod_ensure"), request("warm_pod_retire"));
	assert_eq!(accepted(&server, &warm).await, json!({"accepted":true}));
	let poll = server.call(OBSERVATIONS, None).await;
	let spare = poll["snapshot"]["pods"][0].clone();
	assert_eq!(spare["pod_id"], warm["body"]["pod_id"]);
	assert_eq!(spare["task_layer_id"], Value::Null);
	assert_eq!(spare["task_generation"], Value::Null);

	let mut task = request("pod_ensure");
	task["body"]["placement"]["pod_id"] = warm["body"]["pod_id"].clone();
	task["body"]["placement"]["layer_id"] = warm["body"]["pod_id"].clone();
	accepted(&server, &task).await;
	let poll = server.call(OBSERVATIONS, None).await;
	let claimed = &poll["snapshot"]["pods"][0];
	assert_eq!(claimed["uid"], spare["uid"]);
	assert_eq!(claimed["task_layer_id"], warm["body"]["pod_id"]);
	assert_eq!(claimed["task_generation"], 1);
	assert_eq!(claimed["claim_uid"], spare["claim_uid"]);

	refused_as_stale(&server, &retire).await;
	refused_as_stale(&server, &warm).await;
	let poll = server.call(OBSERVATIONS, None).await;
	assert_eq!(poll["snapshot"]["pods"][0]["uid"], spare["uid"]);
}

/// The Pod that carried the Task's label is gone, but its volume is the Task's.
#[tokio::test]
async fn a_late_retire_keeps_the_volume_a_task_took_over() {
	let root = tempfile::tempdir().unwrap();
	let cluster = Cluster::default();
	let server = Server::start(&cluster, root.path()).await;
	let (warm, retire) = (request("warm_pod_ensure"), request("warm_pod_retire"));
	accepted(&server, &warm).await;
	let mut task = request("pod_ensure");
	task["body"]["placement"]["pod_id"] = warm["body"]["pod_id"].clone();
	task["body"]["placement"]["layer_id"] = warm["body"]["pod_id"].clone();
	let pod = accepted(&server, &task).await["pod"].clone();
	cluster.evict(pod.as_str().unwrap());

	refused_as_stale(&server, &retire).await;
	refused_as_stale(&server, &warm).await;
	assert_eq!(cluster.claim_names().len(), 1);
}

/// Without the journal, only the ended Pod still says that a later one ran.
#[tokio::test]
async fn an_ended_later_pod_still_refuses_the_earlier_generation() {
	let cluster = Cluster::default();
	let (lost, fresh) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
	let server = Server::start(&cluster, lost.path()).await;
	let first = accepted(&server, &request("pod_ensure")).await;
	let claim = first["claim"].as_str().unwrap();
	accepted(&server, &request("pod_stop")).await;
	let second = accepted(&server, &successor(&cluster, claim)).await;
	cluster.crash(second["pod"].as_str().unwrap());
	server.shutdown().await;

	let server = Server::start(&cluster, fresh.path()).await;
	let mut release = request("layer_release");
	release["body"]["claim_uid"] = json!(cluster.claim(claim).unwrap().metadata.uid);
	for late in [request("pod_ensure"), request("layer_quiesce"), release] {
		refused_as_stale(&server, &late).await;
	}
	assert!(cluster.claim(claim).is_some());
}

#[tokio::test]
async fn a_retired_warm_generation_never_comes_back() {
	let root = tempfile::tempdir().unwrap();
	let cluster = Cluster::default();
	let server = Server::start(&cluster, root.path()).await;
	let (mut warm, retire) = (request("warm_pod_ensure"), request("warm_pod_retire"));
	accepted(&server, &warm).await;
	for _ in 0..2 {
		assert_eq!(accepted(&server, &retire).await, json!({"retired":true}));
		let snapshot = &server.call(OBSERVATIONS, None).await["snapshot"];
		assert_eq!(snapshot["pods"], json!([]));
		assert_eq!(snapshot["volumes"], json!([]));
	}
	refused_as_stale(&server, &warm).await;
	warm["body"]["generation"] = json!(2);
	assert_eq!(accepted(&server, &warm).await, json!({"accepted":true}));
}

/// An ended Pod still holds its volume, and a Runner that lost its journal
/// knows it only from Kubernetes.
#[tokio::test]
async fn an_ended_warm_pod_is_retired_without_the_journal() {
	let root = tempfile::tempdir().unwrap();
	let cluster = Cluster::default();
	let server = Server::start(&cluster, root.path()).await;
	accepted(&server, &request("warm_pod_ensure")).await;
	let pods = cluster.list("").await.unwrap();
	let name = pods[0].metadata.name.clone().unwrap();
	cluster.crash(&name);
	server.shutdown().await;
	std::fs::remove_dir_all(root.path().join("task-pods")).unwrap();

	let server = Server::start(&cluster, root.path()).await;
	let retired = accepted(&server, &request("warm_pod_retire")).await;
	assert_eq!(retired, json!({"retired":true}));
	assert!(cluster.pod(&name).is_none());
	assert!(cluster.claim_names().is_empty());
}

/// The server stops an incompatible Pod at once, so a Pod that has not proved
/// anything yet must not look like one.
#[tokio::test]
async fn task_pod_observations_claim_nothing_for_a_pod_that_only_starts() {
	let root = tempfile::tempdir().unwrap();
	let cluster = Cluster::default();
	let server = Server::start(&cluster, root.path()).await;
	let ensured = accepted(&server, &request("pod_ensure")).await;
	let name = ensured["pod"].as_str().unwrap();
	let first = server.call(OBSERVATIONS, None).await;
	assert_eq!(first["snapshot"]["pods"][0]["base"]["compatible"], true);

	let pod = cluster.pod(name).unwrap();
	cluster.evict(name);
	let replacement = cluster.create(&pod).await.unwrap().metadata.uid;
	cluster.starting(name);
	let poll = server.call(OBSERVATIONS, None).await;
	let starting = &poll["snapshot"]["pods"][0];
	assert_eq!(starting["uid"], json!(replacement));
	assert_eq!(starting["ready"], false);
	assert_eq!(starting["base"], Value::Null);
	let events = poll["observations"].as_array().unwrap();
	assert_eq!(events.len(), 1);
	assert_eq!(events[0]["kind"], "pod_gone");
	assert_eq!(events[0]["uid"], json!(pod.metadata.uid));
}

#[tokio::test]
async fn task_pod_observations_report_a_helper_this_runner_cannot_drive() {
	let root = tempfile::tempdir().unwrap();
	let mut cluster = Cluster::default();
	cluster.incompatible_peer = Some("aidash-pod-helper");
	let server = Server::start(&cluster, root.path()).await;
	accepted(&server, &request("pod_ensure")).await;
	let poll = server.call(OBSERVATIONS, None).await;
	let pod = &poll["snapshot"]["pods"][0];
	assert_eq!(pod["base"]["compatible"], false);
	assert_eq!(pod["ready"], false);
}

#[tokio::test]
async fn duty_shell_command_carries_thread_hint_and_warns_only_for_foreign_threads() {
	use base64::{Engine as _, engine::general_purpose::STANDARD};

	let root = tempfile::tempdir().unwrap();
	let cluster = Cluster::default();
	let server = Server::start(&cluster, root.path()).await;

	let ensure = request("pod_ensure");
	accepted(&server, &ensure).await;
	let pod_id = ensure["body"]["placement"]["pod_id"].as_str().unwrap();

	let own_thread = Uuid::new_v4();
	let foreign_thread = Uuid::new_v4();
	*cluster.foldscope.lock().unwrap() = Some(json!({
		"root": [["shared", true]],
		"duties": [["daily", true]],
		"threads": [[own_thread.to_string(), true], [foreign_thread.to_string(), true]],
	}));

	let decode_stdout = |receipt: &Value| {
		String::from_utf8(
			STANDARD
				.decode(receipt["stdout"].as_str().unwrap_or_default())
				.unwrap(),
		)
		.unwrap()
	};
	let submit_req = |op: &str, duty_thread: Option<Uuid>| {
		let mut cmd = request("command_submit");
		cmd["body"]["operation_id"] = json!(op);
		cmd["body"]["background"] = json!(false);
		cmd["body"]["cwd"] = json!("duties/daily");
		if let Some(thread_id) = duty_thread {
			cmd["body"]["duty_thread_id"] = json!(thread_id);
		} else {
			cmd["body"]
				.as_object_mut()
				.unwrap()
				.remove("duty_thread_id");
		}
		cmd
	};
	let result_req = |op: &str| {
		let mut req = request("command_result");
		req["body"]["operation_id"] = json!(op);
		req
	};

	// 1. Legacy pre-upgrade Duty command (no `duty_thread_id` on wire) preserves
	//    prior behavior: no warning for Thread dirs, and retries without the
	//    hint replay cleanly, while mutating the hint on retry is rejected.
	let legacy_op = Uuid::new_v4().to_string();
	let legacy_submit = submit_req(&legacy_op, None);
	assert_eq!(accepted(&server, &legacy_submit).await["status"], "running");
	let legacy_journal: Value = serde_json::from_slice(
		&fs::read(root.path().join(format!(
			"task-pods/{pod_id}/task-{pod_id}-1/execution-v2/{legacy_op}.json"
		)))
		.unwrap(),
	)
	.unwrap();
	assert!(legacy_journal.get("duty_thread_id").is_none());

	// Retry of the already-admitted legacy operation without `duty_thread_id` succeeds.
	let legacy_retry = accepted(&server, &legacy_submit).await;
	assert_eq!(legacy_retry["operation_id"], json!(legacy_op));
	assert_eq!(legacy_retry["status"], "running");

	// Mutating `duty_thread_id` on an already-admitted legacy operation fails as conflict.
	let legacy_mutated = submit_req(&legacy_op, Some(own_thread));
	let (conflict_status, _) = send(&server, &legacy_mutated).await;
	assert_eq!(conflict_status, 409);

	cluster
		.completed_ok_for
		.lock()
		.unwrap()
		.insert(legacy_op.clone());
	cluster.finish(&legacy_op);
	let legacy_done = accepted(&server, &result_req(&legacy_op)).await;
	assert_eq!(legacy_done["status"], "completed");
	let legacy_stdout = decode_stdout(&legacy_done);
	assert!(
		!legacy_stdout.contains("Fold Scope"),
		"legacy absent-hint Duty command must not warn on threads: {legacy_stdout}"
	);

	// 2. New Duty command carrying `duty_thread_id = own_thread`: Runner
	//    persists `duty_thread_id` in the journal, runs `foldscope` on
	//    settlement, and appends a notice ONLY for `foreign_thread` once.
	let duty_op = Uuid::new_v4().to_string();
	let duty_submit = submit_req(&duty_op, Some(own_thread));
	assert_eq!(accepted(&server, &duty_submit).await["status"], "running");
	let duty_journal: Value = serde_json::from_slice(
		&fs::read(root.path().join(format!(
			"task-pods/{pod_id}/task-{pod_id}-1/execution-v2/{duty_op}.json"
		)))
		.unwrap(),
	)
	.unwrap();
	assert_eq!(duty_journal["duty_thread_id"], json!(own_thread));

	cluster
		.completed_ok_for
		.lock()
		.unwrap()
		.insert(duty_op.clone());
	cluster.finish(&duty_op);
	let duty_done = accepted(&server, &result_req(&duty_op)).await;
	assert_eq!(duty_done["status"], "completed");
	let foreign_path = format!("/work/threads/{foreign_thread}/");
	let own_path = format!("/work/threads/{own_thread}/");
	let duty_stdout = decode_stdout(&duty_done);
	assert_eq!(
		duty_stdout.matches(&foreign_path).count(),
		1,
		"expected foreign thread path once in stdout: {duty_stdout}"
	);
	assert!(
		!duty_stdout.contains(&own_path),
		"own thread must stay in Fold Scope: {duty_stdout}"
	);
	assert!(
		!duty_stdout.contains("/work/duties/daily/") && !duty_stdout.contains("/work/shared/"),
		"own duty and shared dir must stay in Fold Scope: {duty_stdout}"
	);

	// 3. Replaying the same completed Duty command or reading its result again
	//    must NOT duplicate the notice.
	let replayed_submit = accepted(&server, &duty_submit).await;
	let replayed_result = accepted(&server, &result_req(&duty_op)).await;
	assert_eq!(decode_stdout(&replayed_submit), duty_stdout);
	assert_eq!(decode_stdout(&replayed_result), duty_stdout);

	// 4. A subsequent Duty command on the same Pod does not re-emit the already
	//    warned foreign Thread path.
	let duty_op_2 = Uuid::new_v4().to_string();
	let duty_submit_2 = submit_req(&duty_op_2, Some(own_thread));
	assert_eq!(accepted(&server, &duty_submit_2).await["status"], "running");
	cluster
		.completed_ok_for
		.lock()
		.unwrap()
		.insert(duty_op_2.clone());
	cluster.finish(&duty_op_2);
	let duty_done_2 = accepted(&server, &result_req(&duty_op_2)).await;
	let duty_stdout_2 = decode_stdout(&duty_done_2);
	assert!(
		!duty_stdout_2.contains(&foreign_path),
		"already-warned path must not repeat on subsequent command: {duty_stdout_2}"
	);
}

#[tokio::test]
async fn reused_admitted_helper_missing_stop_command_persists_incompatibility_and_keeps_replay_stop()
 {
	let root = tempfile::tempdir().unwrap();
	let cluster = Cluster::default();
	let server = Server::start(&cluster, root.path()).await;

	// Initial admission with a compatible helper and a live timed background command.
	let ensure = request("pod_ensure");
	let ensured = accepted(&server, &ensure).await;
	let name = ensured["pod"].as_str().unwrap().to_owned();
	let uid = cluster
		.pod(&name)
		.unwrap()
		.metadata
		.uid
		.clone()
		.expect("admitted Pod UID");
	let mut bg = request("command_submit");
	let bg_op = Uuid::new_v4().to_string();
	bg["body"]["operation_id"] = json!(bg_op);
	bg["body"]["background"] = json!(true);
	bg["body"]["timeout_seconds"] = json!(600);
	let accepted_bg = accepted(&server, &bg).await;
	assert_eq!(accepted_bg["status"], "running");

	let pod_id = ensure["body"]["placement"]["pod_id"].as_str().unwrap();
	let space_path = root.path().join(format!(
		"task-pods/{pod_id}/task-{pod_id}-1/execution-v2-spaces/{name}.json"
	));

	// Simulate an older Runner's admission receipt (compatible=true, no cached
	// admitted_helper) with the same image digest on an upgraded Runner whose
	// helper lacks `stop-command`.
	let strip_cached_helper = || {
		let mut saved: Value = serde_json::from_slice(&fs::read(&space_path).unwrap()).unwrap();
		saved.as_object_mut().unwrap().remove("admitted_helper");
		saved["compatible"] = json!(true);
		saved["admitted"] = json!(true);
		saved["admitted_pod_uid"] = json!(uid);
		fs::write(&space_path, saved.to_string()).unwrap();
	};
	strip_cached_helper();
	*cluster.helper_manifest.lock().unwrap() = Some(json!({
		"protocol_version": "2.1.0",
		"capabilities": [
			"bootstrap",
			"checkpoint",
			"files",
			"guest-exec",
			"mcp_session",
			"network-canary",
			"prepare",
			"probe",
			"stop",
			"supervise"
		]
	}));

	// 1. A transient manifest RPC outage must NOT mark the admitted UID incompatible.
	cluster.fail_helper_manifest.store(true, Ordering::SeqCst);
	let (status, outage) = send(&server, &ensure).await;
	assert_eq!(status, 503, "{outage}");
	let poll = server.call(OBSERVATIONS, None).await;
	assert_eq!(poll["snapshot"]["pods"][0]["base"]["compatible"], true);
	assert_eq!(poll["snapshot"]["pods"][0]["ready"], true);
	cluster.fail_helper_manifest.store(false, Ordering::SeqCst);

	// 2. If Kubernetes replaces the Pod while reading its manifest, refuse as
	//    stale without writing an incompatibility verdict onto the replacement.
	let replacement_uid = Uuid::new_v4().to_string();
	*cluster.replace_on_helper_manifest.lock().unwrap() = Some(replacement_uid.clone());
	let mut next_cmd = request("command_submit");
	next_cmd["body"]["operation_id"] = json!(Uuid::new_v4().to_string());
	refused(&server, &next_cmd, "stale_generation").await;
	let saved_after_race: Value = serde_json::from_slice(&fs::read(&space_path).unwrap()).unwrap();
	assert_eq!(saved_after_race["pod_uid"], json!(uid));
	assert_eq!(saved_after_race["compatible"], true);
	// Restore the original Pod UID in the fake cluster for the real mismatch check.
	let mut pod_obj = cluster.pod(&name).unwrap();
	pod_obj.metadata.uid = Some(uid.clone());
	cluster.evict(&name);
	let mut restored = cluster.create(&pod_obj).await.unwrap();
	// `create` assigns a new UID; match the space file's UID to the restored Pod.
	let active_uid = restored.metadata.uid.take().unwrap();
	let mut saved: Value = serde_json::from_slice(&fs::read(&space_path).unwrap()).unwrap();
	saved["pod_uid"] = json!(active_uid);
	saved["admitted_pod_uid"] = json!(active_uid);
	saved["guard"]["pod_uid"] = json!(active_uid);
	saved.as_object_mut().unwrap().remove("admitted_helper");
	fs::write(&space_path, saved.to_string()).unwrap();
	// Also update the accepted background record to match `active_uid`.
	let bg_record_path = root.path().join(format!(
		"task-pods/{pod_id}/task-{pod_id}-1/execution-v2/{bg_op}.json"
	));
	let mut bg_record: Value = serde_json::from_slice(&fs::read(&bg_record_path).unwrap()).unwrap();
	bg_record["pod_uid"] = json!(active_uid);
	fs::write(&bg_record_path, bg_record.to_string()).unwrap();

	// 3. Reusing the admitted Pod with a real old manifest (missing stop-command)
	//    must refuse reuse AND new commands, persist compatible=false for this
	//    exact UID without running guest probes, and publish incompatible in
	//    observations even with the same image digest and a live timed background.
	let probes_before = cluster
		.commands
		.lock()
		.unwrap()
		.iter()
		.filter(|cmd| cmd.iter().any(|arg| arg == "probe"))
		.count();
	refused(&server, &ensure, "runner_protocol_mismatch").await;
	refused(&server, &next_cmd, "runner_protocol_mismatch").await;
	let probes_after = cluster
		.commands
		.lock()
		.unwrap()
		.iter()
		.filter(|cmd| cmd.iter().any(|arg| arg == "probe"))
		.count();
	assert_eq!(
		probes_after, probes_before,
		"busy Pod must not be re-probed"
	);

	let poll = server.call(OBSERVATIONS, None).await;
	let observed = &poll["snapshot"]["pods"][0];
	assert_eq!(observed["uid"], json!(active_uid));
	assert_eq!(observed["ready"], false);
	assert_eq!(observed["base"]["compatible"], false);
	assert_eq!(observed["base"]["compatibility_status"], "incompatible");
	assert_eq!(observed["base"]["update_pending"], false);
	let live = observed["base"]["live_processes"].as_array().unwrap();
	assert!(
		live.iter().any(|p| p["background"] == true
			&& p["deadline"]
				.as_i64()
				.is_some_and(|d| d > poll["observed_at"].as_i64().unwrap())),
		"timed background process must remain visible on the incompatible observation: {live:?}"
	);

	// 4. Already-accepted command replay and stop still succeed after incompatibility.
	let replayed = accepted(&server, &bg).await;
	assert_eq!(replayed["operation_id"], json!(bg_op));
	assert_eq!(replayed["status"], "running");
	let mut stop_bg = request("command_result");
	stop_bg["path"] = json!(format!(
		"/v3/tasks/{}/background/stop",
		ensure["body"]["placement"]["task_id"].as_str().unwrap()
	));
	stop_bg["body"]["operation_id"] = json!(bg_op);
	let stopped = accepted(&server, &stop_bg).await;
	assert_eq!(stopped["status"], "stopped");

	// 5. Triggering the recheck through command submission first (from a cached
	//    incompatible manifest) also persists incompatibility and blocks reuse.
	let mut saved: Value = serde_json::from_slice(&fs::read(&space_path).unwrap()).unwrap();
	saved["compatible"] = json!(true);
	saved["admitted"] = json!(true);
	saved["admitted_pod_uid"] = json!(active_uid);
	fs::write(&space_path, saved.to_string()).unwrap();
	let mut third_cmd = request("command_submit");
	third_cmd["body"]["operation_id"] = json!(Uuid::new_v4().to_string());
	refused(&server, &third_cmd, "runner_protocol_mismatch").await;
	refused(&server, &ensure, "runner_protocol_mismatch").await;
	let poll_again = server.call(OBSERVATIONS, None).await;
	assert_eq!(
		poll_again["snapshot"]["pods"][0]["base"]["compatible"],
		false
	);
	assert_eq!(poll_again["snapshot"]["pods"][0]["ready"], false);
}

#[tokio::test]
async fn the_monitor_stops_neither_an_idle_nor_an_unknown_pod() {
	let cluster = Cluster::default();
	let elsewhere = tempfile::tempdir().unwrap();
	let other = Server::start(&cluster, elsewhere.path()).await;
	accepted(&other, &request("warm_pod_ensure")).await;
	other.shutdown().await;

	// Long idle and unready, and a Pod seen without a journal long ago.
	let root = tempfile::tempdir().unwrap();
	let server = Server::start(&cluster, root.path()).await;
	let ensure = request("pod_ensure");
	let name = accepted(&server, &ensure).await["pod"]
		.as_str()
		.unwrap()
		.to_owned();
	let pod = ensure["body"]["placement"]["pod_id"].as_str().unwrap();
	let folder = root.path().join("task-pods");
	let record = folder.join(format!(
		"{pod}/task-{pod}-1/execution-v2-spaces/{name}.json"
	));
	let mut state: Value = serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
	assert_eq!(state["admitted"], true);
	state["last_command_at"] = json!(1.0);
	fs::write(&record, state.to_string()).unwrap();
	cluster.starting(&name);
	let unready = json!({"uid":cluster.pod(&name).unwrap().metadata.uid,"at":1});
	let journal = folder.join(format!("{pod}/task-{pod}-1"));
	fs::write(journal.join("unready.json"), unready.to_string()).unwrap();
	let running = async || -> serde_json::Map<String, Value> {
		let pods = cluster.list("aidash.run/task-layer").await.unwrap();
		pods.into_iter()
			.map(|p| {
				let first_seen = json!({"uid":p.metadata.uid,"since":1});
				(p.metadata.name.unwrap(), first_seen)
			})
			.collect()
	};
	let before = running().await;
	assert_eq!(before.len(), 2);
	fs::write(
		folder.join("orphan-observations.json"),
		Value::from(before.clone()).to_string(),
	)
	.unwrap();

	server.monitor();
	// The monitor samples a Pod only after it decided not to stop it.
	timeout(Duration::from_secs(5), async {
		while !cluster
			.guard_requests
			.lock()
			.unwrap()
			.iter()
			.any(|r| r["action"] == "v2_usage" && r["pod_name"] == name)
		{
			tokio::time::sleep(Duration::from_millis(20)).await;
		}
	})
	.await
	.expect("the monitor did not reach the idle Pod");
	assert_eq!(running().await, before);
}

#[tokio::test]
async fn capacity_routes_describe_live_pods_and_lease_routes_are_gone() {
	let root = tempfile::tempdir().unwrap();
	let cluster = Cluster::default();
	let server = Server::start(&cluster, root.path()).await;
	let ensure = request("pod_ensure");
	let name = accepted(&server, &ensure).await["pod"]
		.as_str()
		.unwrap()
		.to_owned();
	let allocations = server.call("/v2/allocations", None).await;
	assert_eq!(allocations.as_array().unwrap().len(), 1, "{allocations}");
	assert_eq!(
		allocations[0]["scratch_space_id"],
		ensure["body"]["scratch_space_id"]
	);
	assert_eq!(
		allocations[0]["pod_uid"],
		json!(cluster.pod(&name).unwrap().metadata.uid)
	);
	let metrics = server.call("/v2/capacity-metrics", None).await;
	assert_eq!(metrics["orphans_deleted"], 0);
	assert_eq!(metrics["unavailable"], json!({}));

	*cluster.fail_read.lock().unwrap() = Some("pods");
	for path in ["/v2/allocations", "/v2/capacity-metrics"] {
		let (status, refusal) = server.exchange(path, None).await;
		assert_eq!(status, 503, "{path}: {refusal}");
	}
	*cluster.fail_read.lock().unwrap() = None;

	for path in ["/v3/task-pods/leases", "/v3/task-pods/leases/confirm"] {
		for body in [None, Some(&json!({"boot":Uuid::new_v4(),"pods":[]}))] {
			assert_eq!(server.exchange(path, body).await.0, 404, "{path}");
		}
	}
}
