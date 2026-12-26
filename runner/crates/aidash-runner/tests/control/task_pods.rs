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
/// The next Pod of the Task, starting on a fresh Pod-owned ephemeral volume
/// (restoring from the newest saved Checkpoint Tree under ADR 0268).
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
	// Deleting the Pod deletes its CSI Generic Ephemeral Volume (ADR 0268).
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
