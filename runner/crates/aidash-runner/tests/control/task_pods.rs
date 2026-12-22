//! The Runner keeps no Task Pod state of its own (ADR 0217): Kubernetes holds
//! the placement, and the server decides which Pod starts and stops.
use super::*;
use aidash_runner::kube_transport::KubeTransport;

const OBSERVATIONS: &str = "/v3/task-pods/observations";

async fn send(server: &Server, case: &Value) -> (u16, Value) {
	server
		.exchange(case["path"].as_str().unwrap(), Some(&case["body"]))
		.await
}
async fn accepted(server: &Server, case: &Value) -> Value {
	let (status, answer) = send(server, case).await;
	assert_eq!(status, 200, "{}: {answer}", case["path"]);
	answer
}
async fn refused_as_stale(server: &Server, case: &Value) {
	let (status, refusal) = send(server, case).await;
	assert_eq!(status, 409, "{}: {refusal}", case["path"]);
	assert_eq!(refusal["code"], "stale_generation");
}
fn label<'a>(labels: &'a Option<std::collections::BTreeMap<String, String>>, key: &str) -> &'a str {
	&labels.as_ref().unwrap()[key]
}

#[tokio::test]
async fn a_successor_waits_until_the_server_stops_the_incumbent() {
	let root = tempfile::tempdir().unwrap();
	let cluster = Cluster::default();
	let server = Server::start(&cluster, root.path()).await;
	let (first, second) = (request("pod_ensure"), request("pod_ensure_next_generation"));
	let old = accepted(&server, &first).await;
	let (old_name, claim) = (old["pod"].as_str().unwrap(), old["claim"].as_str().unwrap());
	let uid = cluster.pod(old_name).unwrap().metadata.uid;

	refused_as_stale(&server, &second).await;
	assert_eq!(cluster.pod(old_name).unwrap().metadata.uid, uid);

	accepted(&server, &request("pod_stop")).await;
	let new = accepted(&server, &second).await;
	let volume = cluster.claim(claim).unwrap();
	assert_eq!(
		label(&volume.metadata.labels, "aidash.run/pod-generation"),
		"2"
	);

	refused_as_stale(&server, &first).await;
	assert!(cluster.pod(old_name).is_none());
	assert!(cluster.pod(new["pod"].as_str().unwrap()).is_some());
}

#[tokio::test]
async fn a_runner_that_lost_its_journal_reads_the_fences_from_kubernetes() {
	let cluster = Cluster::default();
	let (lost, fresh) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
	let server = Server::start(&cluster, lost.path()).await;
	accepted(&server, &request("pod_ensure")).await;
	accepted(&server, &request("pod_stop")).await;
	let second = request("pod_ensure_next_generation");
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

	// Long idle, and a Pod seen without a journal long ago.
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

/// The Layer calls run without a Pod, so only the claim's labels tell them
/// whose volume it is.
#[tokio::test]
async fn a_layer_is_copied_pruned_and_deleted_after_its_pod_stopped() {
	let root = tempfile::tempdir().unwrap();
	let cluster = Cluster::default();
	let server = Server::start(&cluster, root.path()).await;
	let ensured = accepted(&server, &request("pod_ensure")).await;
	let claim = ensured["claim"].as_str().unwrap();
	accepted(&server, &request("pod_stop")).await;
	assert!(cluster.claim(claim).is_some());

	let mut checkpoint = request("layer_checkpoint_stint");
	let copy = accepted(&server, &checkpoint).await;
	assert_eq!(copy["bytes"], cluster::archive().len());
	assert_eq!(accepted(&server, &checkpoint).await, copy);
	checkpoint["body"]["inspect_only"] = json!(true);
	let seen = accepted(&server, &checkpoint).await;
	assert_eq!(seen["claim"], "original");
	assert_eq!(seen["verified"], true);

	// Another generation of the Pod did not mount the volume last.
	for chunk in ["layer_prune_chunk", "layer_prune_chunk_complete"] {
		assert_eq!(accepted(&server, &request(chunk)).await, true);
	}
	let prune = request("layer_prune");
	let mut later = prune.clone();
	later["body"]["placement"]["pod_generation"] = json!(2);
	let (status, refusal) = send(&server, &later).await;
	assert_eq!(status, 409, "{refusal}");
	assert_eq!(refusal["code"], "unconfirmed_layer_volume");
	assert_eq!(accepted(&server, &prune).await, true);

	accepted(&server, &request("pod_delete")).await;
	assert!(cluster.claim(claim).is_none());
	let mut release = request("layer_release");
	release["body"]["stint_id"] = checkpoint["body"]["stint_id"].clone();
	assert_eq!(accepted(&server, &release).await, json!({"released":true}));
	accepted(&server, &request("pod_ensure_next_generation")).await;
}
