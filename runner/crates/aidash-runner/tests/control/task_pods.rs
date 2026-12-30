//! The Runner keeps no Task Pod state of its own (ADR 0217): Kubernetes holds
//! the placement, and the server decides which Pod starts and stops.
use super::*;
use aidash_runner::kube_transport::KubeTransport;
use base64::{Engine, engine::general_purpose::STANDARD};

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
/// The next Pod of the Task, starting on a fresh Pod-owned ephemeral volume
/// (restoring from the newest saved Checkpoint Tree under ADR 0278).
pub fn successor(_cluster: &Cluster, _claim: &str) -> Value {
	let mut case = request("pod_ensure_next_generation");
	case["body"]["claim_uid"] = Value::Null;
	case["body"]["restore"] = json!("stint");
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
	assert_eq!(claim, format!("{old_name}-scratch"));
	let second = successor(&cluster, claim);
	let uid = cluster.pod(old_name).unwrap().metadata.uid;
	let labels = cluster.claim(claim).unwrap().metadata.labels;
	let keys: Vec<_> = labels.as_ref().unwrap().keys().collect();
	assert_eq!(keys, ["aidash.run/scratch-space", "aidash.run/task-layer"]);

	refused_as_stale(&server, &second).await;
	assert_eq!(cluster.pod(old_name).unwrap().metadata.uid, uid);

	accepted(&server, &request("pod_stop")).await;
	// Deleting the Pod deletes its CSI Generic Ephemeral Volume (ADR 0278).
	assert!(cluster.claim(claim).is_none());
	let new = accepted(&server, &second).await;
	let new_name = new["pod"].as_str().unwrap();
	let new_claim = new["claim"].as_str().unwrap();
	assert_eq!(new_claim, format!("{new_name}-scratch"));
	assert_eq!(cluster.claim(new_claim).unwrap().metadata.labels, labels);

	refused_as_stale(&server, &first).await;
	assert!(cluster.pod(old_name).is_none());
	assert!(cluster.pod(new_name).is_some());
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

/// Once a Task took over a Warm Pod, a late retire from the pool is refused
/// as stale even after the Task Pod is evicted.
#[tokio::test]
async fn a_late_retire_is_stale_after_a_task_claims_a_warm_pod() {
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
	assert!(cluster.claim_names().is_empty());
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
	let second_claim = second["claim"].as_str().unwrap();
	cluster.crash(second["pod"].as_str().unwrap());
	server.shutdown().await;

	let server = Server::start(&cluster, fresh.path()).await;
	let mut release = request("layer_release");
	release["body"]["claim_uid"] = json!(cluster.claim(second_claim).unwrap().metadata.uid);
	for late in [request("pod_ensure"), request("layer_quiesce"), release] {
		refused_as_stale(&server, &late).await;
	}
	assert!(cluster.claim(second_claim).is_some());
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
async fn lost_pod_preserves_old_uid_guard_proof_across_replacement_outage_and_restart() {
	let root = tempfile::tempdir().unwrap();
	let cluster = Cluster::default();
	let server = Server::start(&cluster, root.path()).await;

	// 1. Admit an old Pod UID and accept two live background commands on it.
	let ensure = request("pod_ensure");
	let ensured = accepted(&server, &ensure).await;
	let name = ensured["pod"].as_str().unwrap().to_owned();
	let old_pod = cluster.pod(&name).unwrap();
	let old_uid = old_pod.metadata.uid.clone().expect("old Pod UID");

	let submit_bg = |op: &str| {
		let mut cmd = request("command_submit");
		cmd["body"]["operation_id"] = json!(op);
		cmd["body"]["background"] = json!(true);
		cmd["body"]["timeout_seconds"] = json!(600);
		cmd
	};
	let op_old_1 = Uuid::new_v4().to_string();
	let op_old_2 = Uuid::new_v4().to_string();
	let bg1 = submit_bg(&op_old_1);
	let bg2 = submit_bg(&op_old_2);
	let run_id = bg1["body"]["run_id"].as_str().unwrap().to_owned();
	let task_id = ensure["body"]["placement"]["task_id"]
		.as_str()
		.unwrap()
		.to_owned();
	let space_id = ensure["body"]["scratch_space_id"]
		.as_str()
		.unwrap()
		.to_owned();
	let pod_id = ensure["body"]["placement"]["pod_id"].as_str().unwrap();
	let space_path = root.path().join(format!(
		"task-pods/{pod_id}/task-{pod_id}-1/execution-v2-spaces/{name}.json"
	));
	let op_old_1_path = root.path().join(format!(
		"task-pods/{pod_id}/task-{pod_id}-1/execution-v2/{op_old_1}.json"
	));
	assert_eq!(accepted(&server, &bg1).await["status"], "running");
	assert_eq!(accepted(&server, &bg2).await["status"], "running");

	let bg_ended_req = |op: &str| {
		let mut req = request("command_result");
		req["path"] = json!(format!("/v3/tasks/{task_id}/background/ended"));
		req["body"] = json!({
			"placement": ensure["body"]["placement"],
			"lease_expires_at": req["body"]["lease_expires_at"],
			"operation_id": op,
			"scratch_space_id": space_id,
			"run_id": run_id,
			"pod_uid": null,
		});
		req
	};
	let cmd_result_req = |op: &str| {
		let mut req = request("command_result");
		req["body"]["operation_id"] = json!(op);
		req
	};

	// 2. Lose the API Pod and create a same-name replacement Pod with a new UID.
	cluster.evict(&name);
	let replacement = cluster.create(&old_pod).await.unwrap();
	let new_uid = replacement.metadata.uid.clone().expect("replacement UID");
	assert_ne!(new_uid, old_uid);

	// Stale old-UID ensure is refused without deleting the replacement Pod.
	refused_as_stale(&server, &ensure).await;
	assert_eq!(
		cluster.pod(&name).unwrap().metadata.uid.as_deref(),
		Some(new_uid.as_str())
	);
	let old_record_before: Value =
		serde_json::from_slice(&fs::read(&op_old_1_path).unwrap()).unwrap();
	assert_eq!(old_record_before["pod_uid"], json!(old_uid));

	// 3. While the old node guard is unavailable, neither command_result,
	//    background_ended, nor lifecycle pod_stop (which observes `new_uid` in
	//    Kubernetes and passes it to `stop_pod`) may settle old commands.
	//    Stopping through the actual lifecycle deletes the replacement Pod and
	//    switches space state to `new_uid`, yet MUST preserve `old_uid`'s
	//    guard binding on disk and fail with `pod_unavailable` when the guard
	//    cannot be reached.
	cluster.lose_guard.store(true, Ordering::SeqCst);
	assert_eq!(
		accepted(&server, &bg_ended_req(&op_old_1)).await["ended"],
		false
	);
	assert_eq!(
		accepted(&server, &cmd_result_req(&op_old_1)).await["status"],
		"running"
	);
	let (status, outage) = send(&server, &request("pod_stop")).await;
	assert_eq!(status, 503, "{outage}");
	assert_eq!(outage["code"], "pod_unavailable", "{outage}");
	assert!(cluster.pod(&name).is_none());
	let saved_space: Value = serde_json::from_slice(&fs::read(&space_path).unwrap()).unwrap();
	assert_eq!(saved_space["pod_uid"], json!(new_uid));
	assert_eq!(
		accepted(&server, &bg_ended_req(&op_old_1)).await["ended"],
		false
	);
	assert_eq!(
		accepted(&server, &cmd_result_req(&op_old_1)).await["status"],
		"running"
	);

	// 4. Restart the Runner over the same journal while the guard is still down:
	//    old commands still cannot settle without guard proof.
	server.shutdown().await;
	let server = Server::start(&cluster, root.path()).await;
	assert_eq!(
		accepted(&server, &bg_ended_req(&op_old_1)).await["ended"],
		false
	);
	let (status, outage) = send(&server, &request("pod_stop")).await;
	assert_eq!(status, 503, "{outage}");
	assert_eq!(outage["code"], "pod_unavailable", "{outage}");

	// 5. Restore the node guard and query `background_ended` for `op_old_1`:
	//    `look()` must ask the exact recorded old guard (`pod_uid == old_uid`),
	//    persist the per-UID termination proof durably, and settle `op_old_1`.
	cluster.guard_requests.lock().unwrap().clear();
	cluster.lose_guard.store(false, Ordering::SeqCst);
	assert_eq!(
		accepted(&server, &bg_ended_req(&op_old_1)).await["ended"],
		true
	);
	let terminated_uids: Vec<String> = cluster
		.guard_requests
		.lock()
		.unwrap()
		.iter()
		.filter(|req| req["action"] == "terminate")
		.filter_map(|req| req["pod_uid"].as_str().map(str::to_owned))
		.collect();
	assert_eq!(terminated_uids, vec![old_uid.clone()]);
	assert_ne!(
		accepted(&server, &cmd_result_req(&op_old_1)).await["status"],
		"running"
	);

	// 6. Restart again with the guard unavailable: the durable per-UID proof
	//    for `old_uid` survives restart and settles `op_old_2`, while a command
	//    attributed to `new_uid` (which has no proof of its own) is NEVER
	//    settled by `old_uid`'s proof.
	cluster.lose_guard.store(true, Ordering::SeqCst);
	server.shutdown().await;
	let server = Server::start(&cluster, root.path()).await;
	assert_eq!(
		accepted(&server, &bg_ended_req(&op_old_2)).await["ended"],
		true
	);

	let op_new = Uuid::new_v4().to_string();
	let op_new_path = root.path().join(format!(
		"task-pods/{pod_id}/task-{pod_id}-1/execution-v2/{op_new}.json"
	));
	let mut new_record: Value = serde_json::from_slice(&fs::read(&op_old_1_path).unwrap()).unwrap();
	new_record["operation_id"] = json!(op_new);
	new_record["pod_uid"] = json!(new_uid);
	new_record["status"] = json!("running");
	new_record.as_object_mut().unwrap().remove("terminal_at");
	fs::write(&op_new_path, new_record.to_string()).unwrap();

	assert_eq!(
		accepted(&server, &bg_ended_req(&op_new)).await["ended"],
		false
	);
	refused(&server, &request("pod_stop"), "termination_unconfirmed").await;
	assert_eq!(
		accepted(&server, &cmd_result_req(&op_new)).await["status"],
		"running"
	);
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

	cluster.complete(&legacy_op, 0);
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

	cluster.complete(&duty_op, 0);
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
	cluster.complete(&duty_op_2, 0);
	let duty_done_2 = accepted(&server, &result_req(&duty_op_2)).await;
	let duty_stdout_2 = decode_stdout(&duty_done_2);
	assert!(
		!duty_stdout_2.contains(&foreign_path),
		"already-warned path must not repeat on subsequent command: {duty_stdout_2}"
	);

	// 5. A final command can write outside the scope before exiting nonzero.
	// Use its real exit code and layer listing for the signed Pod response.
	let other = Uuid::new_v4();
	let op = Uuid::new_v4().to_string();
	let mut submit = submit_req(&op, Some(own_thread));
	let code = format!(
		"set -e; cd ../..; mkdir -p threads/{other} threads/{own_thread} shared; \
		 echo data > threads/{other}/file; echo data > threads/{own_thread}/file; \
		 echo data > shared/file; echo ok; exit 1"
	);
	submit["body"]["code"] = json!(code);
	assert_eq!(accepted(&server, &submit).await["status"], "running");
	let work = root.path().join("work");
	fs::create_dir_all(work.join("duties/daily")).unwrap();
	let output = std::process::Command::new("sh")
		.current_dir(work.join("duties/daily"))
		.args(["-c", &code])
		.output()
		.unwrap();
	assert_eq!(output.stdout, b"ok\n");
	assert_eq!(output.status.code(), Some(1));
	let names = |dir: &str| {
		fs::read_dir(work.join(dir))
			.unwrap()
			.map(|entry| {
				let entry = entry.unwrap();
				(
					entry.file_name().into_string().unwrap(),
					entry.file_type().unwrap().is_dir(),
				)
			})
			.collect::<Vec<_>>()
	};
	*cluster.foldscope.lock().unwrap() = Some(json!({
		"root": names(""), "threads": names("threads"), "duties": names("duties")
	}));
	cluster.complete(&op, output.status.code().unwrap());
	let done = accepted(&server, &result_req(&op)).await;
	assert_eq!(done["status"], "completed");
	assert_eq!(done["exit_code"], 1);
	let stdout = decode_stdout(&done);
	assert_eq!(
		stdout.matches("Not in the Fold Scope").count(),
		1,
		"{stdout}"
	);
	assert_eq!(
		stdout.matches(&format!("/work/threads/{other}/")).count(),
		1,
		"{stdout}"
	);
	assert!(
		!stdout.contains(&own_path) && !stdout.contains("/work/shared/"),
		"{stdout}"
	);
	assert_eq!(
		decode_stdout(&accepted(&server, &result_req(&op)).await),
		stdout
	);
}

#[tokio::test]
async fn reused_admitted_helper_missing_stop_command_persists_incompatibility_and_keeps_replay_stop()
 {
	let incompatible_manifest = || {
		json!({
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
		})
	};

	// Fixture A (independent): outage, real manifest incompatibility, replay/stop,
	// and cached-manifest recheck on the original admitted Pod UID without ever
	// replacing the Pod or rewriting any persisted UID/operation record.
	let root = tempfile::tempdir().unwrap();
	let cluster = Cluster::default();
	let server = Server::start(&cluster, root.path()).await;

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
	let mut saved: Value = serde_json::from_slice(&fs::read(&space_path).unwrap()).unwrap();
	saved.as_object_mut().unwrap().remove("admitted_helper");
	saved["compatible"] = json!(true);
	saved["admitted"] = json!(true);
	saved["admitted_pod_uid"] = json!(uid);
	fs::write(&space_path, saved.to_string()).unwrap();
	*cluster.helper_manifest.lock().unwrap() = Some(incompatible_manifest());

	// 1. A transient manifest RPC outage must NOT mark the admitted UID incompatible.
	cluster.fail_helper_manifest.store(true, Ordering::SeqCst);
	let (status, outage) = send(&server, &ensure).await;
	assert_eq!(status, 503, "{outage}");
	let poll = server.call(OBSERVATIONS, None).await;
	assert_eq!(poll["snapshot"]["pods"][0]["base"]["compatible"], true);
	assert_eq!(poll["snapshot"]["pods"][0]["ready"], true);
	cluster.fail_helper_manifest.store(false, Ordering::SeqCst);

	// 2. Reusing the admitted Pod with a real old manifest (missing stop-command)
	//    must refuse reuse AND new commands, persist compatible=false for this
	//    exact UID without running guest probes, and publish incompatible in
	//    observations even with the same image digest and a live timed background.
	let mut next_cmd = request("command_submit");
	next_cmd["body"]["operation_id"] = json!(Uuid::new_v4().to_string());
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
	assert_eq!(observed["uid"], json!(uid));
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

	// 3. Already-accepted command replay and stop still succeed after incompatibility.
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

	// 4. Triggering the recheck through command submission first (from a cached
	//    incompatible manifest) also persists incompatibility and blocks reuse.
	let mut saved: Value = serde_json::from_slice(&fs::read(&space_path).unwrap()).unwrap();
	saved["compatible"] = json!(true);
	saved["admitted"] = json!(true);
	saved["admitted_pod_uid"] = json!(uid);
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
	server.shutdown().await;

	// Fixture B (independent replacement race + physical-stop fence):
	// If Kubernetes replaces the Pod while reading its manifest, retain the old
	// UID and old operation record unchanged, refuse without applying the new
	// manifest to the old UID, and verify that the old execution stays fenced
	// across replacement stop and Runner restart until its own guard proves stop.
	let race_root = tempfile::tempdir().unwrap();
	let race_cluster = Cluster::default();
	let race_server = Server::start(&race_cluster, race_root.path()).await;
	let race_ensured = accepted(&race_server, &ensure).await;
	let race_name = race_ensured["pod"].as_str().unwrap().to_owned();
	let race_old_uid = race_cluster
		.pod(&race_name)
		.unwrap()
		.metadata
		.uid
		.clone()
		.expect("race old UID");
	let race_bg_op = Uuid::new_v4().to_string();
	let mut race_bg = request("command_submit");
	race_bg["body"]["operation_id"] = json!(race_bg_op);
	race_bg["body"]["background"] = json!(true);
	race_bg["body"]["timeout_seconds"] = json!(600);
	assert_eq!(accepted(&race_server, &race_bg).await["status"], "running");
	let race_space_path = race_root.path().join(format!(
		"task-pods/{pod_id}/task-{pod_id}-1/execution-v2-spaces/{race_name}.json"
	));
	let race_bg_path = race_root.path().join(format!(
		"task-pods/{pod_id}/task-{pod_id}-1/execution-v2/{race_bg_op}.json"
	));
	let mut race_saved: Value =
		serde_json::from_slice(&fs::read(&race_space_path).unwrap()).unwrap();
	race_saved
		.as_object_mut()
		.unwrap()
		.remove("admitted_helper");
	fs::write(&race_space_path, race_saved.to_string()).unwrap();

	let replacement_uid = Uuid::new_v4().to_string();
	*race_cluster.helper_manifest.lock().unwrap() = Some(incompatible_manifest());
	*race_cluster.replace_on_helper_manifest.lock().unwrap() = Some(replacement_uid.clone());
	let mut race_next_cmd = request("command_submit");
	race_next_cmd["body"]["operation_id"] = json!(Uuid::new_v4().to_string());
	refused(&race_server, &race_next_cmd, "stale_generation").await;

	// Neither the old space record nor the accepted operation record is rewritten.
	let saved_after_race: Value =
		serde_json::from_slice(&fs::read(&race_space_path).unwrap()).unwrap();
	assert_eq!(saved_after_race["pod_uid"], json!(race_old_uid));
	assert_eq!(saved_after_race["compatible"], true);
	assert!(saved_after_race.get("admitted_helper").is_none());
	let bg_after_race: Value = serde_json::from_slice(&fs::read(&race_bg_path).unwrap()).unwrap();
	assert_eq!(bg_after_race["pod_uid"], json!(race_old_uid));
	assert_eq!(bg_after_race["status"], "running");

	// Stale ensure must not delete the replacement Pod.
	refused_as_stale(&race_server, &ensure).await;
	assert_eq!(
		race_cluster
			.pod(&race_name)
			.unwrap()
			.metadata
			.uid
			.as_deref(),
		Some(replacement_uid.as_str())
	);

	// Lifecycle stop observes the replacement Pod UID, deletes it, and keeps
	// `race_bg_op` fenced across restart until `race_old_uid`'s own guard
	// proves physical termination.
	race_cluster.lose_guard.store(true, Ordering::SeqCst);
	let (status, outage) = send(&race_server, &request("pod_stop")).await;
	assert_eq!(status, 503, "{outage}");
	assert_eq!(outage["code"], "pod_unavailable", "{outage}");
	assert!(race_cluster.pod(&race_name).is_none());

	race_server.shutdown().await;
	let race_server = Server::start(&race_cluster, race_root.path()).await;
	let mut race_bg_ended = request("command_result");
	race_bg_ended["path"] = json!(format!(
		"/v3/tasks/{}/background/ended",
		ensure["body"]["placement"]["task_id"].as_str().unwrap()
	));
	race_bg_ended["body"] = json!({
		"placement": ensure["body"]["placement"],
		"lease_expires_at": race_bg_ended["body"]["lease_expires_at"],
		"operation_id": race_bg_op,
		"scratch_space_id": ensure["body"]["scratch_space_id"],
		"run_id": race_bg["body"]["run_id"],
		"pod_uid": null,
	});
	assert_eq!(accepted(&race_server, &race_bg_ended).await["ended"], false);

	race_cluster.guard_requests.lock().unwrap().clear();
	race_cluster.lose_guard.store(false, Ordering::SeqCst);
	assert_eq!(accepted(&race_server, &race_bg_ended).await["ended"], true);
	let race_terminated_uids: Vec<String> = race_cluster
		.guard_requests
		.lock()
		.unwrap()
		.iter()
		.filter(|req| req["action"] == "terminate")
		.filter_map(|req| req["pod_uid"].as_str().map(str::to_owned))
		.collect();
	assert_eq!(race_terminated_uids, vec![race_old_uid]);

	// Once the prior generation's stop is confirmed and the Runner starts with
	// the node guard available again, a successor Pod with the incompatible
	// helper manifest is evaluated strictly for its own UID.
	accepted(&race_server, &request("pod_stop")).await;
	race_server.shutdown().await;
	let race_server = Server::start(&race_cluster, race_root.path()).await;
	let race_claim = race_ensured["claim"].as_str().unwrap();
	let next_gen = accepted(&race_server, &successor(&race_cluster, race_claim)).await;
	let next_name = next_gen["pod"].as_str().unwrap();
	let next_uid = race_cluster
		.pod(next_name)
		.unwrap()
		.metadata
		.uid
		.clone()
		.expect("successor UID");
	let next_poll = race_server.call(OBSERVATIONS, None).await;
	let next_obs = &next_poll["snapshot"]["pods"][0];
	assert_eq!(next_obs["uid"], json!(next_uid));
	assert_eq!(next_obs["base"]["compatible"], false);
	assert_eq!(next_obs["ready"], false);
}

#[tokio::test]
async fn init_to_execution_guard_transition_uses_execution_identity_across_loss_and_restart() {
	let root = tempfile::tempdir().unwrap();
	let cluster = Cluster::default();
	// Exercise the real init-wait (`helpers`, cid="b"*64) -> Running (`execution`,
	// cid="a"*64) admission path with strict NodeGuard identity checking.
	cluster.init_phase.store(true, Ordering::SeqCst);
	cluster.strict_guard_identity.store(true, Ordering::SeqCst);
	let server = Server::start(&cluster, root.path()).await;

	let ensure = request("pod_ensure");
	let ensured = accepted(&server, &ensure).await;
	let name = ensured["pod"].as_str().unwrap().to_owned();
	let old_pod = cluster.pod(&name).unwrap();
	let old_uid = old_pod.metadata.uid.clone().expect("old Pod UID");

	// Confirm both `helpers` (init) and `execution` (running) v2_limits were recorded
	// with distinct container IDs for this exact Pod UID.
	let limits_containers: Vec<(String, String)> = cluster
		.guard_requests
		.lock()
		.unwrap()
		.iter()
		.filter(|r| r["action"] == "v2_limits" && r["pod_uid"] == old_uid)
		.map(|r| {
			(
				r["container_name"].as_str().unwrap().to_owned(),
				r["container_id"].as_str().unwrap().to_owned(),
			)
		})
		.collect();
	assert_eq!(
		limits_containers,
		vec![
			("helpers".to_owned(), "b".repeat(64)),
			("execution".to_owned(), "a".repeat(64)),
		]
	);

	let op_old = Uuid::new_v4().to_string();
	let mut bg = request("command_submit");
	bg["body"]["operation_id"] = json!(op_old);
	bg["body"]["background"] = json!(true);
	bg["body"]["timeout_seconds"] = json!(600);
	assert_eq!(accepted(&server, &bg).await["status"], "running");

	// Lose API Pod and create a same-name replacement Pod with a new UID.
	cluster.init_phase.store(false, Ordering::SeqCst);
	cluster.evict(&name);
	let replacement = cluster.create(&old_pod).await.unwrap();
	assert_ne!(replacement.metadata.uid.as_deref(), Some(old_uid.as_str()));

	// Lifecycle stop during guard outage deletes the replacement while preserving
	// the execution-phase binding across Runner restart.
	cluster.lose_guard.store(true, Ordering::SeqCst);
	let (status, outage) = send(&server, &request("pod_stop")).await;
	assert_eq!(status, 503, "{outage}");
	assert_eq!(outage["code"], "pod_unavailable", "{outage}");
	server.shutdown().await;

	// Restore the node guard before restart and confirm exact execution-container
	// identity (`container_name == "execution"`, `container_id == "a"*64`) is sent
	// to NodeGuard (either during startup recovery or on query) and settles `op_old`.
	cluster.guard_requests.lock().unwrap().clear();
	cluster.lose_guard.store(false, Ordering::SeqCst);
	let server = Server::start(&cluster, root.path()).await;
	let mut bg_ended = request("command_result");
	bg_ended["path"] = json!(format!(
		"/v3/tasks/{}/background/ended",
		ensure["body"]["placement"]["task_id"].as_str().unwrap()
	));
	bg_ended["body"] = json!({
		"placement": ensure["body"]["placement"],
		"lease_expires_at": bg_ended["body"]["lease_expires_at"],
		"operation_id": op_old,
		"scratch_space_id": ensure["body"]["scratch_space_id"],
		"run_id": bg["body"]["run_id"],
		"pod_uid": null,
	});
	assert_eq!(accepted(&server, &bg_ended).await["ended"], true);

	let term_reqs: Vec<Value> = cluster
		.guard_requests
		.lock()
		.unwrap()
		.iter()
		.filter(|r| r["action"] == "terminate" && r["pod_uid"] == old_uid)
		.cloned()
		.collect();
	assert_eq!(term_reqs.len(), 1);
	assert_eq!(term_reqs[0]["pod_uid"], json!(old_uid));
	assert_eq!(term_reqs[0]["container_name"], json!("execution"));
	assert_eq!(term_reqs[0]["container_id"], json!("a".repeat(64)));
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
	// A sample of 500 MiB grows the reservation to 768 MiB on the same Pod.
	let patch = timeout(Duration::from_secs(5), async {
		loop {
			if let Some((_, patch)) = cluster
				.resizes
				.lock()
				.unwrap()
				.iter()
				.find(|(pod, _)| pod == &name)
			{
				return patch.clone();
			}
			tokio::time::sleep(Duration::from_millis(20)).await;
		}
	})
	.await
	.expect("the monitor did not resize the Pod");
	assert_eq!(patch["metadata"]["uid"], unready["uid"]);
	assert!(patch["metadata"]["resourceVersion"].is_string());
	assert_eq!(
		patch["spec"],
		json!({"resources":{"requests":{"cpu":"250m","memory":(768 << 20).to_string()}}})
	);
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

/// A spare without a storage slot must not consume another Task's lease.
#[tokio::test]
async fn an_unschedulable_spare_yields_to_a_task() {
	let root = tempfile::tempdir().unwrap();
	let cluster = Cluster::default();
	let server = Server::start(&cluster, root.path()).await;
	let task = request("pod_ensure");
	let original = accepted(&server, &task).await;
	cluster.unschedulable.store(true, Ordering::SeqCst);
	let warm = request("warm_pod_ensure");
	let (status, refusal) = tokio::time::timeout(Duration::from_secs(5), send(&server, &warm))
		.await
		.expect("a scheduling refusal must release the execution lock");
	assert_eq!(status, 503, "{refusal}");
	assert_eq!(refusal["code"], "pod_unavailable");
	let again = accepted(&server, &task).await;
	assert_eq!(again["pod"], original["pod"]);
	assert_eq!(cluster.claim_names().len(), 2);
	accepted(&server, &request("warm_pod_retire")).await;
	assert_eq!(cluster.claim_names().len(), 1);
}

#[tokio::test]
async fn locked_space_transfer_only_streams_on_demand_before_claim_task() {
	use sha2::{Digest, Sha256};
	let blob = vec![7u8; (2 << 20) + 5];
	let digest = hex::encode(Sha256::digest(&blob));
	let manifest = serde_json::to_vec(&json!({"input":digest})).unwrap();
	let version = hex::encode(Sha256::digest(&manifest));
	for (decision, accepted, send) in [
		("hit\n", true, false),
		("send\n", true, true),
		("unknown\n", false, false),
		("sen", false, false),
		("", false, false),
	] {
		let root = tempfile::tempdir().unwrap();
		let cluster = Cluster::default();
		*cluster.cache_decision.lock().unwrap() = decision.into();
		let server = Server::start(&cluster, root.path()).await;
		let mut case = request("pod_ensure");
		let placement = &mut case["body"]["placement"];
		let dir = root
			.path()
			.join("task-pods/base-transfer")
			.join(placement["scratch_space_id"].as_str().unwrap());
		fs::create_dir_all(&dir).unwrap();
		fs::write(dir.join(&version), &manifest).unwrap();
		fs::write(dir.join(&digest), &blob).unwrap();
		placement["base_manifest"] = json!(version);
		placement["manifest_bytes"] = json!(manifest.len());
		let (status, answer) = timeout(Duration::from_secs(10), self::send(&server, &case))
			.await
			.expect("blocked cache stream");
		assert_eq!(status == 200, accepted, "{decision}: {answer}");
		assert_eq!(
			cluster
				.commands
				.lock()
				.unwrap()
				.iter()
				.any(|cmd| cmd.iter().any(|s| s == "claim-task")),
			accepted,
			"{decision}"
		);
		let body = cluster
			.cache_body
			.lock()
			.unwrap()
			.take()
			.expect("cache exchange");
		if send {
			assert_eq!(&body[..8], &(blob.len() as u64).to_be_bytes());
			assert_eq!(&body[8..], blob.as_slice());
		} else {
			assert!(body.is_empty(), "{decision}");
		}
		server.shutdown().await;
	}
}

/// The server trusts a finished transfer until it reads exactly this refusal.
/// Then it sends the missing files again and repeats the ensure (#2794).
#[tokio::test]
async fn a_pod_whose_staged_files_are_gone_starts_once_they_are_back() {
	use sha2::{Digest, Sha256};
	let expected = refusal_case("pod_ensure_space_base_missing");
	let blob = b"saved".to_vec();
	let digest = hex::encode(Sha256::digest(&blob));
	let manifest = serde_json::to_vec(&json!({"input":digest})).unwrap();
	let version = hex::encode(Sha256::digest(&manifest));
	let root = tempfile::tempdir().unwrap();
	let cluster = Cluster::default();
	*cluster.cache_decision.lock().unwrap() = "send\n".into();
	let server = Server::start(&cluster, root.path()).await;
	let mut case = request("pod_ensure");
	assert_eq!(case["path"], expected["path"]);
	let placement = &mut case["body"]["placement"];
	placement["base_manifest"] = json!(version);
	placement["manifest_bytes"] = json!(manifest.len());
	let folder = root
		.path()
		.join("task-pods/base-transfer")
		.join(placement["scratch_space_id"].as_str().unwrap());
	// Nothing is there at first, as after the folder expired. Then a file still is not.
	for (name, bytes) in [(&version, &manifest), (&digest, &blob)] {
		let (status, reply) = send(&server, &case).await;
		assert_eq!(
			(json!(status), &reply),
			(expected["status"].clone(), &expected["body"]),
			"without {name}"
		);
		fs::create_dir_all(&folder).unwrap();
		fs::write(folder.join(name), bytes).unwrap();
	}
	accepted(&server, &case).await;
	server.shutdown().await;
}

#[tokio::test]
async fn a_running_command_shows_what_it_printed_so_far() {
	let root = tempfile::tempdir().unwrap();
	let cluster = Cluster::default();
	let server = Server::start(&cluster, root.path()).await;
	accepted(&server, &request("pod_ensure")).await;
	let submit = request("command_submit");
	accepted(&server, &submit).await;
	let mut result = request("command_result");
	let operation = submit["body"]["operation_id"].as_str().unwrap().to_owned();
	result["body"]["operation_id"] = json!(operation);
	let show = |bytes: usize| {
		let text: Vec<u8> = (0..bytes).map(|n| b'a' + (n % 26) as u8).collect();
		let mut printed = cluster.printed.lock().unwrap();
		printed.insert(operation.clone(), text.clone());
		json!(STANDARD.encode(text))
	};
	let reads = || {
		let commands = cluster.commands.lock().unwrap();
		commands
			.iter()
			.filter(|c| c.get(1).is_some_and(|op| op == "output"))
			.map(|c| c[4].clone())
			.collect::<Vec<_>>()
	};

	// More than the helper returns at once arrives whole.
	let first = show(300_000);
	let seen = accepted(&server, &result).await;
	assert_eq!(seen["status"], "running");
	assert_eq!(seen["stdout"], first);
	assert_eq!(reads(), ["0", "262144"]);
	// Later reads go on from there.
	let second = show(300_010);
	assert_eq!(accepted(&server, &result).await["stdout"], second);
	assert_eq!(reads(), ["0", "262144", "300000"]);
	// A new Runner reads it from the start again.
	server.shutdown().await;
	let server = Server::start(&cluster, root.path()).await;
	assert_eq!(accepted(&server, &result).await["stdout"], second);
	// An unreadable output is unknown, not empty.
	cluster.printed.lock().unwrap().clear();
	let unread = accepted(&server, &result).await;
	assert_eq!(unread["status"], "running");
	assert_eq!(unread["stdout"], Value::Null);
}

#[tokio::test]
async fn a_command_that_ran_out_of_memory_fails_and_says_so() {
	for exhausted in [true, false] {
		let root = tempfile::tempdir().unwrap();
		let cluster = Cluster::default();
		let server = Server::start(&cluster, root.path()).await;
		let pod = accepted(&server, &request("pod_ensure")).await;
		let submit = request("command_submit");
		accepted(&server, &submit).await;
		let mut result = request("command_result");
		result["body"]["operation_id"] = submit["body"]["operation_id"].clone();
		let operation = submit["body"]["operation_id"].as_str().unwrap();
		cluster
			.printed
			.lock()
			.unwrap()
			.insert(operation.into(), b"so far".to_vec());
		accepted(&server, &result).await;

		let name = pod["pod"].as_str().unwrap();
		if exhausted {
			cluster.exhaust_memory(name);
		} else {
			cluster.crash(name);
		}
		// The server asks for the end of a Pod it saw ending.
		accepted(&server, &request("pod_stop")).await;
		let ended = accepted(&server, &result).await;

		assert_eq!(ended["stdout"], STANDARD.encode("so far"));
		assert_eq!(ended["truncated"], true);
		if exhausted {
			assert_eq!(ended["status"], "failed");
			assert_eq!(ended["exit_code"], 137);
			assert_eq!(ended["stop_reason"], "pod_oom");
			assert_eq!(ended["error_code"], "memory_limit_exceeded");
			let message = ended["message"].as_str().unwrap();
			assert!(message.contains("last saved checkpoint"), "{message}");
		} else {
			assert_eq!(ended["status"], "interrupted");
			assert_eq!(ended["stop_reason"], "pod_lost");
		}
	}
}
