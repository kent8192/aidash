//! Exercise the public listener and the production controller with only Kubernetes replaced.
#[path = "control/kube.rs"]
mod cluster;
#[path = "control/external.rs"]
mod external;
use aidash_runner::{Auth, Controller, serve};
use aidash_runner_protocol::{CommandResult, control::Refusal, task::LeaseReport};
use cluster::Cluster;
use serde_json::{Value, json};
use std::{
	fs,
	net::SocketAddr,
	path::Path,
	sync::{Arc, Mutex, atomic::Ordering},
	time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
	io::{AsyncReadExt, AsyncWriteExt},
	net::{TcpListener, TcpStream},
	time::timeout,
};
use uuid::Uuid;

#[derive(Default, Clone)]
struct Logs(Arc<Mutex<Vec<u8>>>);
impl std::io::Write for Logs {
	fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
		self.0.lock().unwrap().extend_from_slice(b);
		Ok(b.len())
	}
	fn flush(&mut self) -> std::io::Result<()> {
		Ok(())
	}
}
fn requests() -> Vec<Value> {
	let mut cases: Vec<Value> =
		serde_json::from_str(include_str!("../../../fixtures/server-requests.json")).unwrap();
	// The Python generator freezes time at 1800000000.
	let lease = SystemTime::now()
		.duration_since(UNIX_EPOCH)
		.unwrap()
		.as_secs()
		+ 30;
	for case in &mut cases {
		if let Some(v) = case["body"].get_mut("lease_expires_at") {
			*v = json!(lease);
		}
	}
	cases
}
fn responses() -> Vec<Value> {
	serde_json::from_str(include_str!("../../../fixtures/runner-responses.json")).unwrap()
}
fn wire(case: &Value) -> Value {
	serde_json::from_str(case["wire"].as_str().unwrap()).unwrap()
}

struct Server(SocketAddr, tokio::task::JoinHandle<anyhow::Result<()>>);
impl Drop for Server {
	fn drop(&mut self) {
		self.1.abort();
	}
}
impl Server {
	async fn start(cluster: &Cluster, root: &Path) -> Self {
		let image = requests()[0]["body"]["image"].clone();
		let cfg = json!({"runtime_class":"runsc","image":"runner","maximum_seconds":60,"node_guard":{"namespace":"guard","selector":"app=node-guard"},
        "cpu":2,"host_tasks":512,"processes":128,"memory_bytes":2147483648_u64,"working_bytes":4096,"temporary_bytes":4096,
        "namespace":"sandbox","preview_port":8080,"handover_port":8080,"proxy_endpoint":"http://192.0.2.20:3128","pod_image":image,"helper_image":image,
        "storage_class":"csi","proxy_namespace":"app","proxy_selector":{"app":"proxy"},"preview_namespace":"app","preview_selector":{"app":"preview"},"resolved_image_source":"imageVolume",
        "external_agent_jobs":{"image":image,"storage_class":"csi","proxy_ip":"192.0.2.20","proxy_port":3128}});
		let controller = Arc::new(Controller::new(Arc::new(cluster.clone()), root.into(), cfg));
		controller.initialize().await.unwrap();
		let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
		let addr = listener.local_addr().unwrap();
		Self(
			addr,
			tokio::spawn(serve(listener, Auth::Loopback, controller)),
		)
	}
	async fn exchange(&self, path: &str, body: Option<&Value>) -> (u16, Value) {
		let method = if body.is_some() { "POST" } else { "GET" };
		let data = body.map(Value::to_string).unwrap_or_default();
		let mut conn = TcpStream::connect(self.0).await.unwrap();
		let request = format!(
			"{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{data}",
			data.len()
		);
		conn.write_all(request.as_bytes()).await.unwrap();
		let mut raw = String::new();
		timeout(Duration::from_secs(10), conn.read_to_string(&mut raw))
			.await
			.unwrap_or_else(|_| panic!("timeout on {path}"))
			.unwrap();
		let (head, body) = raw.split_once("\r\n\r\n").unwrap();
		let status = head.split_whitespace().nth(1).unwrap().parse().unwrap();
		(
			status,
			serde_json::from_str(body).unwrap_or_else(|_| json!(body)),
		)
	}
	async fn call(&self, path: &str, body: Option<&Value>) -> Value {
		let (status, value) = self.exchange(path, body).await;
		assert_eq!(status, 200, "{path}: {value}");
		value
	}
}

fn assert_clean(root: &Path, secret: &str) {
	for file in fs::read_dir(root).unwrap() {
		let path = file.unwrap().path();
		if path.is_dir() {
			assert_clean(&path, secret)
		} else {
			assert!(
				!String::from_utf8_lossy(&fs::read(&path).unwrap()).contains(secret),
				"leak in {path:?}"
			)
		}
	}
}

#[tokio::test]
async fn server_requests_through_tcp() {
	let logs = Logs::default();
	let captured = logs.clone();
	let _subscriber = tracing::subscriber::set_default(
		tracing_subscriber::fmt()
			.with_writer(move || captured.clone())
			.finish(),
	);
	let root = tempfile::tempdir().unwrap();
	let cluster = Cluster::default();
	let server = Server::start(&cluster, root.path()).await;
	let cases = requests();
	let expected = responses();
	assert_eq!(cases.len(), 30);
	assert_eq!(expected.len(), 42);
	let submit = cases[1]["path"].as_str().unwrap().to_owned();
	let secret = "do-not-persist-this-rotated-credential";
	let mut python_session = Value::Null;
	for (i, case) in cases.iter().enumerate() {
		let path = case["path"].as_str().unwrap();
		let reference = &expected[if i == 0 { 5 } else { i + 6 }];
		assert_eq!(reference["path"], path);
		let mut want = wire(reference);
		// Reproduce the independent checkpoint observations in the frozen response corpus.
		let pod = wire(&expected[5]);
		let name = pod["pod"].as_str().unwrap();
		if path.ends_with("/layer/checkpoint") {
			cluster.pending(pod["claim"].as_str().unwrap());
		}
		if path.ends_with("/layer/manifest") {
			let b = &case["body"];
			let dir = root
				.path()
				.join("task-pods")
				.join(b["placement"]["pod_id"].as_str().unwrap())
				.join("checkpoints");
			fs::create_dir_all(&dir).unwrap();
			fs::write(
				dir.join(format!("{}.tar", b["stint_id"].as_str().unwrap())),
				cluster::archive(),
			)
			.unwrap();
		}
		if path.ends_with("/layer/prune") {
			cluster.evict(name);
		}
		let mut actual = server.call(path, Some(&case["body"])).await;
		if path.ends_with("/python/start") {
			Uuid::parse_str(actual["operation_id"].as_str().unwrap()).unwrap();
			assert!(
				actual["socket_path"]
					.as_str()
					.is_some_and(|s| s.starts_with('/'))
			);
			python_session = actual["operation_id"].clone();
			want["operation_id"] = python_session.clone();
			want["socket_path"] = actual["socket_path"].clone();
		}
		if path.ends_with("/python/stop") {
			// Python's fixture mocks out session creation and therefore stops no process.
			assert_ne!(python_session, Value::Null);
			want["stopped"] = json!([python_session]);
		}
		if path.ends_with("/browser/start") {
			assert!(actual["handover_token"].as_str().unwrap().len() >= 32);
			want["handover_token"] = actual["handover_token"].clone();
		}
		// Current responses can add observations absent from the Python fixtures.
		if let Some(fields) = want.as_object() {
			for (name, v) in fields {
				assert_eq!(actual.get(name), Some(v), "{path}: {name} in {actual}");
			}
		} else {
			assert_eq!(actual, want, "{path}");
		}
		if i == 3 {
			let mut rotated = case["body"].clone();
			rotated["proxy_credential"] = json!(secret);
			actual = server.call(&submit, Some(&rotated)).await;
			assert_eq!(actual["status"], "running");
			assert_eq!(actual["operation_id"], rotated["operation_id"]);
			assert_clean(root.path(), secret);
			let log = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
			assert!(log.contains("runner_request"));
			assert!(!log.contains(secret));
			rotated["code"] = json!("echo changed");
			let (status, conflict) = server.exchange(&submit, Some(&rotated)).await;
			assert_eq!(status, 409);
			assert_eq!(conflict["code"], "command_conflict");
			let commands = cluster.commands.lock().unwrap();
			assert_eq!(
				commands
					.iter()
					.filter(|c| c.iter().any(|s| s == "supervise"))
					.count(),
				1
			);
			drop(commands);
			assert!(
				!cluster
					.commands
					.lock()
					.unwrap()
					.iter()
					.flatten()
					.any(|s| s.contains(secret))
			);
		}
	}
}

#[tokio::test]
async fn health_and_allocation_ack() {
	let root = tempfile::tempdir().unwrap();
	let expected = responses();
	let page = wire(&expected[4]);
	let receipt = &page["receipts"][0];
	let id = receipt["allocation_id"].as_str().unwrap();
	fs::create_dir(root.path().join("allocations")).unwrap();
	for file in ["instance", "allocation-journal", "allocations/instance"] {
		fs::write(root.path().join(file), page["instance"].to_string()).unwrap();
	}
	fs::write(root.path().join(format!("allocations/{id}.json")),json!({"allocation_id":id,"runner_instance":page["instance"],"receipt":receipt,"released":true}).to_string()).unwrap();
	let server = Server::start(&Cluster::default(), root.path()).await;
	assert_eq!(server.call("/v1/health", None).await, wire(&expected[0]));
	for case in &expected[1..=2] {
		let h = server.call(case["path"].as_str().unwrap(), None).await;
		for (key, value) in wire(case).as_object().unwrap() {
			assert_eq!(h[key], *value);
		}
		assert_eq!(h["verified"], true);
		assert_eq!(h["protocol"], "aidash-runner/3");
		for key in ["runner", "helper", "sandbox", "acp", "node_guard"] {
			assert!(h[key]["protocol_version"].is_string());
			assert!(h[key]["capabilities"].is_array());
		}
	}
	let activity = server.call("/v1/activity", None).await;
	let mut idle = wire(&expected[3]);
	assert!(activity["last_work_completed"].is_number());
	idle["last_work_completed"] = activity["last_work_completed"].clone();
	assert_eq!(activity, idle);
	let path = "/v1/allocations/receipts";
	assert_eq!(server.call(path, None).await, page);
	let ack = json!({"instance":page["instance"],"digest":receipt["digest"]});
	let result = server
		.call(&format!("/v1/allocations/{id}/ack"), Some(&ack))
		.await;
	assert_eq!(result["acknowledged"], true);
	assert_eq!(server.call(path, None).await["receipts"], json!([]));
}

#[tokio::test]
async fn admission_failure_keeps_accepted_commands_visible() {
	let root = tempfile::tempdir().unwrap();
	let cluster = Cluster::default();
	let mut cases = requests();
	let credential = "sensitive-original-bearer";
	cases[1]["body"]["proxy_credential"] = json!(credential);
	{
		let server = Server::start(&cluster, root.path()).await;
		for case in &cases[..2] {
			server
				.call(case["path"].as_str().unwrap(), Some(&case["body"]))
				.await;
		}
		assert_eq!(server.call("/v1/activity", None).await["busy"], true);
		assert_clean(root.path(), credential);
		let pod = cases[1]["body"]["placement"]["pod_id"].as_str().unwrap();
		let op = cases[1]["body"]["operation_id"].as_str().unwrap();
		let record = root.path().join(format!(
			"task-pods/{pod}/task-{pod}-1/execution-v2/{op}.json"
		));
		let saved: Value = serde_json::from_slice(&fs::read(record).unwrap()).unwrap();
		assert_eq!(saved["operation_id"], op);
		assert_eq!(saved["status"], "running");
		assert!(saved.get("proxy_credential").is_none());
		let commands = cluster.commands.lock().unwrap();
		assert!(commands.iter().flatten().any(|v| v == "proxy-stdin"));
		assert!(!commands.iter().flatten().any(|v| v.contains(credential)));
	}
	// Recover from a snapshot as the old process may still have supervisor tasks.
	let recovered = tempfile::tempdir().unwrap();
	fn snapshot(src: &Path, dst: &Path) {
		for entry in fs::read_dir(src).unwrap() {
			let entry = entry.unwrap();
			let dest = dst.join(entry.file_name());
			if entry.file_type().unwrap().is_dir() {
				fs::create_dir(&dest).unwrap();
				snapshot(&entry.path(), &dest);
			} else if entry.file_name() != "owner.lock" {
				fs::copy(entry.path(), dest).unwrap();
			}
		}
	}
	snapshot(root.path(), recovered.path());
	cluster.fail_probe.store(true, Ordering::SeqCst);
	let server = Server::start(&cluster, recovered.path()).await;
	assert_eq!(server.call("/v3/health", None).await["verified"], false);
	let mut new = cases[1]["body"].clone();
	new["operation_id"] = json!(Uuid::new_v4());
	let (status, refusal) = server
		.exchange(cases[1]["path"].as_str().unwrap(), Some(&new))
		.await;
	assert_eq!(status, 409);
	assert_eq!(refusal["code"], "admission_unverified");
	let result = &cases[2];
	let path = result["path"].as_str().unwrap();
	let result = server.call(path, Some(&result["body"])).await;
	assert_eq!(result["operation_id"], cases[1]["body"]["operation_id"]);
	assert_eq!(result["status"], "running");
	server
		.call(&path.replace("/result", "/stop"), Some(&cases[2]["body"]))
		.await;
	assert_eq!(
		server.call(path, Some(&cases[2]["body"])).await["status"],
		"stopped"
	);
}

#[tokio::test]
async fn isolated_profiles_and_external_jobs() {
	let root = tempfile::tempdir().unwrap();
	let server = Server::start(&Cluster::default(), root.path()).await;
	let run = Uuid::new_v4();
	let sessions = "/v2/journal-eval/sessions";
	let session = server.call(sessions, Some(&json!({"run_id":run}))).await;
	let id = session["session_id"].as_str().unwrap();
	let query = json!({"run_id":run,"journal":[{"role":"user"}],"code":"print(len(journal()))"});
	let reply = server
		.call(&format!("{sessions}/{id}/query"), Some(&query))
		.await;
	assert_eq!(reply["writer_frozen"], true);
	assert_eq!(reply["termination_confirmed"], true);
	assert_eq!(reply["stdout"], "MQo=");
	let stopped = server
		.call(&format!("{sessions}/{id}/stop"), Some(&json!({})))
		.await;
	assert_eq!(stopped["status"], "stopped");
	let docs = "/v2/document-jobs";
	let job = Uuid::new_v4();
	let submission = json!({"job_id":job,"kind":"count","input":"YQ=="});
	let result = server.call(docs, Some(&submission)).await;
	assert_eq!(result["termination_confirmed"], true);
	assert_eq!(result["summary"]["units"], 1);
	assert_eq!(server.call(&format!("{docs}/{job}"), None).await, result);
	let ack = server
		.call(&format!("{docs}/{job}/ack"), Some(&json!({})))
		.await;
	assert_eq!(ack["acknowledged"], true);
	let render = json!({"job_id":Uuid::new_v4(),"kind":"render","input":"YQ==","page":1});
	let rendered = server.call(docs, Some(&render)).await;
	assert_eq!(rendered["summary"]["state"], "unsupported");
	let jobs = "/v3/external-agent-jobs";
	assert_eq!(server.call(jobs, None).await["verified"], true);
	let submission = &requests()[29]["body"];
	let accepted = server.call(jobs, Some(submission)).await;
	assert_eq!(accepted["status"], "accepted");
	let id = accepted["operation_id"].as_str().unwrap();
	let job = server.call(&format!("{jobs}/{id}"), None).await;
	assert_eq!(job["operation_id"], id);
}

#[tokio::test]
async fn incompatible_live_peer_refuses_new_work() {
	for peer in ["aidash-sandbox-tools", "aidash-node-guard"] {
		let root = tempfile::tempdir().unwrap();
		let mut cluster = Cluster::default();
		cluster.incompatible_peer = Some(peer);
		let server = Server::start(&cluster, root.path()).await;
		for version in ["v1", "v2", "v3"] {
			assert_eq!(
				server.call(&format!("/{version}/health"), None).await["verified"],
				false
			);
		}
		let status = server
			.exchange(
				"/v2/journal-eval/sessions",
				Some(&json!({"run_id":Uuid::new_v4()})),
			)
			.await
			.0;
		assert_eq!(status, 503);
		assert!(
			!cluster
				.commands
				.lock()
				.unwrap()
				.iter()
				.flatten()
				.any(|v| v.ends_with("probe.py"))
		);
	}
}

#[test]
fn lease_and_terminal_response_fixtures_preserve_wire_fields() {
	let cases = responses();
	let leases: LeaseReport = serde_json::from_value(wire(&cases[6])).unwrap();
	assert_eq!(serde_json::to_value(leases).unwrap(), wire(&cases[6]));
	for case in &cases[36..] {
		let original = wire(case);
		let encoded = match case["status"].as_u64().unwrap() {
			200 => json!(serde_json::from_value::<CommandResult>(original.clone()).unwrap()),
			409 => json!(serde_json::from_value::<Refusal>(original.clone()).unwrap()),
			status => panic!("unexpected command result status {status}"),
		};
		for (key, value) in original.as_object().unwrap() {
			assert_eq!(encoded.get(key), Some(value));
		}
	}
}
