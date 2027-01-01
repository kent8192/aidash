//! Exercise the public listener and the production controller with only Kubernetes replaced.
#[path = "control/acp.rs"]
mod acp;
#[path = "control/kube.rs"]
mod cluster;
#[path = "control/external.rs"]
mod external;
#[path = "control/races.rs"]
mod races;
#[path = "control/scratch.rs"]
mod scratch;
#[path = "control/scripts.rs"]
mod scripts;
#[path = "control/suspend.rs"]
mod suspend;
#[path = "control/task_layers.rs"]
mod task_layers;
#[path = "control/task_pods.rs"]
mod task_pods;
#[path = "control/thread_wipe.rs"]
mod thread_wipe;
use aidash_runner::{Auth, Controller, serve};
use aidash_runner_protocol::{CommandResult, control::Refusal};
use cluster::{Cluster, Hold};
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
	// The generator freezes time at 1800000000.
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
/// The case a scenario ID names. Fixtures grow, so a position is no identity.
fn scenario(cases: Vec<Value>, name: &str) -> Value {
	cases
		.into_iter()
		.find(|case| case["scenario"] == name)
		.unwrap_or_else(|| panic!("no fixture for {name}"))
}
fn request(name: &str) -> Value {
	scenario(requests(), name)
}
fn response(name: &str) -> Value {
	scenario(responses(), name)
}
/// The body of a refusal both the Runner and the server's client are tested with.
fn refusal(name: &str) -> Value {
	refusal_case(name)["body"].clone()
}
fn refusal_case(name: &str) -> Value {
	let cases: Vec<Value> =
		serde_json::from_str(include_str!("../../../fixtures/runner-refusals.json")).unwrap();
	scenario(cases, name)
}
fn wire(case: &Value) -> Value {
	serde_json::from_str(case["wire"].as_str().unwrap()).unwrap()
}
/// Journal the receipt the corpus acknowledges, under the instance it names.
fn journal_receipt(root: &Path) -> Value {
	let page = wire(&response("allocation_receipts"));
	let receipt = &page["receipts"][0];
	let id = receipt["allocation_id"].as_str().unwrap();
	fs::create_dir(root.join("allocations")).unwrap();
	for file in ["instance", "allocation-journal", "allocations/instance"] {
		fs::write(root.join(file), page["instance"].to_string()).unwrap();
	}
	let record = json!({"allocation_id":id,"runner_instance":page["instance"],"receipt":receipt,"released":true});
	fs::write(
		root.join(format!("allocations/{id}.json")),
		record.to_string(),
	)
	.unwrap();
	page
}

/// One HTTP response as it arrived.
struct Answer {
	status: u16,
	head: String,
	body: Vec<u8>,
	/// The body ended the way its framing announced.
	complete: bool,
}
impl Answer {
	fn read(raw: &[u8]) -> Self {
		let end = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
		let head = String::from_utf8(raw[..end].to_vec()).unwrap();
		let status = head.split_whitespace().nth(1).unwrap().parse().unwrap();
		let mut rest = &raw[end + 4..];
		let (mut body, mut complete) = (vec![], false);
		if head.contains("transfer-encoding: chunked") {
			while let Some(line) = rest.windows(2).position(|w| w == b"\r\n") {
				let size = std::str::from_utf8(&rest[..line]).unwrap();
				let size = usize::from_str_radix(size, 16).unwrap();
				rest = &rest[line + 2..];
				complete = size == 0;
				if complete || rest.len() < size + 2 {
					break;
				}
				body.extend_from_slice(&rest[..size]);
				rest = &rest[size + 2..];
			}
		} else {
			body = rest.to_vec();
			complete = head.contains(&format!("content-length: {}", body.len()));
		}
		Self {
			status,
			head,
			body,
			complete,
		}
	}
	fn json(&self) -> Value {
		serde_json::from_slice(&self.body)
			.unwrap_or_else(|_| json!(String::from_utf8_lossy(&self.body)))
	}
}

/// One Runner process. The controller, the listener and every task they spawn
/// run on a runtime of their own, so a stop leaves none of them behind.
struct Server {
	addr: SocketAddr,
	runtime: Option<tokio::runtime::Runtime>,
	controller: std::sync::Weak<Controller>,
}
impl Drop for Server {
	/// Does not wait, because a drop cannot block an async test. A test that
	/// restarts over the same root calls `shutdown` instead.
	fn drop(&mut self) {
		if let Some(runtime) = self.runtime.take() {
			runtime.shutdown_background();
		}
	}
}
impl Server {
	/// Stop the process and wait until its tasks are gone, which releases the
	/// journal's `owner.lock` for the next process.
	async fn shutdown(mut self) {
		let runtime = self.runtime.take().unwrap();
		let limit = Duration::from_secs(10);
		let started = std::time::Instant::now();
		tokio::task::spawn_blocking(move || runtime.shutdown_timeout(limit))
			.await
			.unwrap();
		assert!(started.elapsed() < limit, "Runner tasks kept running");
	}
	async fn start(cluster: &Cluster, root: &Path) -> Self {
		Self::start_with(cluster, root, json!({})).await
	}
	async fn start_with(cluster: &Cluster, root: &Path, overrides: Value) -> Self {
		Self::start_as(cluster, root, overrides, |controller| controller).await
	}
	async fn start_as(
		cluster: &Cluster,
		root: &Path,
		overrides: Value,
		adjust: impl FnOnce(Controller) -> Controller,
	) -> Self {
		let image = request("pod_ensure")["body"]["image"].clone();
		let mut cfg = json!({"runtime_class":"runsc","image":"runner","maximum_seconds":60,"node_guard":{"namespace":"guard","selector":"app=node-guard"},
        "cpu":2,"host_tasks":512,"processes":128,"memory_bytes":2147483648_u64,"working_bytes":4096,"temporary_bytes":4096,
        "namespace":"sandbox","preview_port":8080,"handover_port":8080,"proxy_endpoint":"http://192.0.2.20:3128","pod_image":image,"helper_image":image,
        "storage_class":"csi","proxy_namespace":"app","proxy_selector":{"app":"proxy"},"preview_namespace":"app","preview_selector":{"app":"preview"},"resolved_image_source":"imageVolume",
        "external_agent_jobs":{"image":image,"proxy_ip":"192.0.2.20","proxy_port":3128,"control_endpoint":"http://192.0.2.30:8080"}});
		if let Some(map) = overrides.as_object() {
			let target = cfg.as_object_mut().unwrap();
			for (k, v) in map {
				if v.is_null() {
					target.remove(k);
				} else {
					target.insert(k.clone(), v.clone());
				}
			}
		}
		// A test that captures logs sets its subscriber on its own thread only.
		let logs = tracing::dispatcher::get_default(Clone::clone);
		let runtime = tokio::runtime::Builder::new_multi_thread()
			.worker_threads(1)
			.enable_all()
			.on_thread_start(move || std::mem::forget(tracing::dispatcher::set_default(&logs)))
			.build()
			.unwrap();
		let controller = Controller::new(Arc::new(cluster.clone()), root.into(), cfg);
		let controller = Arc::new(adjust(controller));
		// Owned from here on, so that a failed start cannot drop the runtime in async code.
		let mut server = Self {
			addr: SocketAddr::from(([127, 0, 0, 1], 0)),
			runtime: Some(runtime),
			controller: Arc::downgrade(&controller),
		};
		let starting = server.runtime.as_ref().unwrap().spawn(async move {
			controller.initialize().await.unwrap();
			let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
			let addr = listener.local_addr().unwrap();
			tokio::spawn(serve(listener, Auth::Loopback, controller));
			addr
		});
		server.addr = starting.await.unwrap();
		server
	}
	/// Run the periodic monitor, as the process does beside its listener.
	fn monitor(&self) {
		let controller = self.controller.upgrade().unwrap();
		self.runtime
			.as_ref()
			.unwrap()
			.spawn(async move { controller.monitor().await });
	}
	/// Send a request and leave its response on the connection.
	async fn send(&self, path: &str, body: Option<&Value>) -> TcpStream {
		let method = if body.is_some() { "POST" } else { "GET" };
		let data = body.map(Value::to_string).unwrap_or_default();
		let mut conn = TcpStream::connect(self.addr).await.unwrap();
		let request = format!(
			"{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{data}",
			data.len()
		);
		conn.write_all(request.as_bytes()).await.unwrap();
		conn
	}
	async fn fetch(&self, path: &str, body: Option<&Value>) -> Answer {
		let mut conn = self.send(path, body).await;
		let mut raw = vec![];
		// A reset ends the response like a close; `complete` tells them apart.
		let _ = timeout(Duration::from_secs(10), conn.read_to_end(&mut raw))
			.await
			.unwrap_or_else(|_| panic!("timeout on {path}"));
		Answer::read(&raw)
	}
	async fn exchange(&self, path: &str, body: Option<&Value>) -> (u16, Value) {
		let answer = self.fetch(path, body).await;
		assert!(answer.complete, "{path}: {}", answer.head);
		(answer.status, answer.json())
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
	journal_receipt(root.path());
	let cluster = Cluster::default();
	// The recorded script still runs, so its answer comes only when the hold ends.
	let brief = json!({"script_answer_seconds": 1});
	let server = Server::start_with(&cluster, root.path(), brief).await;
	// The corpus names one Pod-owned ephemeral claim UID (`...0015`) for both
	// generation 1 and generation 2 in the fixture choreography.
	let claim = wire(&response("pod_ensure"))["claim"].clone();
	let claim = claim.as_str().unwrap();
	let next_claim = wire(&response("pod_ensure_next_generation"))["claim"].clone();
	let next_claim = next_claim.as_str().unwrap();
	let release = &request("layer_release")["body"];
	cluster.put_claim(
		serde_json::from_value(json!({
			"metadata": {"name": claim, "uid": release["claim_uid"], "resourceVersion": "1", "labels": {
				"aidash.run/task-layer": release["placement"]["layer_id"],
				"aidash.run/scratch-space": release["scratch_space_id"],
			}},
			"spec": {"resources": {"requests": {"storage": "10Gi"}}},
			"status": {"phase": "Pending", "capacity": {"storage": "1Gi"}},
		}))
		.unwrap(),
	);
	use base64::{Engine, engine::general_purpose::STANDARD};
	// The corpus holds the archive of an empty Layer.
	let empty = response("layer_checkpoint_final")["stream"].clone();
	*cluster.layer.lock().unwrap() = Some(STANDARD.decode(empty.as_str().unwrap()).unwrap());
	let mut mounted = None;
	let submit = request("command_submit")["path"]
		.as_str()
		.unwrap()
		.to_owned();
	let secret = "do-not-persist-this-rotated-credential";
	let mut python_session = Value::Null;
	let mut journal_session = String::new();
	for case in requests() {
		let scenario = case["scenario"].as_str().unwrap();
		let mut path = case["path"].as_str().unwrap();
		let reference = response(scenario);
		assert_eq!(reference["path"], path);
		// The Runner chooses the session that a query names.
		let query = format!("/v2/journal-eval/sessions/{journal_session}/query");
		if scenario == "journal_query" {
			path = &query;
		}
		match scenario {
			// The script takes a slot of the command and the cell, which have ended.
			"script_run" => {
				let result = request("command_result");
				let path = result["path"].as_str().unwrap();
				for operation in ["command_submit", "python_cell"] {
					let id = &request(operation)["body"]["operation_id"];
					cluster.finish(id.as_str().unwrap());
					let mut poll = result["body"].clone();
					poll["operation_id"] = id.clone();
					let ended = server.call(path, Some(&poll)).await;
					assert_eq!(ended["status"], "stopped", "{operation}");
				}
			}
			"script_test" => {
				let frame = scripts::frame(1).into();
				*cluster.example.lock().unwrap() = cluster::Example::Exit(0, frame);
			}
			"layer_prune" => cluster.bind(claim),
			"pod_stop" => mounted = cluster.claim(claim),
			// Simulate a claim still awaiting CSI finalizer cleanup after pod_stop
			// so the corpus exercises explicit layer_release confirmation.
			"layer_release" => {
				assert!(cluster.claim(claim).is_none());
				let mut lingering = mounted.clone().unwrap();
				lingering.metadata.owner_references = None;
				cluster.put_claim(lingering);
			}
			// The next generation runs on its own Pod-owned ephemeral claim.
			"pod_ensure_next_generation" => {
				assert!(cluster.claim(claim).is_none());
				let mut next = mounted.take().unwrap();
				next.metadata.name = Some(next_claim.to_owned());
				next.metadata.owner_references = None;
				cluster.put_claim(next);
			}
			_ => {}
		}
		if let Some(stream) = reference["stream"].as_str() {
			let answer = server.fetch(path, Some(&case["body"])).await;
			assert_eq!(answer.status, 200, "{scenario}: {}", answer.json());
			assert!(answer.complete, "{scenario}");
			assert!(answer.head.contains("content-type: application/x-tar"));
			assert!(
				answer.body == STANDARD.decode(stream).unwrap(),
				"{scenario}"
			);
			continue;
		}
		let mut want = wire(&reference);
		let mut body = case["body"].clone();
		if scenario == "external_agent_job" && body["job"]["request"]["operation"] == "prompt" {
			// Pre-S4 clients must fail closed. The same envelope remains
			// valid for authentication, with the recorded acknowledgement.
			let (status, reply) = server.exchange(path, Some(&body)).await;
			assert_eq!(status, 400);
			assert_eq!(reply["code"], "invalid_request");
			body["job"]["request"] = json!({"operation":"inspect_authentication"});
		}
		let mut actual = server.call(path, Some(&body)).await;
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
		if scenario == "journal_session" {
			actual["session_id"]
				.as_str()
				.unwrap()
				.clone_into(&mut journal_session);
			Uuid::parse_str(&journal_session).unwrap();
			want["session_id"] = json!(journal_session);
		}
		if matches!(scenario, "journal_query" | "document_job") {
			// The corpus shows a job that still runs. This cluster ends it at once.
			assert_eq!(want["status"], "accepted");
			want["status"] = json!("completed");
			want["writer_frozen"] = json!(true);
			want["termination_confirmed"] = json!(true);
		}
		if scenario == "pod_renew" {
			assert_eq!(actual["lease_expires_at"], case["body"]["lease_expires_at"]);
			want["lease_expires_at"] = actual["lease_expires_at"].clone();
		}
		if scenario == "pod_ensure_next_generation" {
			let uid = actual["pod_uid"].as_str().unwrap();
			Uuid::parse_str(uid).unwrap();
			assert_ne!(uid, wire(&response("pod_ensure"))["pod_uid"]);
			want["pod_uid"] = actual["pod_uid"].clone();
		}
		if scenario == "script_run" {
			// The corpus shows a script that has ended. This one runs until it is stopped.
			assert_eq!(want["status"], "completed");
			want = json!({"operation_id": want["operation_id"], "status": "running", "ok": false});
		}
		if scenario == "script_stop" {
			want["image_digest"] = json!(cluster::TASK_IMAGE);
		}
		if scenario == "script_test" {
			want["image_digest"] = json!(cluster::RUNNER_IMAGE);
		}
		// Current responses can add observations absent from the Python fixtures.
		if let Some(fields) = want.as_object() {
			for (name, v) in fields {
				assert_eq!(actual.get(name), Some(v), "{path}: {name} in {actual}");
			}
		} else {
			assert_eq!(actual, want, "{path}");
		}
		if scenario == "command_submit_rotated_credential" {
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
	let page = journal_receipt(root.path());
	let receipt = &page["receipts"][0];
	let id = receipt["allocation_id"].as_str().unwrap();
	let server = Server::start(&Cluster::default(), root.path()).await;
	assert_eq!(
		server.call("/v1/health", None).await,
		wire(&response("health_v1"))
	);
	let h = server.call("/v3/health", None).await;
	for (key, value) in wire(&response("health_v3")).as_object().unwrap() {
		assert_eq!(h[key], *value);
	}
	assert_eq!(h["verified"], true);
	assert_eq!(h["protocol"], "aidash-runner/3");
	for key in ["runner", "helper", "sandbox", "acp", "node_guard"] {
		assert!(h[key]["protocol_version"].is_string());
		assert!(h[key]["capabilities"].is_array());
	}
	let activity = server.call("/v1/activity", None).await;
	let mut idle = wire(&response("activity"));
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
	let ensure = request("pod_ensure");
	let mut submit = request("command_submit");
	let credential = "sensitive-original-bearer";
	submit["body"]["proxy_credential"] = json!(credential);
	let server = Server::start(&cluster, root.path()).await;
	{
		for case in [&ensure, &submit] {
			server
				.call(case["path"].as_str().unwrap(), Some(&case["body"]))
				.await;
		}
		assert_eq!(server.call("/v1/activity", None).await["busy"], true);
		assert_clean(root.path(), credential);
		let pod = submit["body"]["placement"]["pod_id"].as_str().unwrap();
		let op = submit["body"]["operation_id"].as_str().unwrap();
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
	server.shutdown().await;
	cluster.fail_probe.store(true, Ordering::SeqCst);
	let server = Server::start(&cluster, root.path()).await;
	assert_eq!(server.call("/v3/health", None).await["verified"], false);
	let mut new = submit["body"].clone();
	new["operation_id"] = json!(Uuid::new_v4());
	let (status, refusal) = server
		.exchange(submit["path"].as_str().unwrap(), Some(&new))
		.await;
	assert_eq!(status, 409);
	assert_eq!(refusal["code"], "admission_unverified");
	let result = request("command_result");
	let path = result["path"].as_str().unwrap();
	let running = server.call(path, Some(&result["body"])).await;
	assert_eq!(running["operation_id"], submit["body"]["operation_id"]);
	assert_eq!(running["status"], "running");
	server
		.call(&path.replace("/result", "/stop"), Some(&result["body"]))
		.await;
	assert_eq!(
		server.call(path, Some(&result["body"])).await["status"],
		"stopped"
	);
}

#[tokio::test]
async fn isolated_profiles_and_external_jobs() {
	use base64::{Engine, engine::general_purpose::STANDARD};
	use sha2::{Digest, Sha256};

	let root = tempfile::tempdir().unwrap();
	let server = Server::start_with(
		&Cluster::default(),
		root.path(),
		json!({"working_bytes": 32_u64 << 20, "output_bytes": 8_u64 << 20}),
	)
	.await;
	let run = Uuid::new_v4();
	let sessions = "/v2/journal-eval/sessions";
	let session = server
		.call(
			sessions,
			Some(&json!({"profile":"journal_eval","run_id":run})),
		)
		.await;
	let id = session["session_id"].as_str().unwrap();
	let instance = session["instance"].as_str().unwrap();
	let journal_bytes = b"{\"role\":\"user\"}\n";
	let journal_digest = hex::encode(Sha256::digest(journal_bytes));
	let qop = Uuid::new_v4();
	let query = json!({
		"profile": "journal_eval",
		"run_id": run,
		"instance": instance,
		"operation_id": qop,
		"usage_tenant": "tenant-a",
		"epoch": 1,
		"seconds": 10,
		"code": "print(len(journal()))",
		"input": {"path": "journal.jsonl", "size": journal_bytes.len(), "digest": journal_digest},
		"chunk": {"offset": 0, "data": STANDARD.encode(journal_bytes)},
	});
	let reply = server
		.call(&format!("{sessions}/{id}/query"), Some(&query))
		.await;
	assert_eq!(reply["writer_frozen"], true);
	assert_eq!(reply["termination_confirmed"], true);
	assert_eq!(reply["stdout"], "MQo=");
	let q_digest = reply["result_digest"].as_str().unwrap().to_owned();
	// Polling without chunk returns same receipt without re-executing.
	let mut poll = query.clone();
	poll.as_object_mut().unwrap().remove("chunk");
	assert_eq!(
		server
			.call(&format!("{sessions}/{id}/query"), Some(&poll))
			.await["result_digest"],
		q_digest
	);
	assert_eq!(
		server
			.call(
				&format!("{sessions}/{id}/ack"),
				Some(&json!({"operation_id": qop, "result_digest": q_digest})),
			)
			.await["acknowledged"],
		true
	);
	let stopped = server
		.call(
			&format!("{sessions}/{id}/stop"),
			Some(&json!({"run_id": run, "instance": instance})),
		)
		.await;
	assert_eq!(stopped["termination_confirmed"], true);

	// Document processing: multi-chunk > 16 MiB upload, file read-back, ACK.
	let docs = "/v2/document-jobs";
	let limits = server.call(&format!("{docs}/limits"), None).await;
	assert_eq!(limits["disk_bytes"], 32_u64 << 20);
	let doc_op = Uuid::new_v4();
	let mut retired = extraction(doc_op, b"data");
	retired["operation"] = json!({"kind": "verify_fold"});
	let (status, refusal) = server.exchange(docs, Some(&retired)).await;
	assert_eq!(status, 400);
	assert_eq!(refusal["code"], "invalid_request");
	let total_bytes: usize = (16 << 20) + 1024;
	let payload = vec![b'x'; total_bytes];
	let doc_digest = hex::encode(Sha256::digest(&payload));
	let mut final_receipt = Value::Null;
	let chunk_size: usize = 1 << 20;
	let mut offset = 0usize;
	while offset < total_bytes {
		let end = (offset + chunk_size).min(total_bytes);
		let submission = json!({
			"profile": "document",
			"operation_id": doc_op,
			"usage_tenant": "tenant-a",
			"seconds": 60,
			"output_bytes": 1 << 20,
			"disk_bytes": 24 << 20,
			"operation": {"kind": "extract", "mode": "count"},
			"input": {"path": "original", "size": total_bytes, "digest": doc_digest},
			"chunk": {"offset": offset, "data": STANDARD.encode(&payload[offset..end])},
		});
		final_receipt = server.call(docs, Some(&submission)).await;
		if end < total_bytes {
			assert_eq!(final_receipt["status"], "awaiting_files");
		}
		offset = end;
	}
	assert_eq!(final_receipt["status"], "completed");
	assert_eq!(final_receipt["termination_confirmed"], true);
	let doc_result_digest = final_receipt["result_digest"].as_str().unwrap().to_owned();
	assert_eq!(
		server.call(&format!("{docs}/{doc_op}"), None).await["result_digest"],
		doc_result_digest
	);
	let file_chunk = server
		.call(
			&format!("{docs}/{doc_op}/files/extracted.txt?offset=0"),
			None,
		)
		.await;
	assert_eq!(file_chunk["data"], "MS4w");
	let ack = server
		.call(
			&format!("{docs}/{doc_op}/ack"),
			Some(&json!({"result_digest": doc_result_digest})),
		)
		.await;
	assert_eq!(ack["acknowledged"], true);
	let render_op = Uuid::new_v4();
	let render_digest = hex::encode(Sha256::digest(b"a"));
	let render = json!({
		"profile": "document",
		"operation_id": render_op,
		"usage_tenant": "tenant-a",
		"seconds": 60,
		"output_bytes": 1 << 20,
		"disk_bytes": 4 << 20,
		"operation": {"kind": "render", "page": 1, "options": {}},
		"input": {"path": "original", "size": 1, "digest": render_digest},
		"chunk": {"offset": 0, "data": "YQ=="},
	});
	let rendered = server.call(docs, Some(&render)).await;
	assert_eq!(rendered["status"], "completed");
	let rendered_stdout: Value = serde_json::from_slice(
		&STANDARD
			.decode(rendered["stdout"].as_str().unwrap())
			.unwrap(),
	)
	.unwrap();
	assert_eq!(rendered_stdout["state"], "unsupported");
	let jobs = "/v3/external-agent-jobs";
	assert_eq!(server.call(jobs, None).await["verified"], true);
	let submission = &mut request("external_agent_job")["body"];
	submission["job"]["request"] = json!({"operation":"inspect_authentication"});
	let accepted = server.call(jobs, Some(submission)).await;
	assert_eq!(accepted["status"], "accepted");
	let id = accepted["operation_id"].as_str().unwrap();
	let job = server.call(&format!("{jobs}/{id}"), None).await;
	assert_eq!(job["operation_id"], id);
}

/// An extraction of `data` in one chunk.
fn extraction(operation: Uuid, data: &[u8]) -> Value {
	use base64::{Engine, engine::general_purpose::STANDARD};
	use sha2::{Digest, Sha256};
	json!({
		"profile": "document",
		"operation_id": operation,
		"usage_tenant": "tenant-a",
		"seconds": 60,
		"output_bytes": 1024,
		"disk_bytes": 2048,
		"operation": {"kind": "extract", "mode": "count"},
		"input": {
			"path": "original",
			"size": data.len(),
			"digest": hex::encode(Sha256::digest(data)),
		},
		"chunk": {"offset": 0, "data": STANDARD.encode(data)},
	})
}
/// The answer to a request that was sent earlier.
async fn answered(mut conn: TcpStream) -> (u16, Value) {
	let mut raw = vec![];
	timeout(Duration::from_secs(5), conn.read_to_end(&mut raw))
		.await
		.expect("no answer to the held request")
		.unwrap();
	let answer = Answer::read(&raw);
	(answer.status, answer.json())
}

#[tokio::test]
async fn document_cancel_fences_in_flight_publication_and_survives_restart() {
	let root = tempfile::tempdir().unwrap();
	let cluster = Cluster::default();
	let hold = Arc::new(Hold::default());
	*cluster.hold_document.lock().unwrap() = Some(hold.clone());
	let server = Server::start(&cluster, root.path()).await;
	let op = Uuid::new_v4();
	let submission = extraction(op, b"document-content");
	let job = format!("/v2/document-jobs/{op}");
	let worker = server.send("/v2/document-jobs", Some(&submission)).await;
	hold.entered().await;

	// A confirmed cancellation is a terminal result with its own proof.
	let cancel = format!("{job}/cancel");
	let cancelled = server.call(&cancel, Some(&json!({}))).await;
	assert_eq!(cancelled["status"], "cancelled");
	assert_eq!(cancelled["termination_confirmed"], true);
	assert_eq!(cancelled["files"], json!([]));
	let digest = cancelled["result_digest"].as_str().unwrap();
	assert_eq!(digest.len(), 64);

	// The late worker is answered with the cancellation and publishes nothing.
	hold.release();
	assert_eq!(answered(worker).await, (200, cancelled.clone()));
	let unpublished = async |server: &Server| {
		assert_eq!(server.call(&job, None).await, cancelled);
		assert_eq!(server.call(&cancel, Some(&json!({}))).await, cancelled);
		let output = format!("{job}/files/extracted.txt?offset=0");
		// The job is known, so its missing output is not a missing operation.
		let (status, refused) = server.exchange(&output, None).await;
		assert_eq!(
			(status, &refused["code"]),
			(409, &json!("operation_conflict"))
		);
		for kept in ["files", "input"] {
			assert!(!root.path().join(format!("isolated/{op}.{kept}")).exists());
		}
	};
	unpublished(&server).await;
	let resent = server.call("/v2/document-jobs", Some(&submission)).await;
	assert_eq!(resent, cancelled);

	server.shutdown().await;
	let restarted = Server::start(&cluster, root.path()).await;
	unpublished(&restarted).await;
	let ack = format!("{job}/ack");
	for (proof, status) in [("0".repeat(64).as_str(), 409), (digest, 200), (digest, 200)] {
		let answer = restarted
			.exchange(&ack, Some(&json!({"result_digest": proof})))
			.await;
		assert_eq!(answer.0, status, "{answer:?}");
	}
}

/// Each isolated Pod gives one receipt, also when its Runner died right after
/// the Pod was created and never wrote down whose it is.
#[tokio::test]
async fn isolated_pods_are_charged_once_across_a_restart() {
	use aidash_runner::kube_transport::KubeTransport;
	let root = tempfile::tempdir().unwrap();
	let cluster = Cluster::default();
	let hold = Arc::new(Hold::default());
	*cluster.hold_document.lock().unwrap() = Some(hold.clone());
	let server = Server::start(&cluster, root.path()).await;
	let op = Uuid::new_v4();
	let submission = extraction(op, b"charged-document");
	let worker = server.send("/v2/document-jobs", Some(&submission)).await;
	hold.entered().await;
	let name = format!("operation-{op}");
	let first = cluster.pod(&name).unwrap();
	hold.release();
	assert_eq!(answered(worker).await.0, 200);
	assert!(cluster.pod(&name).is_none());

	let receipts = "/v1/allocations/receipts";
	let charged = async |server: &Server, uids: &[&str]| {
		let page = server.call(receipts, None).await;
		assert_eq!(page["pending_evidence"], 0, "{page}");
		let mut found: Vec<_> = page["receipts"].as_array().unwrap().clone();
		found.sort_by_key(|r| uids.iter().position(|uid| r["allocation_id"] == **uid));
		assert_eq!(found.len(), uids.len(), "{page}");
		for (receipt, uid) in found.iter().zip(uids) {
			assert_eq!(receipt["allocation_id"], **uid);
			assert_eq!(receipt["tenant"], submission["usage_tenant"]);
			assert_eq!(receipt["operation_id"], op.to_string());
			assert_eq!(receipt["ended_at"], "2026-12-01T00:00:07Z");
		}
	};
	let first_uid = first.metadata.uid.clone().unwrap();
	charged(&server, &[&first_uid]).await;
	server.shutdown().await;

	let left = cluster.create(&first).await.unwrap();
	let left_uid = left.metadata.uid.unwrap();
	// A running stage can be visible before its runtime identity is available.
	cluster.only_stage_started(&name, None);
	let waiting = Server::start(&cluster, root.path()).await;
	assert!(
		cluster
			.pod(&name)
			.unwrap()
			.metadata
			.deletion_timestamp
			.is_none()
	);
	assert_eq!(waiting.call("/v3/health", None).await["verified"], false);
	cluster.only_stage_started(&name, Some(format!("containerd://{}", "a".repeat(64))));
	waiting.monitor();
	timeout(Duration::from_secs(15), async {
		while waiting.call("/v3/health", None).await["verified"] != true {
			tokio::time::sleep(Duration::from_millis(50)).await;
		}
	})
	.await
	.unwrap();
	waiting.shutdown().await;
	assert_ne!(left_uid, first_uid);
	let restarted = Server::start(&cluster, root.path()).await;
	assert!(cluster.pod(&name).is_none());
	assert!(
		cluster
			.guard_requests
			.lock()
			.unwrap()
			.iter()
			.any(|r| r["action"] == "terminate"
				&& r["pod_uid"] == left_uid.as_str()
				&& r["container_name"] == "stage")
	);
	charged(&restarted, &[&first_uid, &left_uid]).await;
	restarted.shutdown().await;

	// No guard is left on a lost Node, so none is asked, and the finalizer goes.
	let lost = cluster.create(&first).await.unwrap();
	let lost_uid = lost.metadata.uid.unwrap();
	cluster.lose_node_of(&name);
	let recovered = Server::start(&cluster, root.path()).await;
	assert!(cluster.pod(&name).is_none());
	assert!(
		cluster
			.guard_requests
			.lock()
			.unwrap()
			.iter()
			.all(|request| request["pod_uid"] != lost_uid.as_str())
	);
	let page = recovered.call(receipts, None).await;
	assert_eq!(page["pending_evidence"], 1, "{page}");
	assert_eq!(page["receipts"].as_array().unwrap().len(), 2, "{page}");

	// Acknowledge the real document receipt without hiding another incarnation
	// or the lost evidence, including after the next restart.
	let receipt = page["receipts"]
		.as_array()
		.unwrap()
		.iter()
		.find(|r| r["allocation_id"] == first_uid.as_str())
		.unwrap();
	let ack = json!({"instance": page["instance"], "digest": receipt["digest"]});
	let result = recovered
		.call(&format!("/v1/allocations/{first_uid}/ack"), Some(&ack))
		.await;
	assert_eq!(result["acknowledged"], true);
	recovered.shutdown().await;
	let restarted = Server::start(&cluster, root.path()).await;
	let page = restarted.call(receipts, None).await;
	assert_eq!(page["pending_evidence"], 1, "{page}");
	assert_eq!(page["receipts"].as_array().unwrap().len(), 1, "{page}");
	assert_eq!(page["receipts"][0]["allocation_id"], left_uid);
}

/// The caller learns why a document program left no result (#1529).
#[tokio::test]
async fn a_failed_document_reports_its_cause() {
	use aidash_runner::kube_transport::{DEADLINE, Execution, Outcome};
	fn late() -> Execution {
		let mut ended = cluster::failed();
		ended.outcome = Outcome::Unknown(DEADLINE.into());
		ended
	}
	fn broken() -> Execution {
		let mut ended = cluster::failed();
		ended.stderr.data = [vec![b'x'; 5000], b"broken font\n".to_vec()].concat();
		ended
	}
	let cases: [(cluster::Ending, &str, &str); 2] = [
		(late, "DEADLINE_EXPIRED", "time limit"),
		(broken, "COMMAND_FAILED", "broken font"),
	];
	for (failure, code, message) in cases {
		let root = tempfile::tempdir().unwrap();
		let cluster = Cluster::default();
		let server = Server::start(&cluster, root.path()).await;
		*cluster.document_failure.lock().unwrap() = Some(failure);
		let op = Uuid::new_v4();
		let receipt = server
			.call("/v2/document-jobs", Some(&extraction(op, b"document")))
			.await;
		assert_eq!(receipt["status"], "failed", "{receipt}");
		assert_eq!(receipt["termination_confirmed"], true);
		assert_eq!(receipt["error"]["code"], code);
		let reported = receipt["error"]["message"].as_str().unwrap();
		assert!(reported.ends_with(message), "{reported}");
		assert!(reported.len() <= 2048);
		assert!(cluster.pod(&format!("operation-{op}")).is_none());
	}
}

/// ADR 0237: a missing stop proof cannot release a writer.
#[tokio::test]
async fn document_unconfirmed_retirement_stays_pending_until_retire_succeeds() {
	type Fault = fn(&Cluster) -> &std::sync::atomic::AtomicBool;
	let faults: [(&str, Fault); 2] = [
		("the Pod delete fails", |c| &c.fail_isolated_retire),
		("the node guard is lost", |c| &c.lose_guard),
	];
	for (fault, failing) in faults {
		let root = tempfile::tempdir().unwrap();
		let cluster = Cluster::default();
		let hold = Arc::new(Hold::default());
		*cluster.hold_document.lock().unwrap() = Some(hold.clone());
		let server = Server::start(&cluster, root.path()).await;
		let op = Uuid::new_v4();
		let job = format!("/v2/document-jobs/{op}");
		let submission = extraction(op, b"pending-retirement-doc");
		let worker = server.send("/v2/document-jobs", Some(&submission)).await;
		hold.entered().await;

		failing(&cluster).store(true, Ordering::SeqCst);
		let cancel = format!("{job}/cancel");
		assert_eq!(server.exchange(&cancel, Some(&json!({}))).await.0, 503);
		let pending = async |server: &Server| {
			let receipt = server.call(&job, None).await;
			assert_eq!(receipt["status"], "cancelling", "{fault}");
			assert_eq!(receipt["termination_confirmed"], false, "{fault}");
			assert!(receipt.get("result_digest").is_none(), "{fault}");
			let ack = json!({"result_digest": "a".repeat(64)});
			let (status, _) = server.exchange(&format!("{job}/ack"), Some(&ack)).await;
			assert_eq!(status, 409, "{fault}");
			assert!(cluster.pod(&format!("operation-{op}")).is_some(), "{fault}");
			let input = root.path().join(format!("isolated/{op}.input"));
			assert!(input.exists(), "{fault}");
		};
		pending(&server).await;
		// Neither the end of the worker nor a restart stands in for the proof.
		hold.release();
		assert_eq!(answered(worker).await.0, 200, "{fault}");
		pending(&server).await;
		server.shutdown().await;
		let restarted = Server::start(&cluster, root.path()).await;
		pending(&restarted).await;

		failing(&cluster).store(false, Ordering::SeqCst);
		let terminal = restarted.call(&cancel, Some(&json!({}))).await;
		assert_eq!(terminal["status"], "cancelled", "{fault}");
		assert_eq!(terminal["termination_confirmed"], true, "{fault}");
		assert!(terminal["result_digest"].is_string(), "{fault}");
		assert!(cluster.pod(&format!("operation-{op}")).is_none(), "{fault}");
		let input = root.path().join(format!("isolated/{op}.input"));
		assert!(!input.exists(), "{fault}");
		assert_eq!(restarted.call("/v3/health", None).await["verified"], false);
		restarted.monitor();
		timeout(Duration::from_secs(5), async {
			while restarted.call("/v3/health", None).await["verified"] != true {
				tokio::time::sleep(Duration::from_millis(50)).await;
			}
		})
		.await
		.expect("admission should recover without another restart");
	}
}

#[tokio::test]
async fn a_missing_isolated_pod_does_not_prove_cancellation() {
	let root = tempfile::tempdir().unwrap();
	let cluster = Cluster::default();
	let hold = Arc::new(Hold::default());
	*cluster.hold_document.lock().unwrap() = Some(hold.clone());
	let server =
		Server::start_with(&cluster, root.path(), json!({"disk_limit_percent": 100})).await;
	let op = Uuid::new_v4();
	let submission = extraction(op, b"document");
	let worker = server.send("/v2/document-jobs", Some(&submission)).await;
	hold.entered().await;
	cluster.evict(&format!("operation-{op}"));
	let job = format!("/v2/document-jobs/{op}");
	let cancel = format!("{job}/cancel");
	assert_eq!(server.exchange(&cancel, Some(&json!({}))).await.0, 503);
	server.shutdown().await;
	drop(worker);
	hold.release();
	let restarted =
		Server::start_with(&cluster, root.path(), json!({"disk_limit_percent": 100})).await;
	assert_eq!(restarted.call("/v3/health", None).await["verified"], false);
	assert_eq!(restarted.exchange(&cancel, Some(&json!({}))).await.0, 503);
	assert_eq!(
		restarted.call(&job, None).await["termination_confirmed"],
		false
	);
}

fn copy_dir_recursive(src: &std::path::Path, dst: &std::path::Path) {
	std::fs::create_dir_all(dst).unwrap();
	for entry in std::fs::read_dir(src).unwrap() {
		let entry = entry.unwrap();
		let from = entry.path();
		let to = dst.join(entry.file_name());
		if from.is_dir() {
			copy_dir_recursive(&from, &to);
		} else {
			std::fs::copy(&from, &to).unwrap();
		}
	}
}

#[tokio::test]
async fn scheduled_unstarted_pod_disappearance_after_cleanup_stays_unconfirmed_until_real_proof() {
	let root = tempfile::tempdir().unwrap();
	let cluster = Cluster::default();
	let server =
		Server::start_with(&cluster, root.path(), json!({"disk_limit_percent": 100})).await;
	cluster.unstarted_isolated.store(true, Ordering::SeqCst);
	let op = Uuid::new_v4();
	let pod_name = format!("operation-{op}");
	let submission = extraction(op, b"document");
	let worker = server.send("/v2/document-jobs", Some(&submission)).await;

	// Wait until the scheduled Pod (no container IDs, Pending) is registered.
	let alloc_path = timeout(Duration::from_secs(5), async {
		loop {
			let dir = root.path().join("allocations");
			if let Ok(entries) = std::fs::read_dir(&dir) {
				for entry in entries.flatten() {
					let path = entry.path();
					if path.extension().is_some_and(|e| e == "json")
						&& let Ok(text) = std::fs::read_to_string(&path)
						&& let Ok(v) = serde_json::from_str::<Value>(&text)
						&& v["operation_id"] == op.to_string()
					{
						return path;
					}
				}
			}
			tokio::time::sleep(Duration::from_millis(20)).await;
		}
	})
	.await
	.expect("allocation should be registered for scheduled unstarted Pod");
	cluster.unstarted_isolated.store(false, Ordering::SeqCst);

	// Force-delete the Pod between cleanup_ready write and the next GET.
	*cluster.evict_on_delete.lock().unwrap() = Some(pod_name.clone());
	let job = format!("/v2/document-jobs/{op}");
	let cancel = format!("{job}/cancel");
	assert_eq!(server.exchange(&cancel, Some(&json!({}))).await.0, 503);
	let record: Value =
		serde_json::from_str(&std::fs::read_to_string(&alloc_path).unwrap()).unwrap();
	assert_eq!(record["cleanup_ready"], true);
	assert_eq!(record["writer_stopped"], false);
	assert_eq!(
		server.call(&job, None).await["termination_confirmed"],
		false
	);

	server.shutdown().await;
	drop(worker);

	// Restart must remain unconfirmed and keep admission closed.
	let restarted =
		Server::start_with(&cluster, root.path(), json!({"disk_limit_percent": 100})).await;
	assert_eq!(restarted.call("/v3/health", None).await["verified"], false);
	assert_eq!(restarted.exchange(&cancel, Some(&json!({}))).await.0, 503);
	assert_eq!(
		restarted.call(&job, None).await["termination_confirmed"],
		false
	);
	restarted.shutdown().await;

	// Once a real durable stop proof arrives, restart recovers admission and confirms cancel.
	let mut proven: Value =
		serde_json::from_str(&std::fs::read_to_string(&alloc_path).unwrap()).unwrap();
	proven["writer_stopped"] = json!(true);
	std::fs::write(&alloc_path, serde_json::to_vec(&proven).unwrap()).unwrap();
	let recovered =
		Server::start_with(&cluster, root.path(), json!({"disk_limit_percent": 100})).await;
	assert_eq!(recovered.call("/v3/health", None).await["verified"], true);
	let (status, body) = recovered.exchange(&cancel, Some(&json!({}))).await;
	assert_eq!(status, 200, "{body}");
	assert_eq!(body["termination_confirmed"], true);
	recovered.shutdown().await;
}

#[tokio::test]
async fn crash_between_kube_create_and_allocation_registration_fails_closed_on_disappearance() {
	let root = tempfile::tempdir().unwrap();
	let cluster = Cluster::default();
	let server =
		Server::start_with(&cluster, root.path(), json!({"disk_limit_percent": 100})).await;
	let hold = Cluster::arm(&cluster.pod_created);
	let op = Uuid::new_v4();
	let pod_name = format!("operation-{op}");
	let submission = extraction(op, b"document");
	let worker = server.send("/v2/document-jobs", Some(&submission)).await;

	// Pause right after kube.create() succeeded and before register_allocation().
	hold.entered().await;
	assert!(cluster.pod(&pod_name).is_some());
	assert!(
		root.path()
			.join(format!("isolated-intents/{op}.json"))
			.exists(),
		"create intent must be persisted before kube.create()"
	);
	let allocs = root.path().join("allocations");
	let registered = std::fs::read_dir(&allocs)
		.into_iter()
		.flatten()
		.flatten()
		.any(|entry| {
			std::fs::read_to_string(entry.path())
				.ok()
				.and_then(|text| serde_json::from_str::<Value>(&text).ok())
				.is_some_and(|v| v["operation_id"] == op.to_string())
		});
	assert!(!registered, "allocation must not be registered yet");

	// Snapshot disk state at crash point, then force-disappear the Pod.
	let crash_root = tempfile::tempdir().unwrap();
	copy_dir_recursive(root.path(), crash_root.path());
	cluster.evict(&pod_name);
	server.shutdown().await;
	drop(worker);
	hold.release();

	let job = format!("/v2/document-jobs/{op}");
	let cancel = format!("{job}/cancel");
	let restarted = Server::start_with(
		&cluster,
		crash_root.path(),
		json!({"disk_limit_percent": 100}),
	)
	.await;
	assert_eq!(restarted.call("/v3/health", None).await["verified"], false);
	assert_eq!(restarted.exchange(&cancel, Some(&json!({}))).await.0, 503);
	let receipt = restarted.call(&job, None).await;
	assert_eq!(receipt["termination_confirmed"], false);
	assert_ne!(receipt["status"], "cancelled");
	restarted.shutdown().await;

	// Cancel before any create intent remains safely confirmed.
	use base64::Engine as _;
	let clean_root = tempfile::tempdir().unwrap();
	let clean_cluster = Cluster::default();
	let clean = Server::start_with(
		&clean_cluster,
		clean_root.path(),
		json!({"disk_limit_percent": 100}),
	)
	.await;
	let pre_op = Uuid::new_v4();
	let mut staged = extraction(pre_op, b"hello world");
	staged["chunk"] =
		json!({"offset": 0, "data": base64::engine::general_purpose::STANDARD.encode(b"hello")});
	let (status, body) = clean.exchange("/v2/document-jobs", Some(&staged)).await;
	assert_eq!(status, 200, "{body}");
	assert!(
		!clean_root
			.path()
			.join(format!("isolated-intents/{pre_op}.json"))
			.exists()
	);
	let pre_cancel = format!("/v2/document-jobs/{pre_op}/cancel");
	let (status, cancelled) = clean.exchange(&pre_cancel, Some(&json!({}))).await;
	assert_eq!(status, 200, "{cancelled}");
	assert_eq!(cancelled["status"], "cancelled");
	assert_eq!(cancelled["termination_confirmed"], true);
	clean.shutdown().await;
	let verified = Server::start_with(
		&clean_cluster,
		clean_root.path(),
		json!({"disk_limit_percent": 100}),
	)
	.await;
	assert_eq!(verified.call("/v3/health", None).await["verified"], true);
	verified.shutdown().await;
}

#[tokio::test]
async fn replayed_release_on_ack_attempt_does_not_reconcile_against_old_allocation() {
	let root = tempfile::tempdir().unwrap();
	let cluster = Cluster::default();
	let server =
		Server::start_with(&cluster, root.path(), json!({"disk_limit_percent": 100})).await;
	let op = Uuid::new_v4();
	let pod_name = format!("operation-{op}");

	// 1. Complete and ACK a release_on_ack=true job so its document record is removed
	// while its historical allocation record stays on disk.
	let mut first = extraction(op, b"first attempt");
	first["release_on_ack"] = json!(true);
	let (s1, done1) = server.exchange("/v2/document-jobs", Some(&first)).await;
	assert_eq!(s1, 200, "{done1}");
	assert_eq!(done1["status"], "completed", "{done1}");
	assert_eq!(done1["termination_confirmed"], true, "{done1}");
	let (ack_s, ack_body) = server
		.exchange(
			&format!("/v2/document-jobs/{op}/ack"),
			Some(&json!({"result_digest": done1["result_digest"]})),
		)
		.await;
	assert_eq!(ack_s, 200, "{ack_body}");
	assert!(
		!root
			.path()
			.join(format!("isolated/document-{op}.json"))
			.exists()
	);
	let allocs = root.path().join("allocations");
	let first_alloc_count = std::fs::read_dir(&allocs)
		.into_iter()
		.flatten()
		.flatten()
		.filter(|entry| {
			std::fs::read_to_string(entry.path())
				.ok()
				.and_then(|text| serde_json::from_str::<Value>(&text).ok())
				.is_some_and(|v| v["operation_id"] == op.to_string())
		})
		.count();
	assert_eq!(
		first_alloc_count, 1,
		"first completed allocation must remain on disk"
	);

	// 2. Replay the same operation ID (new attempt), pause right after kube.create()
	// and before register_allocation(), then crash and disappear the second Pod.
	let hold = Cluster::arm(&cluster.pod_created);
	let mut second = extraction(op, b"second attempt");
	second["release_on_ack"] = json!(true);
	let worker = server.send("/v2/document-jobs", Some(&second)).await;
	hold.entered().await;
	assert!(cluster.pod(&pod_name).is_some());
	assert!(
		root.path()
			.join(format!("isolated-intents/{op}.json"))
			.exists(),
		"second attempt create intent must be persisted before kube.create()"
	);

	let crash_root = tempfile::tempdir().unwrap();
	copy_dir_recursive(root.path(), crash_root.path());
	cluster.evict(&pod_name);
	server.shutdown().await;
	drop(worker);
	hold.release();

	// 3. Restart must NOT clear the second attempt's pending intent using the first
	// attempt's allocation; it must stay unconfirmed until real proof arrives.
	let job = format!("/v2/document-jobs/{op}");
	let cancel = format!("{job}/cancel");
	let restarted = Server::start_with(
		&cluster,
		crash_root.path(),
		json!({"disk_limit_percent": 100}),
	)
	.await;
	assert_eq!(restarted.call("/v3/health", None).await["verified"], false);
	assert_eq!(restarted.exchange(&cancel, Some(&json!({}))).await.0, 503);
	let receipt = restarted.call(&job, None).await;
	assert_eq!(receipt["termination_confirmed"], false, "{receipt}");
	assert_ne!(receipt["status"], "cancelled", "{receipt}");
	assert!(
		crash_root
			.path()
			.join(format!("isolated-intents/{op}.json"))
			.exists(),
		"pending intent for second attempt must not be cleared by first attempt's allocation"
	);
	restarted.shutdown().await;
}

#[tokio::test]
async fn definitive_kube_create_refusal_does_not_strand_admission_across_restart() {
	for status_code in [422_u16, 403_u16] {
		let root = tempfile::tempdir().unwrap();
		let cluster = Cluster::default();
		let server =
			Server::start_with(&cluster, root.path(), json!({"disk_limit_percent": 100})).await;
		let refused_op = Uuid::new_v4();
		*cluster.refuse_isolated_create.lock().unwrap() = Some(status_code);
		let (status, body) = server
			.exchange("/v2/document-jobs", Some(&extraction(refused_op, b"bad")))
			.await;
		assert_eq!(status, 200, "code {status_code}: {body}");
		assert_eq!(body["status"], "failed", "code {status_code}: {body}");
		assert_eq!(
			body["termination_confirmed"], true,
			"code {status_code}: {body}"
		);
		let intent_path = root
			.path()
			.join(format!("isolated-intents/{refused_op}.json"));
		let intent: Value =
			serde_json::from_str(&std::fs::read_to_string(&intent_path).unwrap()).unwrap();
		assert_eq!(intent["state"], "refused_no_create");
		assert_eq!(intent["kube_status_code"], status_code);
		assert!(cluster.pod(&format!("operation-{refused_op}")).is_none());

		// Restarting over the same state volume keeps admission open and serves unrelated work.
		server.shutdown().await;
		let restarted =
			Server::start_with(&cluster, root.path(), json!({"disk_limit_percent": 100})).await;
		assert_eq!(
			restarted.call("/v3/health", None).await["verified"],
			true,
			"definitive {status_code} refusal must not strand admission"
		);
		let unrelated_op = Uuid::new_v4();
		let (ok_status, ok_body) = restarted
			.exchange(
				"/v2/document-jobs",
				Some(&extraction(unrelated_op, b"healthy")),
			)
			.await;
		assert_eq!(ok_status, 200, "{ok_body}");
		assert_eq!(ok_body["status"], "completed", "{ok_body}");
		assert_eq!(ok_body["termination_confirmed"], true, "{ok_body}");
		restarted.shutdown().await;
	}

	// Ambiguous transport/timeout create failure stays fail-closed across restart,
	// and an older unresolved intent is never cleared by a later definitive refusal.
	let ambig_root = tempfile::tempdir().unwrap();
	let ambig_cluster = Cluster::default();
	let server = Server::start_with(
		&ambig_cluster,
		ambig_root.path(),
		json!({"disk_limit_percent": 100}),
	)
	.await;
	let ambig_op = Uuid::new_v4();
	ambig_cluster
		.fail_isolated_create_ambiguous
		.store(true, Ordering::SeqCst);
	let (status, body) = server
		.exchange(
			"/v2/document-jobs",
			Some(&extraction(ambig_op, b"ambiguous")),
		)
		.await;
	assert_eq!(status, 200, "{body}");
	assert_eq!(body["termination_confirmed"], false, "{body}");
	let ambig_intent_path = ambig_root
		.path()
		.join(format!("isolated-intents/{ambig_op}.json"));
	let ambig_intent_before: Value =
		serde_json::from_str(&std::fs::read_to_string(&ambig_intent_path).unwrap()).unwrap();
	assert_eq!(ambig_intent_before["state"], "pending");
	server.shutdown().await;

	// A restart sees the unresolved intent and keeps admission closed.
	let blocked = Server::start_with(
		&ambig_cluster,
		ambig_root.path(),
		json!({"disk_limit_percent": 100}),
	)
	.await;
	assert_eq!(blocked.call("/v3/health", None).await["verified"], false);
	// Even if a subsequent 409 conflict occurred on create, ambiguous status stays pending too.
	let ambig_intent_after: Value =
		serde_json::from_str(&std::fs::read_to_string(&ambig_intent_path).unwrap()).unwrap();
	assert_eq!(ambig_intent_after, ambig_intent_before);
	blocked.shutdown().await;

	// 409 AlreadyExists is ambiguous (a Pod may exist) and must also fail closed across restart.
	let conflict_root = tempfile::tempdir().unwrap();
	let conflict_cluster = Cluster::default();
	let server = Server::start_with(
		&conflict_cluster,
		conflict_root.path(),
		json!({"disk_limit_percent": 100}),
	)
	.await;
	let conflict_op = Uuid::new_v4();
	*conflict_cluster.refuse_isolated_create.lock().unwrap() = Some(409);
	let (status, body) = server
		.exchange(
			"/v2/document-jobs",
			Some(&extraction(conflict_op, b"conflict")),
		)
		.await;
	assert_eq!(status, 200, "{body}");
	assert_eq!(body["termination_confirmed"], false, "{body}");
	server.shutdown().await;
	let blocked_conflict = Server::start_with(
		&conflict_cluster,
		conflict_root.path(),
		json!({"disk_limit_percent": 100}),
	)
	.await;
	assert_eq!(
		blocked_conflict.call("/v3/health", None).await["verified"],
		false
	);
	blocked_conflict.shutdown().await;
}

#[tokio::test]
async fn image_source_resolution_auto_and_node_cache() {
	let ensure_case = request("pod_ensure");
	// 1. Explicit nodeCache without resolved_image_source: sends source:"nodeCache" to pin and runs image.
	let root = tempfile::tempdir().unwrap();
	let cluster = Cluster::default();
	let server = Server::start_with(
		&cluster,
		root.path(),
		json!({"resolved_image_source": null, "image_source": "nodeCache"}),
	)
	.await;
	server
		.call(
			ensure_case["path"].as_str().unwrap(),
			Some(&ensure_case["body"]),
		)
		.await;
	let pin_req = cluster
		.guard_requests
		.lock()
		.unwrap()
		.iter()
		.find(|v| v.get("source").is_some())
		.cloned()
		.expect("missing node-cache pin request");
	assert_eq!(pin_req["source"], "nodeCache");
	assert!(
		cluster
			.commands
			.lock()
			.unwrap()
			.iter()
			.any(|c| c.ends_with(&["node-cache".into(), "image".into()]))
	);

	// 2. image_source=auto with failing image probe falls back to nodeCache.
	let root2 = tempfile::tempdir().unwrap();
	let cluster2 = Cluster::default();
	cluster2.fail_image_probe.store(true, Ordering::SeqCst);
	let server2 = Server::start_with(
		&cluster2,
		root2.path(),
		json!({"resolved_image_source": null, "image_source": "auto"}),
	)
	.await;
	server2
		.call(
			ensure_case["path"].as_str().unwrap(),
			Some(&ensure_case["body"]),
		)
		.await;
	let pin_req2 = cluster2
		.guard_requests
		.lock()
		.unwrap()
		.iter()
		.find(|v| v.get("source").is_some())
		.cloned()
		.expect("missing auto fallback pin request");
	assert_eq!(pin_req2["source"], "nodeCache");

	// 3. image_source=imageVolume with failing probe keeps admission closed.
	let root3 = tempfile::tempdir().unwrap();
	let cluster3 = Cluster::default();
	cluster3.fail_image_probe.store(true, Ordering::SeqCst);
	let server3 = Server::start_with(
		&cluster3,
		root3.path(),
		json!({"resolved_image_source": null, "image_source": "imageVolume"}),
	)
	.await;
	assert_eq!(server3.call("/v3/health", None).await["verified"], false);
}

#[tokio::test]
async fn storage_capacity_and_task_pod_expand_endpoints() {
	use sha2::{Digest, Sha256};

	let root = tempfile::tempdir().unwrap();
	let cluster = Cluster::default();
	let server = Server::start(&cluster, root.path()).await;
	let ensure_case = request("pod_ensure");
	let ensured = server
		.call(
			ensure_case["path"].as_str().unwrap(),
			Some(&ensure_case["body"]),
		)
		.await;
	let cap = server.call("/v2/storage-capacity", None).await;
	assert_eq!(cap["adaptive"], true);
	assert_eq!(cap["largest_free_bytes"], 10_u64 << 30);
	assert!(cap["layers"].is_array());

	for kind in ["class", "capacities"] {
		*cluster.fail_read.lock().unwrap() = Some(kind);
		let (status, refusal) = server.exchange("/v2/storage-capacity", None).await;
		assert_eq!(status, 503, "{kind}: {refusal}");
		assert_eq!(refusal["code"], "pod_unavailable", "{kind}");
	}
	*cluster.fail_read.lock().unwrap() = None;

	let claim_name = ensured["claim"].as_str().unwrap();
	let claim = cluster.claim(claim_name).unwrap();
	let requested = || {
		let spec = cluster.claim(claim_name).unwrap().spec.unwrap();
		spec.resources.unwrap().requests.unwrap()["storage"]
			.0
			.clone()
	};
	let placement = &ensure_case["body"]["placement"];
	let descriptor = json!({
		"attributes": {},
		"driver": "pd.csi.storage.gke.io",
		"storage_class": "csi",
		"topology": [],
	});
	let digest = &hex::encode(Sha256::digest(
		aidash_runner_protocol::canonical::canonical_json(&descriptor, true),
	))[..16];
	let request = |target: u64| {
		json!({
			"pod_id": placement["pod_id"],
			"generation": placement["pod_generation"],
			"layer_id": placement["layer_id"],
			"claim_uid": claim.metadata.uid,
			"pool_id": format!("csi:pd.csi.storage.gke.io:cluster:{digest}"),
			"target_bytes": target,
		})
	};
	let path = "/v3/task-pods/expand";
	let grown = 12_u64 << 30;
	// The first call grows the 10 GiB volume, and a resend settles on it.
	for _ in 0..2 {
		let answer = server.call(path, Some(&request(grown))).await;
		assert_eq!(answer["requested_bytes"], grown);
		assert_eq!(answer["provisioned_bytes"], grown);
		assert_eq!(answer["target_bytes"], grown);
		assert!(answer.get("rejected").is_none());
	}
	assert_eq!(requested(), grown.to_string());

	// A Runner that lost its journal reads the Pod and claim from Kubernetes.
	server.shutdown().await;
	std::fs::remove_dir_all(root.path().join("task-pods")).unwrap();
	let server = Server::start(&cluster, root.path()).await;
	let answer = server.call(path, Some(&request(grown))).await;
	assert_eq!(answer["requested_bytes"], grown);

	// The claim itself says how large it is, so a shrink and a request for
	// another volume, pool or Pod incarnation are stale.
	let mut stale = vec![request(8 << 30)];
	for (key, value) in [
		("claim_uid", json!(Uuid::new_v4())),
		("pool_id", json!("csi:other:cluster:0")),
		("generation", json!(2)),
		("layer_id", json!(Uuid::new_v4())),
	] {
		let mut other = request(16 << 30);
		other[key] = value;
		stale.push(other);
	}
	for body in stale {
		let (status, refusal) = server.exchange(path, Some(&body)).await;
		assert_eq!(status, 409, "{body}: {refusal}");
		assert_eq!(refusal["code"], "stale_generation", "{body}");
	}

	// Only an answer about the size is final. A conflict can be retried.
	for (code, want) in [(403, 200), (422, 200), (409, 503), (500, 503)] {
		*cluster.refuse_claim_patch.lock().unwrap() = Some(code);
		let (status, answer) = server.exchange(path, Some(&request(16 << 30))).await;
		assert_eq!(status, want, "{code}: {answer}");
		if want == 200 {
			assert_eq!(answer["rejected"], true);
			assert_eq!(answer["requested_bytes"], grown);
		}
	}
	assert_eq!(requested(), grown.to_string());
}

#[tokio::test]
async fn python_cell_stop_terminates_interpreter_and_falls_back_to_pod_stop() {
	let root = tempfile::tempdir().unwrap();
	let cluster = Cluster::default();
	let server = Server::start(&cluster, root.path()).await;
	let ensure = request("pod_ensure");
	let result = request("command_result");
	server
		.call(ensure["path"].as_str().unwrap(), Some(&ensure["body"]))
		.await;
	let py_start = request("python_start");
	let session = server
		.call(py_start["path"].as_str().unwrap(), Some(&py_start["body"]))
		.await;
	let session_id = session["operation_id"].as_str().unwrap().to_owned();
	let py_cell = request("python_cell");
	let cell = server
		.call(py_cell["path"].as_str().unwrap(), Some(&py_cell["body"]))
		.await;
	let cell_id = cell["operation_id"].as_str().unwrap().to_owned();
	let stop_path = result["path"].as_str().unwrap().replace("/result", "/stop");
	let mut stop_body = result["body"].clone();
	stop_body["operation_id"] = json!(cell_id);
	server.call(&stop_path, Some(&stop_body)).await;
	// Stopping the python_cell must also have issued `stop` for the persistent session interpreter!
	assert!(
		cluster
			.commands
			.lock()
			.unwrap()
			.iter()
			.any(|cmd| cmd.get(1).map(String::as_str) == Some("stop")
				&& cmd.get(2).map(String::as_str) == Some(session_id.as_str())),
		"expected interpreter stop for {session_id}"
	);

	// Second case: when interpreter termination cannot be confirmed, fall back to stopping the Pod.
	let root2 = tempfile::tempdir().unwrap();
	let cluster2 = Cluster::default();
	let server2 = Server::start(&cluster2, root2.path()).await;
	let ensured2 = server2
		.call(ensure["path"].as_str().unwrap(), Some(&ensure["body"]))
		.await;
	let pod_name = ensured2["pod"].as_str().unwrap().to_owned();
	let session2 = server2
		.call(py_start["path"].as_str().unwrap(), Some(&py_start["body"]))
		.await;
	let session2_id = session2["operation_id"].as_str().unwrap().to_owned();
	let cell2 = server2
		.call(py_cell["path"].as_str().unwrap(), Some(&py_cell["body"]))
		.await;
	let cell2_id = cell2["operation_id"].as_str().unwrap().to_owned();
	let uid = json!(cluster2.pod(&pod_name).unwrap().metadata.uid);
	*cluster2.fail_stop_for.lock().unwrap() = Some(session2_id.clone());
	let mut stop_body2 = result["body"].clone();
	stop_body2["operation_id"] = json!(cell2_id);
	// The signed `termination_unconfirmed` is an answer: nothing waits for a
	// better one. A second stop finds the first and ends the same way.
	let observed = "/v3/task-pods/observations";
	let before = server2.call(observed, None).await;
	let started = std::time::Instant::now();
	let (first, second) = tokio::join!(
		server2.call(&stop_path, Some(&stop_body2)),
		server2.call(&stop_path, Some(&stop_body2)),
	);
	assert!(started.elapsed() < Duration::from_secs(5));
	assert_eq!(first["status"], "stopped");
	assert_eq!(second["status"], "stopped");
	assert!(
		cluster2.pod(&pod_name).is_none(),
		"expected Pod {pod_name} to be stopped when interpreter termination is unconfirmed"
	);
	// The interpreter went with its Pod, and the server learns of both.
	let mut session_body = result["body"].clone();
	session_body["operation_id"] = json!(session2_id);
	let lost = server2
		.call(result["path"].as_str().unwrap(), Some(&session_body))
		.await;
	assert_eq!(lost["status"], "interrupted");
	assert_eq!(lost["stop_reason"], "pod_lost");
	let since = format!(
		"{observed}?boot={}&after={}",
		before["boot"].as_str().unwrap(),
		before["next"]
	);
	let seen = server2.call(&since, None).await;
	let gone: Vec<_> = seen["observations"]
		.as_array()
		.unwrap()
		.iter()
		.filter(|event| event["kind"] == "pod_gone")
		.collect();
	assert_eq!(gone.len(), 1, "{seen}");
	assert_eq!(
		(&gone[0]["uid"], &gone[0]["reason"]),
		(&uid, &json!("lost"))
	);
}

/// What a command leaves running when it ends by itself is a new operation of
/// its Run. It can appear while the Run is being stopped.
#[tokio::test]
async fn stopping_a_run_stops_what_its_ended_command_left_running() {
	let root = tempfile::tempdir().unwrap();
	let cluster = Cluster::default();
	let server = Server::start(&cluster, root.path()).await;
	let submit = request("command_submit");
	for case in [&request("pod_ensure"), &submit] {
		server
			.call(case["path"].as_str().unwrap(), Some(&case["body"]))
			.await;
	}
	let command = submit["body"]["operation_id"].as_str().unwrap();
	let left = format!("{command}.left");
	*cluster.leaves_processes.lock().unwrap() = Some(command.to_owned());
	let mut result = request("command_result");
	let result_path = result["path"].as_str().unwrap().to_owned();
	let mut stop = submit["body"].clone();
	stop["reason"] = json!("run_cancelled");
	let stop_path = result_path.replace("/commands/result", "/runs/stop");
	let answer = server.call(&stop_path, Some(&stop)).await;
	assert_eq!(answer["stopped"], json!([command, left]));
	result["body"]["operation_id"] = json!(left);
	let ended = server.call(&result_path, Some(&result["body"])).await;
	assert_eq!(ended["status"], "stopped");
	assert_eq!(ended["stop_reason"], "run_cancelled");
}

/// A stop can arrive when its command has just ended by itself. The end of a
/// Run stops only what the Run waits for, so there the process stays.
#[tokio::test]
async fn a_late_stop_reaches_the_left_process_unless_only_waiting_commands_stop() {
	for (route, expected) in [("/commands/stop", "stopped"), ("/runs/cancel", "running")] {
		let root = tempfile::tempdir().unwrap();
		let cluster = Cluster::default();
		let server = Server::start(&cluster, root.path()).await;
		let submit = request("command_submit");
		for case in [&request("pod_ensure"), &submit] {
			server
				.call(case["path"].as_str().unwrap(), Some(&case["body"]))
				.await;
		}
		let command = submit["body"]["operation_id"].as_str().unwrap();
		*cluster.leaves_processes.lock().unwrap() = Some(command.to_owned());
		let mut result = request("command_result");
		let result_path = result["path"].as_str().unwrap().to_owned();
		let stop_path = result_path.replace("/commands/result", route);
		let named = if route == "/runs/cancel" {
			&submit
		} else {
			&result
		};
		server.call(&stop_path, Some(&named["body"])).await;
		let ended = server.call(&result_path, Some(&result["body"])).await;
		assert_eq!(ended["status"], "completed", "{route}");
		result["body"]["operation_id"] = json!(format!("{command}.left"));
		let left = server.call(&result_path, Some(&result["body"])).await;
		assert_eq!(left["status"], expected, "{route}");
	}
}

/// The health answer says only that admission is closed, so the log says why (#2698).
#[tokio::test]
async fn the_log_names_what_a_start_up_check_found() {
	type Fault = fn(&mut Cluster);
	let closed = |check: &str, causes: &[&str]| {
		let mut found = vec![
			"Runner start-up check failed".to_owned(),
			format!("check=\"{check}\""),
		];
		found.extend(causes.iter().map(|cause| cause.to_string()));
		(false, found)
	};
	let probed = |source: &str| json!({"resolved_image_source": null, "image_source": source});
	let cases: [(Fault, Value, (bool, Vec<String>)); 6] = [
		(
			|cluster| cluster.incompatible_peer = Some("aidash-node-guard"),
			json!({}),
			closed(
				"prove_admission",
				&["incompatible node guard", "99.0.0", "space-stream"],
			),
		),
		(
			|cluster| cluster.incompatible_peer = Some("aidash-sandbox-tools"),
			json!({}),
			closed(
				"prove_admission",
				&["incompatible sandbox image", "99.0.0", "browser"],
			),
		),
		(
			|cluster| cluster.fail_probe.store(true, Ordering::SeqCst),
			json!({}),
			closed("prove_admission", &["isolation evidence mismatch"]),
		),
		(
			|cluster| cluster.lose_guard.store(true, Ordering::SeqCst),
			json!({}),
			closed(
				"prove_admission",
				&[
					"sandbox stop unconfirmed",
					"after: no ready node guard on node test",
				],
			),
		),
		(
			|cluster| cluster.fail_image_probe.store(true, Ordering::SeqCst),
			probed("imageVolume"),
			closed(
				"resolve_image_source",
				&["Kubernetes ImageVolume probe failed: the probe Pod is Failed"],
			),
		),
		(
			|cluster| cluster.fail_image_probe.store(true, Ordering::SeqCst),
			probed("auto"),
			(
				true,
				vec![
					"using the node cache".into(),
					"the probe Pod is Failed".into(),
				],
			),
		),
	];
	for (fault, overrides, (verified, found)) in cases {
		let logs = Logs::default();
		let captured = logs.clone();
		let _subscriber = tracing::subscriber::set_default(
			tracing_subscriber::fmt()
				.with_ansi(false)
				.with_writer(move || captured.clone())
				.finish(),
		);
		let root = tempfile::tempdir().unwrap();
		let mut cluster = Cluster::default();
		fault(&mut cluster);
		let server = Server::start_with(&cluster, root.path(), overrides).await;
		assert_eq!(
			server.call("/v3/health", None).await["verified"],
			verified,
			"{found:?}"
		);
		let log = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
		assert!(
			log.lines()
				.any(|line| found.iter().all(|part| line.contains(part.as_str()))),
			"no line with {found:?}:\n{log}"
		);
	}
}

#[tokio::test]
async fn incompatible_live_peer_refuses_new_work() {
	for peer in ["aidash-sandbox-tools", "aidash-node-guard"] {
		let root = tempfile::tempdir().unwrap();
		let mut cluster = Cluster::default();
		cluster.incompatible_peer = Some(peer);
		let server = Server::start(&cluster, root.path()).await;
		for version in ["v1", "v3"] {
			assert_eq!(
				server.call(&format!("/{version}/health"), None).await["verified"],
				false
			);
		}
		let status = server
			.exchange(
				"/v2/journal-eval/sessions",
				Some(&json!({"profile":"journal_eval","run_id":Uuid::new_v4()})),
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
fn terminal_response_fixtures_preserve_wire_fields() {
	let cases = responses();
	let results: Vec<_> = cases
		.iter()
		.filter(|case| case["path"].as_str().unwrap().ends_with("/commands/result"))
		.collect();
	assert!(!results.is_empty());
	for case in results {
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

#[tokio::test]
async fn document_cancel_intent_before_submit_and_restart() {
	use aidash_runner_protocol::isolated::{
		CancelDocumentJob, DocumentAck, DocumentJob, DocumentOperation, DocumentPath,
		DocumentProfile, ExtractAction, ExtractMode, InputChunk, IsolatedInput,
	};
	use base64::{Engine, engine::general_purpose::STANDARD};
	use sha2::{Digest, Sha256};
	use std::num::NonZeroU32;

	let root = tempfile::tempdir().unwrap();
	let cluster = Cluster::default();
	let server = Server::start(&cluster, root.path()).await;
	let health = server.call("/v1/health", None).await;
	let instance: Uuid = health["instance"].as_str().unwrap().parse().unwrap();

	let op = Uuid::new_v4();
	let payload = b"committed document bytes";
	let digest = hex::encode(Sha256::digest(payload));
	let committed_job = DocumentJob {
		profile: DocumentProfile::Document,
		operation_id: op,
		usage_tenant: String::new(),
		operation: DocumentOperation::Extract {
			mode: ExtractMode::Action(ExtractAction::Count),
		},
		input: IsolatedInput {
			path: DocumentPath::Original,
			size: payload.len() as u64,
			digest: digest.clone(),
		},
		chunk: None,
		seconds: NonZeroU32::new(30).unwrap(),
		output_bytes: NonZeroU32::new(1024).unwrap(),
		disk_bytes: NonZeroU32::new(2048).unwrap(),
		release_on_ack: false,
	};
	let cancel_path = format!("/v2/document-jobs/{op}/cancel");

	// The Server reads this code as an absent job (#2197).
	let absent = refusal("document_job_unknown");
	assert_eq!(
		server.exchange(&cancel_path, Some(&json!({}))).await,
		(404, absent.clone())
	);
	assert_eq!(
		server
			.exchange(&format!("/v2/document-jobs/{op}"), None)
			.await,
		(404, absent.clone())
	);
	// Wrong Runner instance is rejected with 404 and records nothing.
	let wrong_instance = CancelDocumentJob {
		instance: Uuid::new_v4(),
		job: committed_job.clone(),
	};
	assert_eq!(
		server
			.exchange(
				&cancel_path,
				Some(&serde_json::to_value(&wrong_instance).unwrap())
			)
			.await,
		(404, absent)
	);
	assert!(
		!root
			.path()
			.join("isolated")
			.join(format!("document-{op}.json"))
			.exists()
	);

	// Correct instance + exact intent persists a confirmed cancelled fence.
	let cancel_req = CancelDocumentJob {
		instance,
		job: committed_job.clone(),
	};
	let (status, receipt) = server
		.exchange(
			&cancel_path,
			Some(&serde_json::to_value(&cancel_req).unwrap()),
		)
		.await;
	assert_eq!(status, 200);
	assert_eq!(receipt["status"], "cancelled");
	assert_eq!(receipt["termination_confirmed"], true);
	let result_digest = receipt["result_digest"].as_str().unwrap().to_owned();

	// Wrong manifest on cancel is rejected with 409 without side effects.
	let mut wrong_manifest = cancel_req.clone();
	wrong_manifest.job.seconds = NonZeroU32::new(45).unwrap();
	assert_eq!(
		server
			.exchange(
				&cancel_path,
				Some(&serde_json::to_value(&wrong_manifest).unwrap())
			)
			.await
			.0,
		409
	);

	// Restart the Runner controller over the same journal root.
	server.shutdown().await;
	let restarted = Server::start(&cluster, root.path()).await;
	let mut delayed = committed_job.clone();
	delayed.usage_tenant = "tenant-a".into();
	delayed.chunk = Some(InputChunk {
		offset: 0,
		data: STANDARD.encode(payload),
	});
	// Delayed submission of the same intent after restart returns the cancelled receipt and never starts.
	let (delayed_status, delayed_receipt) = restarted
		.exchange(
			"/v2/document-jobs",
			Some(&serde_json::to_value(&delayed).unwrap()),
		)
		.await;
	assert_eq!(delayed_status, 200);
	assert_eq!(delayed_receipt, receipt);
	assert!(
		!cluster
			.commands
			.lock()
			.unwrap()
			.iter()
			.flatten()
			.any(|v| v.contains("extract.py"))
	);

	// Delayed submission with a different manifest conflicts (409).
	let mut bad_delayed = delayed.clone();
	bad_delayed.seconds = NonZeroU32::new(90).unwrap();
	assert_eq!(
		restarted
			.exchange(
				"/v2/document-jobs",
				Some(&serde_json::to_value(&bad_delayed).unwrap())
			)
			.await
			.0,
		409
	);

	// ACK succeeds idempotently on the refused Reference record.
	let ack = DocumentAck { result_digest };
	let ack_path = format!("/v2/document-jobs/{op}/ack");
	assert_eq!(
		restarted
			.call(&ack_path, Some(&serde_json::to_value(&ack).unwrap()))
			.await["acknowledged"],
		true
	);
	assert_eq!(
		restarted
			.call(&ack_path, Some(&serde_json::to_value(&ack).unwrap()))
			.await["acknowledged"],
		true
	);
}

#[tokio::test]
async fn legacy_document_journal_survives_startup_and_refuses_all_endpoints_as_unavailable() {
	let root = tempfile::tempdir().unwrap();
	let collision = refusal_case("document_job_legacy");
	let path = collision["path"].as_str().unwrap();
	let legacy_op = Uuid::parse_str(path.rsplit('/').next().unwrap()).unwrap();
	let legacy_path = root.path().join(format!("{legacy_op}.json"));
	let legacy_bytes = format!(
		"{{\"operation_id\":\"{legacy_op}\",\"status\":\"running\",\"termination_confirmed\":false}}\n"
	);
	fs::write(&legacy_path, &legacy_bytes).unwrap();

	let cluster = Cluster::default();
	let server =
		Server::start_with(&cluster, root.path(), json!({"disk_limit_percent": 100})).await;
	let health = server.call("/v1/health", None).await;
	assert_eq!(health["verified"], true);
	assert_eq!(fs::read_to_string(&legacy_path).unwrap(), legacy_bytes);

	let unavailable = |status: u16, body: &Value, label: &str| {
		assert_eq!(status, 503, "{label}: {body}");
		assert_eq!(body["code"], "pod_unavailable", "{label}: {body}");
	};
	let (status, body) = server
		.exchange(&format!("/v2/document-jobs/{legacy_op}"), None)
		.await;
	unavailable(status, &body, "lookup");
	let (status, body) = server
		.exchange(
			&format!("/v2/document-jobs/{legacy_op}/cancel"),
			Some(&json!({})),
		)
		.await;
	unavailable(status, &body, "cancel");
	let (status, body) = server
		.exchange(
			"/v2/document-jobs",
			Some(&extraction(legacy_op, b"colliding document")),
		)
		.await;
	unavailable(status, &body, "submit");
	let (status, body) = server
		.exchange(
			&format!("/v2/document-jobs/{legacy_op}/ack"),
			Some(&json!({"result_digest": "proof"})),
		)
		.await;
	unavailable(status, &body, "ack");
	let (status, body) = server
		.exchange(
			&format!("/v2/document-jobs/{legacy_op}/files/extracted.txt?offset=0"),
			None,
		)
		.await;
	unavailable(status, &body, "output");

	assert_eq!(fs::read_to_string(&legacy_path).unwrap(), legacy_bytes);
	assert!(
		!root
			.path()
			.join("isolated")
			.join(format!("document-{legacy_op}.json"))
			.exists()
	);

	// An unrelated new Document starts and completes cleanly despite the legacy record.
	let fresh_op = Uuid::new_v4();
	let (fresh_status, fresh_receipt) = server
		.exchange(
			"/v2/document-jobs",
			Some(&extraction(fresh_op, b"fresh document")),
		)
		.await;
	assert_eq!(fresh_status, 200, "{fresh_receipt}");
	assert_eq!(fresh_receipt["operation_id"], json!(fresh_op));

	// Restarting over the same journal keeps the legacy bytes intact and still refuses as unavailable.
	server.shutdown().await;
	let restarted =
		Server::start_with(&cluster, root.path(), json!({"disk_limit_percent": 100})).await;
	assert_eq!(fs::read_to_string(&legacy_path).unwrap(), legacy_bytes);
	let (status, body) = restarted
		.exchange(&format!("/v2/document-jobs/{legacy_op}"), None)
		.await;
	unavailable(status, &body, "lookup-after-restart");
	assert_eq!(
		(json!(status), body),
		(collision["status"].clone(), collision["body"].clone())
	);

	// Only after reconciliation can the same lookup prove absence.
	fs::remove_file(&legacy_path).unwrap();
	let absent = refusal_case("document_job_unknown");
	assert_eq!(absent["path"], path);
	let (status, body) = restarted.exchange(path, None).await;
	assert_eq!(
		(json!(status), body),
		(absent["status"].clone(), absent["body"].clone())
	);
}

/// A 630-page book gets 120 s and 30 s for each page, and its extraction may use
/// all of it.
#[tokio::test]
async fn a_long_document_extraction_keeps_its_own_time() {
	use base64::{Engine as _, engine::general_purpose::STANDARD};
	use sha2::{Digest as _, Sha256};

	let root = tempfile::tempdir().unwrap();
	let cluster = Cluster::default();
	let server = Server::start(&cluster, root.path()).await;
	let original = b"a long book";
	let receipt = server
		.call(
			"/v2/document-jobs",
			Some(&json!({
				"profile": "document",
				"operation_id": Uuid::new_v4(),
				"usage_tenant": "tenant-a",
				"operation": {"kind": "extract", "mode": 18_990},
				"input": {
					"path": "original",
					"size": original.len(),
					"digest": hex::encode(Sha256::digest(original)),
				},
				"chunk": {"offset": 0, "data": STANDARD.encode(original)},
				"seconds": 19_020,
				"output_bytes": 1024,
				"disk_bytes": 2048,
			})),
		)
		.await;
	assert_eq!(receipt["status"], "completed");
	let commands = cluster.commands.lock().unwrap();
	let extraction = commands
		.iter()
		.position(|command| command.iter().any(|part| part.contains("extract.py")))
		.unwrap();
	assert_eq!(
		cluster.deadlines.lock().unwrap()[extraction],
		std::time::Duration::from_secs(19_020)
	);
}

#[tokio::test]
async fn document_release_on_ack_one_shot_vs_reference() {
	use aidash_runner_protocol::isolated::{
		DocumentAck, DocumentJob, DocumentOperation, DocumentPath, DocumentProfile, ExtractAction,
		ExtractMode, InputChunk, IsolatedInput,
	};
	use base64::{Engine, engine::general_purpose::STANDARD};
	use sha2::{Digest, Sha256};
	use std::num::NonZeroU32;

	let root = tempfile::tempdir().unwrap();
	let cluster = Cluster::default();
	let server = Server::start(&cluster, root.path()).await;
	let payload = b"sample-doc";
	let digest = hex::encode(Sha256::digest(payload));

	let make_job = |op: Uuid, release_on_ack: bool| DocumentJob {
		profile: DocumentProfile::Document,
		operation_id: op,
		usage_tenant: "tenant-a".into(),
		operation: DocumentOperation::Extract {
			mode: ExtractMode::Action(ExtractAction::Count),
		},
		input: IsolatedInput {
			path: DocumentPath::Original,
			size: payload.len() as u64,
			digest: digest.clone(),
		},
		chunk: Some(InputChunk {
			offset: 0,
			data: STANDARD.encode(payload),
		}),
		seconds: NonZeroU32::new(30).unwrap(),
		output_bytes: NonZeroU32::new(1024).unwrap(),
		disk_bytes: NonZeroU32::new(2048).unwrap(),
		release_on_ack,
	};

	// One-shot job (`release_on_ack: true`) removes its record on ACK.
	let one_shot_op = Uuid::new_v4();
	let one_shot_receipt = server
		.call(
			"/v2/document-jobs",
			Some(&serde_json::to_value(make_job(one_shot_op, true)).unwrap()),
		)
		.await;
	assert_eq!(one_shot_receipt["status"], "completed");
	let one_shot_ack = DocumentAck {
		result_digest: one_shot_receipt["result_digest"].as_str().unwrap().into(),
	};
	assert_eq!(
		server
			.call(
				&format!("/v2/document-jobs/{one_shot_op}/ack"),
				Some(&serde_json::to_value(&one_shot_ack).unwrap()),
			)
			.await["acknowledged"],
		true
	);
	assert!(
		!root
			.path()
			.join("isolated")
			.join(format!("document-{one_shot_op}.json"))
			.exists()
	);

	// Reference job (`release_on_ack: false`) retains its record for retried ACKs.
	let ref_op = Uuid::new_v4();
	let ref_receipt = server
		.call(
			"/v2/document-jobs",
			Some(&serde_json::to_value(make_job(ref_op, false)).unwrap()),
		)
		.await;
	assert_eq!(ref_receipt["status"], "completed");
	let ref_ack = DocumentAck {
		result_digest: ref_receipt["result_digest"].as_str().unwrap().into(),
	};
	let ref_ack_path = format!("/v2/document-jobs/{ref_op}/ack");
	assert_eq!(
		server
			.call(
				&ref_ack_path,
				Some(&serde_json::to_value(&ref_ack).unwrap())
			)
			.await["acknowledged"],
		true
	);
	assert_eq!(
		server
			.call(
				&ref_ack_path,
				Some(&serde_json::to_value(&ref_ack).unwrap())
			)
			.await["acknowledged"],
		true
	);
	assert!(
		root.path()
			.join("isolated")
			.join(format!("document-{ref_op}.json"))
			.exists()
	);
}

#[tokio::test]
async fn document_staging_budget_allows_large_original_and_refuses_overflow_chunk() {
	use aidash_runner_protocol::isolated::{
		DocumentJob, DocumentOperation, DocumentPath, DocumentProfile, ExtractAction, ExtractMode,
		InputChunk, IsolatedInput,
	};
	use base64::{Engine, engine::general_purpose::STANDARD};
	use sha2::{Digest, Sha256};
	use std::num::NonZeroU32;

	let root = tempfile::tempdir().unwrap();
	let cluster = Cluster::default();
	// Worker writable quota (`working_bytes`) is 4096, while staging budget is 10000.
	let config = |limit: u64| json!({"staging_bytes": 10000, "disk_limit_percent": limit});
	let server = Server::start_with(&cluster, root.path(), config(100)).await;

	// Original larger than `disk_bytes` (6000 > 2048) succeeds when staging volume holds it.
	let large_payload = vec![b'A'; 6000];
	let large_op = Uuid::new_v4();
	let large_job = DocumentJob {
		profile: DocumentProfile::Document,
		operation_id: large_op,
		usage_tenant: "tenant-a".into(),
		operation: DocumentOperation::Extract {
			mode: ExtractMode::Action(ExtractAction::Count),
		},
		input: IsolatedInput {
			path: DocumentPath::Original,
			size: large_payload.len() as u64,
			digest: hex::encode(Sha256::digest(&large_payload)),
		},
		chunk: Some(InputChunk {
			offset: 0,
			data: STANDARD.encode(&large_payload),
		}),
		seconds: NonZeroU32::new(30).unwrap(),
		output_bytes: NonZeroU32::new(1024).unwrap(),
		disk_bytes: NonZeroU32::new(2048).unwrap(),
		release_on_ack: true,
	};
	let (status, receipt) = server
		.exchange(
			"/v2/document-jobs",
			Some(&serde_json::to_value(&large_job).unwrap()),
		)
		.await;
	assert_eq!(status, 200);
	assert_eq!(receipt["status"], "completed");

	// Start two staged uploads that initially fit the shared budget.
	let op_a = Uuid::new_v4();
	let payload_a = vec![b'B'; 7000];
	let job_a = DocumentJob {
		profile: DocumentProfile::Document,
		operation_id: op_a,
		usage_tenant: "tenant-a".into(),
		operation: DocumentOperation::Extract {
			mode: ExtractMode::Action(ExtractAction::Count),
		},
		input: IsolatedInput {
			path: DocumentPath::Original,
			size: payload_a.len() as u64,
			digest: hex::encode(Sha256::digest(&payload_a)),
		},
		chunk: Some(InputChunk {
			offset: 0,
			data: STANDARD.encode(&payload_a[..6000]),
		}),
		seconds: NonZeroU32::new(30).unwrap(),
		output_bytes: NonZeroU32::new(1024).unwrap(),
		disk_bytes: NonZeroU32::new(2048).unwrap(),
		release_on_ack: true,
	};
	assert_eq!(
		server
			.exchange(
				"/v2/document-jobs",
				Some(&serde_json::to_value(&job_a).unwrap()),
			)
			.await
			.0,
		200
	);

	let op_b = Uuid::new_v4();
	let payload_b = vec![b'C'; 4000];
	let mut job_b = DocumentJob {
		profile: DocumentProfile::Document,
		operation_id: op_b,
		usage_tenant: "tenant-a".into(),
		operation: DocumentOperation::Extract {
			mode: ExtractMode::Action(ExtractAction::Count),
		},
		input: IsolatedInput {
			path: DocumentPath::Original,
			size: payload_b.len() as u64,
			digest: hex::encode(Sha256::digest(&payload_b)),
		},
		chunk: Some(InputChunk {
			offset: 0,
			data: STANDARD.encode(&payload_b[..2000]),
		}),
		seconds: NonZeroU32::new(30).unwrap(),
		output_bytes: NonZeroU32::new(1024).unwrap(),
		disk_bytes: NonZeroU32::new(2048).unwrap(),
		release_on_ack: true,
	};
	assert_eq!(
		server
			.exchange(
				"/v2/document-jobs",
				Some(&serde_json::to_value(&job_b).unwrap()),
			)
			.await
			.0,
		200
	);
	// Now occupy another 500 bytes in op_a so total staged = 8500; op_b's final 2000-byte chunk
	// must be rejected with 507 without growing op_b's input file past 2000 bytes.
	let mut job_a_part2 = job_a.clone();
	job_a_part2.chunk = Some(InputChunk {
		offset: 6000,
		data: STANDARD.encode(&payload_a[6000..6500]),
	});
	assert_eq!(
		server
			.exchange(
				"/v2/document-jobs",
				Some(&serde_json::to_value(&job_a_part2).unwrap()),
			)
			.await
			.0,
		200
	);
	job_b.chunk = Some(InputChunk {
		offset: 2000,
		data: STANDARD.encode(&payload_b[2000..]),
	});
	let (overflow_status, overflow) = server
		.exchange(
			"/v2/document-jobs",
			Some(&serde_json::to_value(&job_b).unwrap()),
		)
		.await;
	assert_eq!(overflow_status, 507);
	// The code of a full volume, never that of an invalid request (#2189).
	let mut full = refusal("document_disk_full");
	let volume = root.path().join("isolated").display().to_string();
	full["message"] = json!(full["message"].as_str().unwrap().replace("/state", &volume));
	assert_eq!(overflow, full);
	let staged_b_len = fs::metadata(root.path().join("isolated").join(format!("{op_b}.input")))
		.unwrap()
		.len();
	assert_eq!(staged_b_len, 2000);
	// Release the competing input and resend exactly the refused chunk.
	let cancelled = server
		.call(
			&format!("/v2/document-jobs/{op_a}/cancel"),
			Some(&json!({})),
		)
		.await;
	assert_eq!(cancelled["termination_confirmed"], true);
	let body = serde_json::to_value(&job_b).unwrap();

	// The chunk now fits the byte budget. Move the usage threshold across the
	// actual journal mount's usage without filling the machine running the test.
	server.shutdown().await;
	let full = Server::start_with(&cluster, root.path(), config(0)).await;
	let (status, refusal) = full.exchange("/v2/document-jobs", Some(&body)).await;
	assert_eq!(status, 507);
	assert_eq!(refusal["code"], "runner_disk_full");
	let reason = refusal["message"].as_str().unwrap();
	assert!(
		reason.contains(&volume) && reason.contains("limit 0%"),
		"{reason}"
	);
	assert!(
		reason.contains("2000 bytes") && reason.contains("available"),
		"{reason}"
	);
	assert_eq!(
		fs::read(root.path().join("isolated").join(format!("{op_b}.input"))).unwrap(),
		&payload_b[..2000]
	);
	full.shutdown().await;

	let server = Server::start_with(&cluster, root.path(), config(100)).await;
	let completed = server.call("/v2/document-jobs", Some(&body)).await;
	assert_eq!(completed["status"], "completed");
	assert_eq!(
		server.call("/v2/document-jobs", Some(&body)).await,
		completed
	);
	assert_eq!(
		cluster
			.created
			.lock()
			.unwrap()
			.iter()
			.filter(|pod| pod["metadata"]["name"] == format!("operation-{op_b}"))
			.count(),
		1
	);
}

/// Work the Runner has no record of is told apart from a route it does not
/// serve. The server's client is tested with the same examples (#2197).
#[tokio::test]
async fn work_without_a_record_is_refused_as_the_shared_examples_say() {
	let root = tempfile::tempdir().unwrap();
	let server = Server::start(&Cluster::default(), root.path()).await;
	for (name, body) in [
		("document_job_unknown", None),
		("document_job_cancel_unknown", Some(json!({}))),
		(
			"document_job_ack_unknown",
			Some(json!({"result_digest": "a".repeat(64)})),
		),
		(
			"journal_session_unknown",
			Some(json!({"run_id": Uuid::new_v4(), "instance": Uuid::new_v4()})),
		),
		("external_agent_job_unknown", None),
		("route_unknown", None),
	] {
		let case = refusal_case(name);
		let path = case["path"].as_str().unwrap();
		let (status, reply) = server.exchange(path, body.as_ref()).await;
		assert_eq!(
			(json!(status), &reply),
			(case["status"].clone(), &case["body"]),
			"{name}"
		);
	}
}

#[tokio::test]
async fn journal_stop_interrupts_inflight_query_without_blocking() {
	use base64::{Engine, engine::general_purpose::STANDARD};
	use sha2::{Digest, Sha256};

	let root = tempfile::tempdir().unwrap();
	let cluster = Cluster::default();
	let hold = Arc::new(Hold::default());
	*cluster.hold_journal.lock().unwrap() = Some(hold.clone());
	let server = Server::start(&cluster, root.path()).await;

	let run_id = Uuid::new_v4();
	let session = server
		.call(
			"/v2/journal-eval/sessions",
			Some(&json!({"profile": "journal_eval", "run_id": run_id})),
		)
		.await;
	let sid = session["session_id"].as_str().unwrap().to_owned();
	let instance = session["instance"].as_str().unwrap().to_owned();

	let op = Uuid::new_v4();
	let input = b"{}\n";
	let query_body = json!({
		"profile": "journal_eval",
		"run_id": run_id,
		"instance": instance,
		"operation_id": op,
		"usage_tenant": "tenant-a",
		"epoch": 1,
		"seconds": 300,
		"code": "print(len(journal()))",
		"input": {
			"path": "journal.jsonl",
			"size": input.len(),
			"digest": hex::encode(Sha256::digest(input)),
		},
		"chunk": {"offset": 0, "data": STANDARD.encode(input)},
	});

	// The Server keeps using a session only while it reads `live`.
	let session = format!("/v2/journal-eval/sessions/{sid}");
	assert_eq!(server.call(&session, None).await["live"], true);
	let query = server
		.send(&format!("{session}/query"), Some(&query_body))
		.await;
	hold.entered().await;

	// `/stop` must complete promptly WITHOUT waiting for the blocked query execution!
	let stop_reply = timeout(
		Duration::from_secs(5),
		server.call(
			&format!("/v2/journal-eval/sessions/{sid}/stop"),
			Some(&json!({"run_id": run_id, "instance": instance})),
		),
	)
	.await
	.expect("journal /stop blocked behind in-flight /query");
	assert_eq!(stop_reply["termination_confirmed"], true);

	assert_eq!(server.call(&session, None).await["live"], false);
	hold.release();
	let (status, receipt) = answered(query).await;
	assert_eq!((status, &receipt["status"]), (200, &json!("cancelled")));
}

#[tokio::test]
async fn preview_stop_before_start_durably_refuses_delayed_start() {
	let root = tempfile::tempdir().unwrap();
	let cluster = Cluster::default();
	let server = Server::start(&cluster, root.path()).await;
	let ensure = request("pod_ensure");
	server
		.call(ensure["path"].as_str().unwrap(), Some(&ensure["body"]))
		.await;
	let preview_start = request("preview_start");
	let op = Uuid::new_v4().to_string();
	let stop_path = preview_start["path"]
		.as_str()
		.unwrap()
		.replace("/previews/start", "/previews/stop");
	let mut stop_body = preview_start["body"].clone();
	stop_body["operation_id"] = json!(op);
	// Stopping a preview before its start arrives must persist a durable refused record.
	let (stop_status, stop_reply) = server.exchange(&stop_path, Some(&stop_body)).await;
	assert_eq!(stop_status, 200);
	assert_eq!(stop_reply["status"], "cancelled");
	assert_eq!(stop_reply["outcome"], "not_started");

	// A delayed `/previews/start` for that same operation_id must be refused.
	let mut start_body = preview_start["body"].clone();
	start_body["operation_id"] = json!(op);
	let (start_status, start_reply) = server
		.exchange(preview_start["path"].as_str().unwrap(), Some(&start_body))
		.await;
	assert_eq!(start_status, 409);
	assert_eq!(start_reply["code"], "command_refused");
}

#[tokio::test]
async fn task_pod_observations_reports_snapshot_generations_and_pod_gone() {
	let root = tempfile::tempdir().unwrap();
	let cluster = Cluster::default();
	let server = Server::start(&cluster, root.path()).await;
	let ensure = request("pod_ensure");
	let ensured = server
		.call(ensure["path"].as_str().unwrap(), Some(&ensure["body"]))
		.await;
	let pod_name = ensured["pod"].as_str().unwrap();
	let claim_uid = json!(
		cluster
			.claim(ensured["claim"].as_str().unwrap())
			.unwrap()
			.metadata
			.uid
	);
	let uid = json!(cluster.pod(pod_name).unwrap().metadata.uid);
	let placement = &ensure["body"]["placement"];
	let since = |boot: &Value, next: &Value| {
		format!(
			"/v3/task-pods/observations?boot={}&after={next}",
			boot.as_str().unwrap()
		)
	};

	let lease = root
		.path()
		.join("task-pods")
		.join(placement["pod_id"].as_str().unwrap())
		.join(format!("lease-{}.json", placement["pod_generation"]));
	assert!(lease.is_file());
	fs::write(&lease, "1").unwrap();
	let first = server
		.call(&since(&json!(Uuid::nil()), &json!(0)), None)
		.await;
	assert_eq!(
		fs::read_to_string(&lease).unwrap(),
		"1",
		"observation renewed a dead lease"
	);
	assert_eq!(first["complete"], true);
	assert!(first["observed_at"].is_i64() && first["settled_at"].is_i64());
	assert_eq!(first["observations"], json!([]));
	assert_eq!(first["snapshot"]["nodes"][0]["name"], "test");
	let volumes = first["snapshot"]["volumes"].as_array().unwrap();
	assert_eq!(volumes.len(), 1);
	assert_eq!(volumes[0]["task_layer_id"], placement["layer_id"]);
	assert_eq!(volumes[0]["claim_uid"], claim_uid);
	assert_eq!(volumes[0]["bytes"], placement["capacity"]["storage_bytes"]);
	let pods = first["snapshot"]["pods"].as_array().unwrap();
	assert_eq!(pods.len(), 1);
	assert_eq!(pods[0]["pod_id"], placement["pod_id"]);
	assert_eq!(pods[0]["task_layer_id"], placement["layer_id"]);
	assert_eq!(pods[0]["pod_generation"], placement["pod_generation"]);
	assert_eq!(pods[0]["task_generation"], placement["task_generation"]);
	assert_eq!(pods[0]["uid"], uid);
	assert_eq!(pods[0]["claim_uid"], claim_uid);
	assert_eq!(pods[0]["node"], "test");
	assert_eq!(pods[0]["ready"], true);
	assert_eq!(pods[0]["base"]["pod_uid"], uid);
	assert_eq!(pods[0]["base"]["compatible"], true);
	assert_eq!(pods[0]["base"]["update_pending"], false);

	// A restart lists the same Pod again under a new boot. A newer base is a
	// fact the Runner reports; the server starts and keeps its deadline (ADR 0235).
	server.shutdown().await;
	let helper = format!("base@sha256:{}", "f".repeat(64));
	let newer = json!({"helper_image": helper, "pod_image": helper});
	let restarted = Server::start_with(&cluster, root.path(), newer).await;
	let second = restarted
		.call(&since(&first["boot"], &first["next"]), None)
		.await;
	assert_ne!(second["boot"], first["boot"]);
	assert_eq!(second["complete"], true);
	assert_eq!(second["observations"], json!([]));
	let relisted = &second["snapshot"]["pods"][0];
	for key in [
		"pod_id",
		"pod_generation",
		"task_generation",
		"uid",
		"claim_uid",
	] {
		assert_eq!(relisted[key], pods[0][key], "{key}");
	}
	assert_eq!(relisted["base"]["update_pending"], true);
	assert_eq!(
		relisted["base"]["base_digest"],
		pods[0]["base"]["base_digest"]
	);
	for key in ["first_update_detected_at", "update_deadline"] {
		assert!(relisted["base"][key].is_null(), "{key}");
	}

	// The end of the Pod is an event that names its UID and generations, and
	// Kubernetes garbage-collects its Pod-owned ephemeral claim (ADR 0278).
	cluster.evict(pod_name);
	let third = restarted
		.call(&since(&second["boot"], &second["next"]), None)
		.await;
	assert_eq!(third["snapshot"]["pods"], json!([]));
	assert_eq!(third["snapshot"]["volumes"], json!([]));
	let events = third["observations"].as_array().unwrap();
	assert_eq!(events.len(), 1, "{events:?}");
	assert_eq!(events[0]["kind"], "pod_gone");
	assert_eq!(events[0]["pod_id"], placement["pod_id"]);
	assert_eq!(events[0]["pod_generation"], placement["pod_generation"]);
	assert_eq!(events[0]["task_generation"], placement["task_generation"]);
	assert_eq!(events[0]["uid"], uid);
	assert_eq!(events[0]["reason"], "lost");
	// It is sent once per cursor, and again to a reader that starts over.
	let after = restarted
		.call(&since(&third["boot"], &third["next"]), None)
		.await;
	assert_eq!(after["observations"], json!([]));
	let over = restarted
		.call(&since(&json!(Uuid::nil()), &third["next"]), None)
		.await;
	assert_eq!(over["observations"], third["observations"]);
}

/// The server reads absence from a complete snapshot: a Node, a Pod or a claim
/// it does not list is gone. A failed list must therefore answer no snapshot.
#[tokio::test]
async fn task_pod_observations_refuse_a_snapshot_kubernetes_did_not_complete() {
	let root = tempfile::tempdir().unwrap();
	let cluster = Cluster::default();
	let server = Server::start(&cluster, root.path()).await;
	let ensure = request("pod_ensure");
	server
		.call(ensure["path"].as_str().unwrap(), Some(&ensure["body"]))
		.await;
	let path = "/v3/task-pods/observations";
	for kind in ["nodes", "pods", "claims"] {
		*cluster.fail_read.lock().unwrap() = Some(kind);
		let (status, refusal) = server.exchange(path, None).await;
		assert_eq!(status, 503, "{kind}: {refusal}");
		assert_eq!(refusal["code"], "pod_unavailable", "{kind}");
		assert!(refusal.get("complete").is_none(), "{kind}: {refusal}");
		assert!(!refusal.to_string().contains("node_gone"), "{kind}");
	}
	*cluster.fail_read.lock().unwrap() = None;
	let poll = server.call(path, None).await;
	assert_eq!(poll["complete"], true);
	assert_eq!(poll["snapshot"]["nodes"][0]["name"], "test");
	assert_eq!(poll["snapshot"]["pods"].as_array().unwrap().len(), 1);
	assert_eq!(poll["observations"], json!([]));
}
