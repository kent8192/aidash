use super::*;
use crate::kube_transport::{KubeTransport, Output, Watch};
use std::{
	collections::BTreeMap,
	sync::{Arc, Mutex},
};

const IMAGE: &str =
	"registry/app-pod@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

/// A cluster that changes a Pod only when a test says so.
#[derive(Default)]
struct Cluster {
	pods: Mutex<BTreeMap<String, Pod>>,
	execs: Mutex<Vec<(Vec<String>, Vec<u8>)>>,
	answer: Mutex<Vec<u8>>,
	refuse_quota: Mutex<bool>,
}

fn api_error(code: u16, message: &str) -> anyhow::Error {
	kube::Error::Api(Box::new(kube::core::Status {
		code,
		message: message.into(),
		..Default::default()
	}))
	.into()
}

#[async_trait::async_trait]
impl KubeTransport for Cluster {
	async fn create(&self, pod: &Pod) -> anyhow::Result<Pod> {
		if *self.refuse_quota.lock().unwrap() {
			return Err(api_error(403, "exceeded quota: sandboxes"));
		}
		let mut pods = self.pods.lock().unwrap();
		let mut pod = pod.clone();
		pod.metadata.uid = Some(format!("uid-{}", pods.len()));
		pods.insert(pod.metadata.name.clone().unwrap(), pod.clone());
		Ok(pod)
	}
	async fn get(&self, name: &str) -> anyhow::Result<Option<Pod>> {
		Ok(self.pods.lock().unwrap().get(name).cloned())
	}
	async fn list(&self, labels: &str) -> anyhow::Result<Vec<Pod>> {
		let (key, value) = labels.split_once('=').unwrap();
		Ok(self
			.pods
			.lock()
			.unwrap()
			.values()
			.filter(|pod| {
				pod.metadata
					.labels
					.as_ref()
					.unwrap()
					.get(key)
					.map(String::as_str)
					== Some(value)
			})
			.cloned()
			.collect())
	}
	async fn delete(&self, name: &str, uid: &str, _: Duration) -> anyhow::Result<()> {
		let mut pods = self.pods.lock().unwrap();
		assert_eq!(pods[name].metadata.uid.as_deref(), Some(uid));
		pods.remove(name);
		Ok(())
	}
	async fn patch(&self, name: &str, patch: V) -> anyhow::Result<Pod> {
		let mut pods = self.pods.lock().unwrap();
		let pod = pods.get_mut(name).unwrap();
		for (key, value) in patch["metadata"]["annotations"].as_object().unwrap() {
			let annotations = pod.metadata.annotations.as_mut().unwrap();
			annotations.insert(key.clone(), value.as_str().unwrap().into());
		}
		Ok(pod.clone())
	}
	async fn resize(&self, _: &str, _: V) -> anyhow::Result<Pod> {
		unreachable!()
	}
	fn watch(&self, _: &str) -> Watch {
		unreachable!()
	}
	async fn exec(&self, request: Exec) -> Execution {
		self.execs
			.lock()
			.unwrap()
			.push((request.command, request.input));
		Execution {
			stdout: Output {
				data: self.answer.lock().unwrap().clone(),
				truncated: false,
			},
			stderr: Output::default(),
			outcome: Outcome::Remote(Box::new(
				serde_json::from_value(json!({"status": "Success"})).unwrap(),
			)),
		}
	}
}

impl Cluster {
	/// Report a status for the Pod of `key`.
	fn report(&self, key: &AppPodKey, status: V) {
		let mut pods = self.pods.lock().unwrap();
		let pod = pods.get_mut(&pod_name(key).unwrap()).unwrap();
		pod.status = Some(serde_json::from_value(status).unwrap());
	}
	fn used(&self, key: &AppPodKey, ago: i64, keep: bool) {
		let mut pods = self.pods.lock().unwrap();
		let pod = pods.get_mut(&pod_name(key).unwrap()).unwrap();
		let annotations = pod.metadata.annotations.as_mut().unwrap();
		annotations.insert(USED_AT.into(), (now() - ago).to_string());
		annotations.insert(ALWAYS_ON.into(), keep.to_string());
	}
	fn holds(&self, key: &AppPodKey) -> bool {
		self.pods
			.lock()
			.unwrap()
			.contains_key(&pod_name(key).unwrap())
	}
}

fn runner() -> (Arc<Cluster>, Controller) {
	let cluster = Arc::new(Cluster::default());
	let config = json!({"runtime_class": "runsc", "app_pods": {"image": IMAGE},
		"proxy_endpoint": "http://10.0.0.1:8950", "tenant_proxy_endpoints": {"acme": "http://10.0.0.2:8950"}});
	let controller = Controller::new(cluster.clone(), "/nonexistent".into(), config);
	controller.admit_for_test();
	(cluster, controller)
}
fn package(app: &str) -> (Bytes, AppPodKey) {
	let bytes = Bytes::from(format!("archive of {app}"));
	let key = AppPodKey {
		tenant: "acme".into(),
		app: app.into(),
		version: "1.0.0".into(),
		package: hex::encode(Sha256::digest(&bytes)),
	};
	(bytes, key)
}
fn wanted(key: &AppPodKey) -> EnsureAppPod {
	EnsureAppPod {
		key: key.clone(),
		always_on: false,
	}
}
fn running() -> V {
	json!({"phase": "Running", "podIP": "10.1.0.9", "conditions": [{"type": "Ready", "status": "True"}]})
}
fn waiting_for_room() -> V {
	json!({"phase": "Pending", "conditions": [
		{"type": "PodScheduled", "status": "False", "reason": "Unschedulable"}]})
}
/// Let the Pods whose end was asked for go.
async fn settle() {
	for _ in 0..20 {
		tokio::task::yield_now().await;
	}
}

#[tokio::test]
async fn a_pod_is_created_once_gets_its_package_and_serves() {
	let (cluster, runner) = runner();
	let (bytes, key) = package("aidash.reports");
	for _ in 0..2 {
		let state = runner.ensure_app_pod(wanted(&key)).await.unwrap();
		assert_eq!(state, AppPodState::Starting);
	}
	let name = pod_name(&key).unwrap();
	{
		let pods = cluster.pods.lock().unwrap();
		assert_eq!(pods.len(), 1);
		let spec = serde_json::to_value(pods[&name].spec.as_ref().unwrap()).unwrap();
		assert_eq!(spec["runtimeClassName"], "runsc");
		assert_eq!(spec["automountServiceAccountToken"], false);
		assert_eq!(
			spec["containers"][0]["env"][1]["value"],
			"http://10.0.0.2:8950"
		);
		assert_eq!(spec["containers"][0]["volumeMounts"][0]["readOnly"], true);
		assert_eq!(
			spec["containers"][0]["securityContext"]["readOnlyRootFilesystem"],
			true
		);
	}
	cluster.report(&key, json!({"phase": "Pending", "initContainerStatuses": [
		{"name": "package", "image": IMAGE, "imageID": IMAGE, "ready": false, "restartCount": 0, "state": {"running": {}}}]}));
	assert_eq!(
		runner.ensure_app_pod(wanted(&key)).await.unwrap(),
		AppPodState::NeedsPackage { pod: name.clone() }
	);
	let refused = runner
		.receive_app_package(&name, Bytes::from_static(b"other"))
		.await
		.unwrap_err();
	assert_eq!(refused.code(), &Code::InputChanged);
	assert!(cluster.execs.lock().unwrap().is_empty());
	let sent = runner.receive_app_package(&name, bytes.clone()).await;
	assert!(sent.unwrap().received);
	{
		let execs = cluster.execs.lock().unwrap();
		assert_eq!(execs[0].0[3..], ["receive", "/app/pkg", &key.package]);
		assert_eq!(execs[0].1, bytes);
	}
	cluster.report(&key, running());
	// A repeated package changes nothing in a Pod that serves.
	let again = runner.receive_app_package(&name, bytes).await.unwrap();
	assert!(!again.received);
	assert_eq!(
		runner.ensure_app_pod(wanted(&key)).await.unwrap(),
		AppPodState::Ready {
			address: "10.1.0.9:8080".into()
		}
	);
}

#[tokio::test]
async fn tenants_versions_and_packages_never_share_a_pod() {
	let (_, key) = package("aidash.reports");
	let mut names = vec![pod_name(&key).unwrap()];
	for change in ["tenant", "app", "version", "package"] {
		let mut other = serde_json::to_value(&key).unwrap();
		other[change] = json!("b".repeat(64));
		names.push(pod_name(&serde_json::from_value(other).unwrap()).unwrap());
	}
	names.sort();
	names.dedup();
	assert_eq!(names.len(), 5);
	let mut path = key;
	path.package = "../../etc".into();
	assert!(pod_name(&path).is_err());
}

#[tokio::test]
async fn an_app_that_ends_at_once_is_reported() {
	let (cluster, runner) = runner();
	let (_, key) = package("acme.board");
	runner.ensure_app_pod(wanted(&key)).await.unwrap();
	cluster.report(
		&key,
		json!({"phase": "Running", "containerStatuses": [
		{"name": "app", "image": IMAGE, "imageID": IMAGE, "ready": false, "restartCount": 3,
			"state": {"waiting": {"reason": "CrashLoopBackOff"}}}]}),
	);
	let state = runner.ensure_app_pod(wanted(&key)).await.unwrap();
	assert!(matches!(state, AppPodState::Failed { .. }), "{state:?}");
}

/// The longest unused goes first, an app an admin keeps on goes last, and one in
/// use stays (#1658 d18). One Pod ends for each request for room.
#[tokio::test(start_paused = true)]
async fn room_is_taken_from_the_longest_unused_app() {
	let (cluster, runner) = runner();
	let keys = ["kept", "old", "older", "open", "new"].map(|app| package(app).1);
	let [kept, old, older, open, new] = &keys;
	for key in &keys {
		runner.ensure_app_pod(wanted(key)).await.unwrap();
		cluster.report(key, running());
	}
	cluster.used(kept, 9_000, true);
	cluster.used(old, 1_000, false);
	cluster.used(older, 2_000, false);
	cluster.used(open, 30, false);
	cluster.report(new, waiting_for_room());
	for (gone, next) in [(older, Some(old)), (old, Some(kept)), (kept, None)] {
		let state = runner.ensure_app_pod(wanted(new)).await.unwrap();
		assert_eq!(state, AppPodState::Starting);
		// Asking again at once does not end another one.
		runner.ensure_app_pod(wanted(new)).await.unwrap();
		settle().await;
		assert!(!cluster.holds(gone));
		assert!(next.is_none_or(|next| cluster.holds(next)));
		tokio::time::advance(ROOM_STEP).await;
	}
	assert_eq!(
		runner.ensure_app_pod(wanted(new)).await.unwrap(),
		AppPodState::NoRoom
	);
	assert!(cluster.holds(open));
}

#[tokio::test(start_paused = true)]
async fn a_quota_also_takes_room_from_an_unused_app() {
	let (cluster, runner) = runner();
	let (old, new) = (package("old").1, package("new").1);
	runner.ensure_app_pod(wanted(&old)).await.unwrap();
	cluster.report(&old, running());
	cluster.used(&old, 1_000, false);
	*cluster.refuse_quota.lock().unwrap() = true;
	assert_eq!(
		runner.ensure_app_pod(wanted(&new)).await.unwrap(),
		AppPodState::Starting
	);
	settle().await;
	assert!(!cluster.holds(&old));
}

#[tokio::test]
async fn a_withdrawn_version_ends_and_others_stay() {
	let (cluster, runner) = runner();
	let (_, first) = package("acme.board");
	let mut repacked = first.clone();
	repacked.package = "c".repeat(64);
	let mut second = first.clone();
	second.version = "2.0.0".into();
	for key in [&first, &repacked, &second] {
		runner.ensure_app_pod(wanted(key)).await.unwrap();
	}
	let mut stop = StopAppPods {
		tenant: "acme".into(),
		app: "acme.board".into(),
		version: "1.0.0".into(),
		package: Some(first.package.clone()),
	};
	runner.stop_app_pods(stop.clone()).await.unwrap();
	assert!(!cluster.holds(&first) && cluster.holds(&repacked));
	stop.package = None;
	let stopped = runner.stop_app_pods(stop).await.unwrap();
	assert_eq!(stopped.ending, 0);
	let left = runner.list_app_pods().await.unwrap();
	assert_eq!(left.len(), 1);
	assert_eq!(left[0].key, second);
}

#[tokio::test]
async fn a_bundled_tool_runs_in_the_ready_pod_as_the_viewer() {
	let (cluster, runner) = runner();
	let (_, key) = package("aidash.reports");
	let call = CallAppTool {
		key: key.clone(),
		tool: "report-clock".into(),
		input: json!({"node": "calm-river-abcd1234"}),
		token: aidash_runner_protocol::EgressCredential("viewer".into()),
		node: Some("calm-river-abcd1234".into()),
		dependencies: vec![aidash_runner_protocol::script::ScriptArtifact {
			ecosystem: "pypi".into(),
			name: "tiny".into(),
			version: "1.0.0".into(),
			filename: "tiny-1.0.0-py3-none-any.whl".into(),
			size: 4,
			digest: "0".repeat(64),
			data: "d2hs".into(),
		}],
		seconds: 30,
	};
	runner.ensure_app_pod(wanted(&key)).await.unwrap();
	assert!(runner.call_app_tool(call.clone()).await.is_err());
	cluster.report(&key, running());
	*cluster.answer.lock().unwrap() =
		serde_json::to_vec(&json!({"outcome": "succeeded", "output": [1]})).unwrap();
	let reply = runner.call_app_tool(call.clone()).await.unwrap();
	assert_eq!(reply, AppToolReply::Succeeded { output: json!([1]) });
	{
		let execs = cluster.execs.lock().unwrap();
		// The token goes in through stdin, never through the process arguments.
		assert!(!execs[0].0.iter().any(|part| part.contains("viewer")));
		let sent: V = serde_json::from_slice(&execs[0].1).unwrap();
		assert_eq!(sent["token"], "viewer");
		assert_eq!(sent["dependencies"][0]["name"], "tiny");
	}
	let mut long = call;
	long.seconds = TOOL_SECONDS + 1;
	assert!(runner.call_app_tool(long).await.is_err());
}
