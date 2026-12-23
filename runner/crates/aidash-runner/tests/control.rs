//! Exercise the public listener and the production controller with only Kubernetes replaced.
#[path = "control/kube.rs"]
mod cluster;
#[path = "control/external.rs"]
mod external;
use aidash_runner::{Auth, Controller, kube_transport::KubeTransport as _, serve};
use aidash_runner_protocol::{CommandResult, control::Refusal};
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
/// The first recorded server request whose path ends with `route`.
fn request(route: &str) -> Value {
	requests()
		.into_iter()
		.find(|case| case["path"].as_str().unwrap().ends_with(route))
		.unwrap_or_else(|| panic!("no recorded request for {route}"))
}
fn path(case: &Value) -> &str {
	case["path"].as_str().unwrap()
}
fn responses() -> Vec<Value> {
	serde_json::from_str(include_str!("../../../fixtures/runner-responses.json")).unwrap()
}
fn wire(case: &Value) -> Value {
	serde_json::from_str(case["wire"].as_str().unwrap()).unwrap()
}

/// A journal whose Runner instance and one finished allocation are recorded.
fn seed_allocation(root: &Path) -> Value {
	let page = wire(&responses()[4]);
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
/// The storage pool that the Runner derives for a volume of the test cluster.
fn pool_id() -> String {
	use sha2::{Digest, Sha256};
	let descriptor = json!({
		"attributes": {},
		"driver": "pd.csi.storage.gke.io",
		"storage_class": "csi",
		"topology": [],
	});
	let digest = &hex::encode(Sha256::digest(
		aidash_runner_protocol::canonical::canonical_json(&descriptor, true),
	))[..16];
	format!("csi:pd.csi.storage.gke.io:cluster:{digest}")
}

struct Server(
	SocketAddr,
	tokio::task::JoinHandle<anyhow::Result<()>>,
	Arc<Controller>,
);
impl Drop for Server {
	fn drop(&mut self) {
		self.1.abort();
	}
}
impl Server {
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
		let image = requests()[0]["body"]["image"].clone();
		let mut cfg = json!({"runtime_class":"runsc","image":"runner","maximum_seconds":60,"node_guard":{"namespace":"guard","selector":"app=node-guard"},
        "cpu":2,"host_tasks":512,"processes":128,"memory_bytes":2147483648_u64,"working_bytes":4096,"temporary_bytes":4096,
        "namespace":"sandbox","preview_port":8080,"handover_port":8080,"proxy_endpoint":"http://192.0.2.20:3128","pod_image":image,"helper_image":image,
        "storage_class":"csi","proxy_namespace":"app","proxy_selector":{"app":"proxy"},"preview_namespace":"app","preview_selector":{"app":"preview"},"resolved_image_source":"imageVolume",
        "external_agent_jobs":{"image":image,"storage_class":"csi","proxy_ip":"192.0.2.20","proxy_port":3128}});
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
		let controller = Controller::new(Arc::new(cluster.clone()), root.into(), cfg);
		let controller = Arc::new(adjust(controller));
		// A stopped server releases the journal when its last task ends.
		timeout(Duration::from_secs(5), async {
			while controller.initialize().await.is_err() {
				tokio::time::sleep(Duration::from_millis(20)).await;
			}
		})
		.await
		.expect("the Runner journal stays locked");
		let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
		let addr = listener.local_addr().unwrap();
		Self(
			addr,
			tokio::spawn(serve(listener, Auth::Loopback, controller.clone())),
			controller,
		)
	}
	async fn exchange(&self, path: &str, body: Option<&Value>) -> (u16, Value) {
		self.exchange_within(Duration::from_secs(10), path, body)
			.await
	}
	async fn exchange_within(
		&self,
		limit: Duration,
		path: &str,
		body: Option<&Value>,
	) -> (u16, Value) {
		let method = if body.is_some() { "POST" } else { "GET" };
		let data = body.map(Value::to_string).unwrap_or_default();
		let mut conn = TcpStream::connect(self.0).await.unwrap();
		let request = format!(
			"{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{data}",
			data.len()
		);
		conn.write_all(request.as_bytes()).await.unwrap();
		let mut raw = String::new();
		timeout(limit, conn.read_to_string(&mut raw))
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
	async fn exchange_raw(&self, path: &str, body: Option<&Value>) -> (u16, String, Vec<u8>) {
		let method = if body.is_some() { "POST" } else { "GET" };
		let data = body.map(Value::to_string).unwrap_or_default();
		let mut conn = TcpStream::connect(self.0).await.unwrap();
		let request = format!(
			"{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{data}",
			data.len()
		);
		conn.write_all(request.as_bytes()).await.unwrap();
		let mut raw = Vec::new();
		timeout(Duration::from_secs(10), conn.read_to_end(&mut raw))
			.await
			.unwrap_or_else(|_| panic!("timeout on {path}"))
			.unwrap();
		let split = raw
			.windows(4)
			.position(|w| w == b"\r\n\r\n")
			.expect("HTTP response separator");
		let head = String::from_utf8_lossy(&raw[..split]).into_owned();
		let status = head.split_whitespace().nth(1).unwrap().parse().unwrap();
		let content_type = head
			.lines()
			.find_map(|l| {
				let (k, v) = l.split_once(':')?;
				k.eq_ignore_ascii_case("content-type")
					.then(|| v.trim().to_owned())
			})
			.unwrap_or_default();
		let chunked = head.lines().any(|l| {
			l.split_once(':').is_some_and(|(k, v)| {
				k.eq_ignore_ascii_case("transfer-encoding")
					&& v.to_ascii_lowercase().contains("chunked")
			})
		});
		let body = if chunked {
			let mut out = Vec::new();
			let mut rest = &raw[split + 4..];
			loop {
				let line_end = rest
					.windows(2)
					.position(|w| w == b"\r\n")
					.expect("chunk size terminator");
				let size_str = std::str::from_utf8(&rest[..line_end])
					.unwrap()
					.split(';')
					.next()
					.unwrap()
					.trim();
				let size = usize::from_str_radix(size_str, 16).unwrap();
				rest = &rest[line_end + 2..];
				if size == 0 {
					break;
				}
				out.extend_from_slice(&rest[..size]);
				assert_eq!(&rest[size..size + 2], b"\r\n");
				rest = &rest[size + 2..];
			}
			out
		} else {
			raw[split + 4..].to_vec()
		};
		(status, content_type, body)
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
	use base64::{Engine, engine::general_purpose::STANDARD};

	let root = tempfile::tempdir().unwrap();
	seed_allocation(root.path());
	let cluster = Cluster::default();
	let server = Server::start(&cluster, root.path()).await;
	let cases = requests();
	let expected = responses();
	assert_eq!(cases.len(), 40);
	assert_eq!(expected.len(), 55);
	let submit = path(&cases[1]).to_owned();
	let secret = "do-not-persist-this-rotated-credential";
	let ensured = wire(&expected[5]);
	let claim = ensured["claim"].as_str().unwrap();
	let mut python_session = Value::Null;
	let mut journal_session = (String::new(), String::new());
	for (i, case) in cases.iter().enumerate() {
		let reference = &expected[match i {
			0 => 5,
			1 | 2 => i + 5,
			3..=34 => i + 11,
			_ => i + 12,
		}];
		assert_eq!(reference["path"], case["path"]);
		let mut path = path(case).to_owned();
		let mut body = case["body"].clone();
		if path.ends_with("/layer/quiesce") {
			// Python's fixture starts no supervisor, so only here do commands still run.
			let mut stop = body.clone();
			stop["run_id"] = cases[1]["body"]["run_id"].clone();
			server
				.call(&path.replace("/layer/quiesce", "/runs/stop"), Some(&stop))
				.await;
		}
		if path.ends_with("/layer/checkpoint") {
			cluster.pending(claim);
		}
		if path.ends_with("/layer/prune") {
			cluster.bind_claims();
		}
		if i == 30 {
			// The fixture ends the first Pod and its volume, and then starts a Pod on
			// an existing volume. The server advances both generations for a new Pod.
			assert!(!cluster.has_claim(claim));
			let placement = &body["placement"];
			let volume = json!({
				"metadata": {"name": claim, "labels": {
					"aidash.run/task-layer": placement["layer_id"],
					"aidash.run/scratch-space": placement["scratch_space_id"],
				}},
				"spec": {
					"storageClassName": "csi",
					"accessModes": ["ReadWriteOnce"],
					"resources": {"requests": {"storage": body["capacity_bytes"].to_string()}},
				},
			});
			cluster
				.create_claim(&serde_json::from_value(volume).unwrap())
				.await
				.unwrap();
			body["placement"]["task_generation"] = json!(2);
			body["task_generation"] = json!(2);
		}
		// The recorded identities stand for the ones this cluster assigned.
		if !body["claim_uid"].is_null() {
			body["claim_uid"] = json!(cluster.claim_uid(claim));
		}
		if !body["pool_id"].is_null() {
			body["pool_id"] = json!(pool_id());
		}
		if path.ends_with("/query") {
			path = path.replace(&journal_session.0, &journal_session.1);
		}
		if let Some(stream) = reference["stream"].as_str() {
			let (status, content_type, actual) = server.exchange_raw(&path, Some(&body)).await;
			assert_eq!(status, 200, "{path}");
			assert_eq!(content_type, "application/x-tar");
			assert_eq!(actual, STANDARD.decode(stream).unwrap(), "{path}");
			continue;
		}
		let mut want = wire(reference);
		let mut actual = server.call(&path, Some(&body)).await;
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
		if path.ends_with("/task-pods/expand") {
			want["claim_uid"] = body["claim_uid"].clone();
			want["pool_id"] = body["pool_id"].clone();
			// This cluster grows a volume at once.
			want["provisioned_bytes"] = want["target_bytes"].clone();
		}
		if path.ends_with("/journal-eval/sessions") {
			let live = actual["session_id"].as_str().unwrap().to_owned();
			Uuid::parse_str(&live).unwrap();
			journal_session = (want["session_id"].as_str().unwrap().to_owned(), live);
			want["session_id"] = actual["session_id"].clone();
		}
		if path.ends_with("/query") || path.ends_with("/document-jobs") {
			// Python answers before the work and Rust after it, so only the identity
			// is common. `isolated_profiles_and_external_jobs` covers the results.
			assert_eq!(actual["status"], "completed", "{path}: {actual}");
			want.as_object_mut()
				.unwrap()
				.retain(|key, _| matches!(key.as_str(), "profile" | "operation_id"));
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
	let page = seed_allocation(root.path());
	let receipt = &page["receipts"][0];
	let id = receipt["allocation_id"].as_str().unwrap();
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
	let submission = request(jobs);
	let accepted = server.call(jobs, Some(&submission["body"])).await;
	assert_eq!(accepted["status"], "accepted");
	let id = accepted["operation_id"].as_str().unwrap();
	let job = server.call(&format!("{jobs}/{id}"), None).await;
	assert_eq!(job["operation_id"], id);
}

#[tokio::test]
async fn document_cancel_fences_in_flight_publication_and_survives_restart() {
	use base64::{Engine, engine::general_purpose::STANDARD};
	use sha2::{Digest, Sha256};

	let root = tempfile::tempdir().unwrap();
	let cluster = Cluster::default();
	let gate = Arc::new(tokio::sync::Notify::new());
	*cluster.block_doc_exec.lock().unwrap() = Some(gate.clone());
	let server = Server::start_with(
		&cluster,
		root.path(),
		json!({"working_bytes": 16_u64 << 20, "output_bytes": 4_u64 << 20}),
	)
	.await;
	let doc_op = Uuid::new_v4();
	let data = b"document-content";
	let digest = hex::encode(Sha256::digest(data));
	let submission = json!({
		"profile": "document",
		"operation_id": doc_op,
		"usage_tenant": "tenant-a",
		"seconds": 60,
		"output_bytes": 1 << 20,
		"disk_bytes": 8 << 20,
		"operation": {"kind": "extract", "mode": "count"},
		"input": {"path": "original", "size": data.len(), "digest": digest},
		"chunk": {"offset": 0, "data": STANDARD.encode(data)},
	});
	let addr = server.0;
	let submit_task = tokio::spawn(async move {
		let mut conn = TcpStream::connect(addr).await.unwrap();
		let body = submission.to_string();
		let req = format!(
			"POST /v2/document-jobs HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
			body.len()
		);
		conn.write_all(req.as_bytes()).await.unwrap();
		let mut raw = String::new();
		let _ = conn.read_to_string(&mut raw).await;
		raw
	});
	// Wait for the isolated pod to be created and running.
	timeout(Duration::from_secs(5), async {
		loop {
			if aidash_runner::kube_transport::KubeTransport::get(
				&cluster,
				&format!("operation-{doc_op}"),
			)
			.await
			.unwrap()
			.is_some()
			{
				break;
			}
			tokio::time::sleep(Duration::from_millis(20)).await;
		}
	})
	.await
	.unwrap();
	let cancelled = server
		.call(
			&format!("/v2/document-jobs/{doc_op}/cancel"),
			Some(&json!({})),
		)
		.await;
	assert_eq!(cancelled["status"], "cancelled");
	assert_eq!(cancelled["termination_confirmed"], true);
	// A confirmed cancellation is a result of its own that publishes nothing.
	assert!(cancelled["result_digest"].is_string());
	assert_eq!(cancelled["stdout"], "");
	assert_eq!(cancelled["files"], json!([]));
	// Release the blocked worker; late completion must stay fenced as cancelled.
	// The permit waits for a worker that has not reached the gate yet.
	gate.notify_one();
	let _ = timeout(Duration::from_secs(5), submit_task).await.unwrap();
	let after = server
		.call(&format!("/v2/document-jobs/{doc_op}"), None)
		.await;
	assert_eq!(after, cancelled, "the late worker changed the receipt");
	// Repeat cancel idempotently after restart.
	drop(server);
	let restarted = Server::start_with(
		&cluster,
		root.path(),
		json!({"working_bytes": 16_u64 << 20, "output_bytes": 4_u64 << 20}),
	)
	.await;
	let again = restarted
		.call(
			&format!("/v2/document-jobs/{doc_op}/cancel"),
			Some(&json!({})),
		)
		.await;
	assert_eq!(again["status"], "cancelled");
	assert_eq!(again["termination_confirmed"], true);
}

#[tokio::test]
async fn document_unconfirmed_retirement_stays_pending_until_retire_succeeds() {
	use base64::{Engine, engine::general_purpose::STANDARD};
	use sha2::{Digest, Sha256};

	let root = tempfile::tempdir().unwrap();
	let cluster = Cluster::default();
	let gate = Arc::new(tokio::sync::Notify::new());
	*cluster.block_doc_exec.lock().unwrap() = Some(gate.clone());
	let server = Server::start_with(
		&cluster,
		root.path(),
		json!({"working_bytes": 16_u64 << 20, "output_bytes": 4_u64 << 20}),
	)
	.await;
	let doc_op = Uuid::new_v4();
	let data = b"pending-retirement-doc";
	let digest = hex::encode(Sha256::digest(data));
	let submission = json!({
		"profile": "document",
		"operation_id": doc_op,
		"usage_tenant": "tenant-a",
		"seconds": 60,
		"output_bytes": 1 << 20,
		"disk_bytes": 8 << 20,
		"operation": {"kind": "extract", "mode": "count"},
		"input": {"path": "original", "size": data.len(), "digest": digest},
		"chunk": {"offset": 0, "data": STANDARD.encode(data)},
	});
	let addr = server.0;
	let submit_task = tokio::spawn(async move {
		let mut conn = TcpStream::connect(addr).await.unwrap();
		let body = submission.to_string();
		let req = format!(
			"POST /v2/document-jobs HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
			body.len()
		);
		conn.write_all(req.as_bytes()).await.unwrap();
		let mut raw = String::new();
		let _ = conn.read_to_string(&mut raw).await;
		raw
	});
	timeout(Duration::from_secs(5), async {
		loop {
			if aidash_runner::kube_transport::KubeTransport::get(
				&cluster,
				&format!("operation-{doc_op}"),
			)
			.await
			.unwrap()
			.is_some()
			{
				break;
			}
			tokio::time::sleep(Duration::from_millis(20)).await;
		}
	})
	.await
	.unwrap();
	cluster.fail_isolated_retire.store(true, Ordering::SeqCst);
	let (cancel_status, _) = server
		.exchange(
			&format!("/v2/document-jobs/{doc_op}/cancel"),
			Some(&json!({})),
		)
		.await;
	assert_eq!(cancel_status, 503);
	// The permit waits for a worker that has not reached the gate yet.
	gate.notify_one();
	let _ = timeout(Duration::from_secs(5), submit_task).await.unwrap();
	let pending = server
		.call(&format!("/v2/document-jobs/{doc_op}"), None)
		.await;
	assert_eq!(pending["termination_confirmed"], false);
	assert!(pending.get("result_digest").is_none());
	assert!(
		root.path()
			.join(format!("isolated/{doc_op}.input"))
			.exists()
	);
	let (ack_status, _) = server
		.exchange(
			&format!("/v2/document-jobs/{doc_op}/ack"),
			Some(&json!({"result_digest": "a".repeat(64)})),
		)
		.await;
	assert_eq!(ack_status, 409);
	cluster.fail_isolated_retire.store(false, Ordering::SeqCst);
	let terminal = server
		.call(
			&format!("/v2/document-jobs/{doc_op}/cancel"),
			Some(&json!({})),
		)
		.await;
	assert_eq!(terminal["status"], "cancelled");
	assert_eq!(terminal["termination_confirmed"], true);
	assert!(
		!root
			.path()
			.join(format!("isolated/{doc_op}.input"))
			.exists()
	);
}

#[tokio::test]
async fn image_source_resolution_auto_and_node_cache() {
	let ensure_case = requests()[0].clone();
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
	let root = tempfile::tempdir().unwrap();
	let cluster = Cluster::default();
	let server = Server::start(&cluster, root.path()).await;
	let ensure_case = &requests()[0];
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

	let claim_name = ensured["claim"].as_str().unwrap();
	let claim = cluster.get_claim(claim_name).await.unwrap().unwrap();
	let claim_uid = claim.metadata.uid.clone().unwrap();
	let placement = &ensure_case["body"]["placement"];
	let expand_body = json!({
		"pod_id": placement["pod_id"],
		"generation": placement["pod_generation"],
		"layer_id": placement["layer_id"],
		"claim_uid": claim_uid,
		"pool_id": pool_id(),
		"target_bytes": 20_u64 << 30,
	});
	let expanded = server
		.call("/v3/task-pods/expand", Some(&expand_body))
		.await;
	assert_eq!(expanded["requested_bytes"], 20_u64 << 30);
	assert_eq!(expanded["provisioned_bytes"], 20_u64 << 30);
	// Idempotent replay succeeds.
	assert_eq!(
		server
			.call("/v3/task-pods/expand", Some(&expand_body))
			.await["requested_bytes"],
		20_u64 << 30
	);
	// Shrinking fails with stale_generation.
	let mut shrink = expand_body.clone();
	shrink["target_bytes"] = json!(2_u64 << 30);
	let (status, refusal) = server.exchange("/v3/task-pods/expand", Some(&shrink)).await;
	assert_eq!(status, 409);
	assert_eq!(refusal["code"], "stale_generation");
}

#[tokio::test]
async fn python_cell_stop_terminates_interpreter_and_falls_back_to_pod_stop() {
	let root = tempfile::tempdir().unwrap();
	let cluster = Cluster::default();
	let server = Server::start(&cluster, root.path()).await;
	let cases = requests();
	// Ensure pod (0), python/start (find index), python/cell (find index)
	server
		.call(cases[0]["path"].as_str().unwrap(), Some(&cases[0]["body"]))
		.await;
	let py_start = cases
		.iter()
		.find(|c| c["path"].as_str().unwrap().ends_with("/python/start"))
		.unwrap();
	let session = server
		.call(py_start["path"].as_str().unwrap(), Some(&py_start["body"]))
		.await;
	let session_id = session["operation_id"].as_str().unwrap().to_owned();
	let py_cell = cases
		.iter()
		.find(|c| c["path"].as_str().unwrap().ends_with("/python/cell"))
		.unwrap();
	let cell = server
		.call(py_cell["path"].as_str().unwrap(), Some(&py_cell["body"]))
		.await;
	let cell_id = cell["operation_id"].as_str().unwrap().to_owned();
	let stop_path = cases[2]["path"]
		.as_str()
		.unwrap()
		.replace("/result", "/stop");
	let mut stop_body = cases[2]["body"].clone();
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
		.call(cases[0]["path"].as_str().unwrap(), Some(&cases[0]["body"]))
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
	*cluster2.fail_stop_for.lock().unwrap() = Some(session2_id);
	let mut stop_body2 = cases[2]["body"].clone();
	stop_body2["operation_id"] = json!(cell2_id);
	let _ = server2.exchange(&stop_path, Some(&stop_body2)).await;
	assert!(
		aidash_runner::kube_transport::KubeTransport::get(&cluster2, &pod_name)
			.await
			.unwrap()
			.is_none(),
		"expected Pod {pod_name} to be stopped when interpreter termination is unconfirmed"
	);
	// The cell ended before the Pod did, so it keeps its own verified result.
	let saved = command_record(root2.path(), &cases[0]["body"], &cell2_id);
	assert_eq!(saved["status"], "stopped", "{saved}");
	assert_eq!(saved["exit_code"], 143);
	assert!(saved.get("pod_stop_confirmed").is_none());
	let session = command_record(
		root2.path(),
		&cases[0]["body"],
		session2["operation_id"].as_str().unwrap(),
	);
	assert_eq!(session["status"], "interrupted", "{session}");
	assert_eq!(session["outcome"], "unknown");

	// Third case: the Runner ends right after it saved the cell's result. The next
	// one still ends the Pod when the interpreter does not stop.
	let (cluster3, after, pod_name, session3_id, cell3_id) = abandon_cell(
		&cases,
		json!({"status": "stopped", "exit_code": 143, "stop_pending": false}),
	)
	.await;
	*cluster3.fail_stop_for.lock().unwrap() = Some(session3_id.clone());
	let _server = Server::start(&cluster3, after.path()).await;
	await_interrupted(after.path(), &cases[0]["body"], &session3_id).await;
	assert!(cluster3.get(&pod_name).await.unwrap().is_none());
	let cell = command_record(after.path(), &cases[0]["body"], &cell3_id);
	assert_eq!(cell["status"], "stopped", "{cell}");

	// Fourth case: the Runner ends before it saved the cell's result, and the next
	// one cannot read it at first. A stop from outside waits like the follower, so
	// the Pod and the result in it stay. The helper refuses every further stop of
	// the ended cell, and its result is still saved.
	let (cluster4, after, pod_name, session4_id, cell4_id) = abandon_cell(
		&cases,
		json!({"stop_pending": true, "requested_stop_reason": "stopped"}),
	)
	.await;
	*cluster4.fail_stop_for.lock().unwrap() = Some(session4_id.clone());
	*cluster4.fail_result_for.lock().unwrap() = Some(cell4_id.clone());
	cluster4.end_command(&cell4_id);
	let server4 = Server::start(&cluster4, after.path()).await;
	let python_stop = request("/python/stop");
	for _ in 0..2 {
		let (status, refusal) = server4
			.exchange(path(&python_stop), Some(&python_stop["body"]))
			.await;
		assert_eq!(status, 409, "{refusal}");
		assert_eq!(refusal["code"], "stop_failed");
		assert!(cluster4.get(&pod_name).await.unwrap().is_some());
	}
	*cluster4.fail_result_for.lock().unwrap() = None;
	await_interrupted(after.path(), &cases[0]["body"], &session4_id).await;
	assert!(cluster4.get(&pod_name).await.unwrap().is_none());
	let cell = command_record(after.path(), &cases[0]["body"], &cell4_id);
	assert_eq!(cell["status"], "stopped", "{cell}");
	assert_eq!(cell["exit_code"], 143);
	assert_eq!(cell["stdout"], "c2F2ZWQ=");
	assert_eq!(cell["stop_pending"], false);

	// Fifth case: an interpreter that ended on its own needs no stop, so the Pod
	// stays.
	let (cluster5, after, pod_name, session5_id, _) = abandon_cell(
		&cases,
		json!({"status": "stopped", "exit_code": 143, "stop_pending": false}),
	)
	.await;
	cluster5.end_command(&session5_id);
	let _server = Server::start(&cluster5, after.path()).await;
	timeout(Duration::from_secs(5), async {
		while command_record(after.path(), &cases[0]["body"], &session5_id)["status"] != "stopped" {
			tokio::time::sleep(Duration::from_millis(20)).await;
		}
	})
	.await
	.expect("the restarted Runner should save how the interpreter ended");
	assert!(cluster5.get(&pod_name).await.unwrap().is_some());
}

#[tokio::test]
async fn refused_stop_of_an_ended_command_stops_the_process_it_left_running() {
	let ensure = request("/pods/ensure");
	let submit = request("/commands/submit");
	let stop = path(&submit).replace("/commands/submit", "/runs/stop");
	let id = submit["body"]["operation_id"].as_str().unwrap();
	let left = format!("{id}.left");
	for refused in [false, true] {
		let root = tempfile::tempdir().unwrap();
		let cluster = Cluster::default();
		let server = Server::start(&cluster, root.path()).await;
		server.call(path(&ensure), Some(&ensure["body"])).await;
		server.call(path(&submit), Some(&submit["body"])).await;
		*cluster.leaves_running.lock().unwrap() = Some(id.to_owned());
		if refused {
			*cluster.refuse_stop_of.lock().unwrap() = Some(left.clone());
		}
		let record = |operation: &str| command_record(root.path(), &submit["body"], operation);
		let (status, reply) = server.exchange(&stop, Some(&submit["body"])).await;
		assert_eq!(record(id)["status"], "completed");
		assert_eq!(record(id)["left_running"], left);
		if refused {
			// The stop stays pending on the process, and its follower repeats it.
			assert_eq!(status, 409, "{reply}");
			assert_eq!(reply["code"], "stop_failed");
			assert_eq!(record(&left)["status"], "running");
			assert_eq!(record(&left)["stop_pending"], true);
			*cluster.refuse_stop_of.lock().unwrap() = None;
			timeout(Duration::from_secs(10), async {
				while record(&left)["status"] != "stopped" {
					tokio::time::sleep(Duration::from_millis(20)).await;
				}
			})
			.await
			.expect("the follower should stop the process");
		} else {
			assert_eq!(status, 200, "{reply}");
			assert_eq!(reply["stopped"], json!([id]));
		}
		let ended = record(&left);
		assert_eq!(ended["status"], "stopped", "{ended}");
		assert_eq!(ended["stop_reason"], "stopped");
		assert_eq!(ended["stop_pending"], false);
	}
}

#[tokio::test]
async fn cancelling_the_waiting_commands_keeps_the_process_one_of_them_left_running() {
	let ensure = request("/pods/ensure");
	let submit = request("/commands/submit");
	let route = |name| path(&submit).replace("/commands/submit", name);
	let id = submit["body"]["operation_id"].as_str().unwrap();
	let left = format!("{id}.left");
	let root = tempfile::tempdir().unwrap();
	let cluster = Cluster::default();
	let server = Server::start(&cluster, root.path()).await;
	server.call(path(&ensure), Some(&ensure["body"])).await;
	server.call(path(&submit), Some(&submit["body"])).await;
	*cluster.leaves_running.lock().unwrap() = Some(id.to_owned());
	let record = |operation: &str| command_record(root.path(), &submit["body"], operation);
	let (status, reply) = server
		.exchange(&route("/runs/cancel"), Some(&submit["body"]))
		.await;
	assert_eq!(status, 200, "{reply}");
	assert_eq!(record(id)["status"], "completed");
	assert_eq!(record(&left)["status"], "running");
	assert_ne!(record(&left)["stop_pending"], true);
	// A stop of the whole Run still ends it.
	let (status, reply) = server
		.exchange(&route("/runs/stop"), Some(&submit["body"]))
		.await;
	assert_eq!(status, 200, "{reply}");
	assert_eq!(record(&left)["status"], "stopped");
}

#[tokio::test]
async fn expired_command_is_stopped_only_when_it_has_no_saved_result() {
	let ensure = request("/pods/ensure");
	let submit = request("/commands/submit");
	let id = submit["body"]["operation_id"].as_str().unwrap();
	let left = format!("{id}.left");
	for completed in [true, false] {
		let before = tempfile::tempdir().unwrap();
		let cluster = Cluster::default();
		let server = Server::start(&cluster, before.path()).await;
		server.call(path(&ensure), Some(&ensure["body"])).await;
		server.call(path(&submit), Some(&submit["body"])).await;
		drop(server);
		// The next Runner starts long after the time limit of the command.
		let after = tempfile::tempdir().unwrap();
		copy_tree(before.path(), after.path());
		let record = |operation: &str| command_record(after.path(), &submit["body"], operation);
		let mut expired = record(id);
		expired["accepted_at"] = json!(0);
		fs::write(
			task_journal(after.path(), &submit["body"])
				.join("execution-v2")
				.join(format!("{id}.json")),
			expired.to_string(),
		)
		.unwrap();
		let stops = || {
			let commands = cluster.commands.lock().unwrap();
			commands
				.iter()
				.filter(|c| c.get(1).is_some_and(|s| s == "stop"))
				.count()
		};
		if completed {
			cluster.leave_process(id);
			*cluster.lose_result_of.lock().unwrap() = Some(id.to_owned());
		}
		let _server = Server::start(&cluster, after.path()).await;
		if completed {
			// Without an answer nobody knows whether the command still runs.
			tokio::time::sleep(Duration::from_millis(500)).await;
			assert_eq!(record(id)["status"], "running");
			assert_eq!(stops(), 0);
			*cluster.lose_result_of.lock().unwrap() = None;
		}
		timeout(Duration::from_secs(10), async {
			while record(id)["status"] == "running" {
				tokio::time::sleep(Duration::from_millis(20)).await;
			}
		})
		.await
		.expect("the restarted Runner should settle the command");
		let ended = record(id);
		if completed {
			assert_eq!(ended["status"], "completed", "{ended}");
			assert_eq!(ended["exit_code"], 0);
			assert_eq!(ended["left_running"], left);
			assert_eq!(stops(), 0);
			assert_eq!(record(&left)["status"], "running");
			assert_ne!(record(&left)["stop_pending"], true);
		} else {
			assert_eq!(ended["status"], "stopped", "{ended}");
			assert_eq!(ended["stop_reason"], "timed_out");
			assert_eq!(stops(), 1);
		}
	}
}
/// The journal of a Runner that ended while it stopped the interpreter of an
/// aborted cell. `cell` holds the changes to the cell's record. Returns the
/// cluster, the journal, the Pod, the session and the cell.
async fn abandon_cell(
	cases: &[Value],
	cell: Value,
) -> (Cluster, tempfile::TempDir, String, String, String) {
	let before = tempfile::tempdir().unwrap();
	let cluster = Cluster::default();
	let server = Server::start(&cluster, before.path()).await;
	let ensured = server.call(path(&cases[0]), Some(&cases[0]["body"])).await;
	let mut operations = vec![];
	for route in ["/python/start", "/python/cell"] {
		let case = request(route);
		let started = server.call(path(&case), Some(&case["body"])).await;
		operations.push(started["operation_id"].as_str().unwrap().to_owned());
	}
	drop(server);
	// Followers of the stopped server still hold its journal, so the next one
	// starts from a copy.
	let after = tempfile::tempdir().unwrap();
	copy_tree(before.path(), after.path());
	let stopping = json!({
		"interpreter_stopping": true,
		"stop_pending": true,
		"requested_stop_reason": "python_cell_aborted",
	});
	for (operation, changes) in operations.iter().zip([stopping, cell]) {
		let mut record = command_record(after.path(), &cases[0]["body"], operation);
		record
			.as_object_mut()
			.unwrap()
			.extend(changes.as_object().unwrap().clone());
		fs::write(
			task_journal(after.path(), &cases[0]["body"])
				.join("execution-v2")
				.join(format!("{operation}.json")),
			record.to_string(),
		)
		.unwrap();
	}
	let cell = operations.pop().unwrap();
	let session = operations.pop().unwrap();
	let pod = ensured["pod"].as_str().unwrap().to_owned();
	(cluster, after, pod, session, cell)
}
async fn await_interrupted(root: &Path, body: &Value, operation: &str) {
	timeout(Duration::from_secs(15), async {
		while command_record(root, body, operation)["status"] != "interrupted" {
			tokio::time::sleep(Duration::from_millis(20)).await;
		}
	})
	.await
	.expect("the restarted Runner should end the Pod of the interpreter");
}
fn copy_tree(from: &Path, to: &Path) {
	fs::create_dir_all(to).unwrap();
	for entry in fs::read_dir(from).unwrap() {
		let entry = entry.unwrap();
		let target = to.join(entry.file_name());
		if entry.file_type().unwrap().is_dir() {
			copy_tree(&entry.path(), &target);
		} else {
			fs::copy(entry.path(), target).unwrap();
		}
	}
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
	let instance: Uuid = server
		.call("/v1/health", None)
		.await
		.get("instance")
		.and_then(Value::as_str)
		.and_then(|s| Uuid::parse_str(s).ok())
		.unwrap();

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

	// Empty cancel on an absent job stays 404.
	assert_eq!(server.exchange(&cancel_path, Some(&json!({}))).await.0, 404);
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
			.await
			.0,
		404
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
	drop(server);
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
	let server = Server::start_with(&cluster, root.path(), json!({"staging_bytes": 10000})).await;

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

	// Two concurrent staged uploads: first stages 6000 bytes, second admits 6000 bytes total
	// in chunks of 3000; first chunk (3000) fits (9000 <= 10000), second chunk (3000) would hit
	// 12000 > 10000 and must be refused with 507 BEFORE writing to disk.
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
	// Now occupy another 1000 bytes in op_a so total staged = 9000; op_b's final 2000-byte chunk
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
	let (overflow_status, _) = server
		.exchange(
			"/v2/document-jobs",
			Some(&serde_json::to_value(&job_b).unwrap()),
		)
		.await;
	assert_eq!(overflow_status, 507);
	let staged_b_len = fs::metadata(root.path().join("isolated").join(format!("{op_b}.input")))
		.unwrap()
		.len();
	assert_eq!(staged_b_len, 2000);
}

#[tokio::test]
async fn journal_stop_interrupts_inflight_query_without_blocking() {
	use base64::{Engine, engine::general_purpose::STANDARD};
	use sha2::{Digest, Sha256};

	let root = tempfile::tempdir().unwrap();
	let cluster = Cluster::default();
	let gate = Arc::new(tokio::sync::Notify::new());
	*cluster.block_journal_exec.lock().unwrap() = Some(Arc::clone(&gate));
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

	let addr = server.0;
	let query_path = format!("/v2/journal-eval/sessions/{sid}/query");
	let query_task = tokio::spawn(async move {
		let mut stream = TcpStream::connect(addr).await.unwrap();
		let payload = serde_json::to_vec(&query_body).unwrap();
		let req = format!(
			"POST {query_path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
			payload.len()
		);
		stream.write_all(req.as_bytes()).await.unwrap();
		stream.write_all(&payload).await.unwrap();
		let mut raw = Vec::new();
		let _ = stream.read_to_end(&mut raw).await;
	});

	// Wait until the query record is running.
	let qpath = root
		.path()
		.join("isolated")
		.join(format!("query-{op}.json"));
	timeout(Duration::from_secs(5), async {
		loop {
			if let Ok(bytes) = fs::read(&qpath)
				&& serde_json::from_slice::<Value>(&bytes)
					.ok()
					.and_then(|v| v["status"].as_str().map(str::to_owned))
					.as_deref() == Some("running")
			{
				break;
			}
			tokio::time::sleep(Duration::from_millis(20)).await;
		}
	})
	.await
	.unwrap();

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

	// The permit waits for a worker that has not reached the gate yet.
	gate.notify_one();
	let _ = timeout(Duration::from_secs(5), query_task).await;
}

#[tokio::test]
async fn preview_stop_before_start_durably_refuses_delayed_start() {
	let root = tempfile::tempdir().unwrap();
	let cluster = Cluster::default();
	let server = Server::start(&cluster, root.path()).await;
	let cases = requests();
	server
		.call(cases[0]["path"].as_str().unwrap(), Some(&cases[0]["body"]))
		.await;
	let preview_start = cases
		.iter()
		.find(|c| c["path"].as_str().unwrap().ends_with("/previews/start"))
		.unwrap();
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
async fn task_pod_observations_renews_leases_persists_base_deadline_and_reports_pod_gone() {
	let root = tempfile::tempdir().unwrap();
	let cluster = Cluster::default();
	let server = Server::start(&cluster, root.path()).await;
	let ensure_case = &requests()[0];
	let ensured = server
		.call(
			ensure_case["path"].as_str().unwrap(),
			Some(&ensure_case["body"]),
		)
		.await;
	let pod_name = ensured["pod"].as_str().unwrap().to_owned();
	let pod_id = ensure_case["body"]["placement"]["pod_id"]
		.as_str()
		.unwrap()
		.to_owned();
	let pod_gen = ensure_case["body"]["placement"]["pod_generation"]
		.as_u64()
		.unwrap();

	// Poll /v3/task-pods/observations on initial boot.
	let poll1 = server
		.call(
			"/v3/task-pods/observations?boot=00000000-0000-0000-0000-000000000000&after=0",
			None,
		)
		.await;
	let boot = poll1["boot"].as_str().unwrap().to_owned();
	assert_eq!(poll1["complete"], true);
	let pods = poll1["snapshot"]["pods"].as_array().unwrap();
	assert_eq!(pods.len(), 1);
	assert_eq!(pods[0]["pod_id"], pod_id);
	assert_eq!(pods[0]["pod_generation"], pod_gen);
	assert_eq!(pods[0]["ready"], true);
	assert!(pods[0]["claim_uid"].as_str().is_some());
	assert!(poll1["observed_at"].as_i64().is_some());
	assert!(poll1["settled_at"].as_i64().is_some());

	// Switching configured helper_image triggers base update_pending with a persisted UID-bound deadline.
	drop(server);
	let new_helper = format!("base@sha256:{}", "f".repeat(64));
	let restarted1 = Server::start_with(
		&cluster,
		root.path(),
		json!({"helper_image": new_helper.clone()}),
	)
	.await;
	let poll2 = restarted1
		.call(
			&format!("/v3/task-pods/observations?boot={boot}&after=0"),
			None,
		)
		.await;
	let pod2 = &poll2["snapshot"]["pods"][0];
	assert_eq!(pod2["base"]["update_pending"], true);
	let first_detected = pod2["base"]["first_update_detected_at"].as_i64().unwrap();
	let deadline = pod2["base"]["update_deadline"].as_i64().unwrap();
	assert_eq!(deadline, first_detected + 86_400);

	// Persisted deadline survives another Runner restart for the same Pod UID.
	drop(restarted1);
	let restarted2 =
		Server::start_with(&cluster, root.path(), json!({"helper_image": new_helper})).await;
	let poll3 = restarted2
		.call(
			"/v3/task-pods/observations?boot=00000000-0000-0000-0000-000000000000&after=0",
			None,
		)
		.await;
	let boot3 = poll3["boot"].as_str().unwrap().to_owned();
	let next3 = poll3["next"].as_u64().unwrap();
	assert_eq!(
		poll3["snapshot"]["pods"][0]["base"]["update_deadline"],
		deadline
	);

	// Evicting the Pod causes the next observations poll to emit pod_gone.
	cluster.evict(&pod_name);
	let poll4 = restarted2
		.call(
			&format!("/v3/task-pods/observations?boot={boot3}&after={next3}"),
			None,
		)
		.await;
	assert!(poll4["snapshot"]["pods"].as_array().unwrap().is_empty());
	let events = poll4["observations"].as_array().unwrap();
	assert!(
		events
			.iter()
			.any(|e| e["kind"] == "pod_gone" && e["pod_id"] == pod_id),
		"expected pod_gone observation after eviction, got {events:?}"
	);
}

fn task_journal(root: &Path, body: &Value) -> std::path::PathBuf {
	let pod_id = body["placement"]["pod_id"].as_str().unwrap();
	let pod_gen = body["placement"]["pod_generation"].as_u64().unwrap();
	root.join("task-pods")
		.join(pod_id)
		.join(format!("task-{pod_id}-{pod_gen}"))
}
fn command_record(root: &Path, body: &Value, operation: &str) -> Value {
	let path = task_journal(root, body)
		.join("execution-v2")
		.join(format!("{operation}.json"));
	serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}
fn v3_task_state_path(root: &Path, body: &Value, pod_name: &str) -> std::path::PathBuf {
	task_journal(root, body)
		.join("execution-v2-spaces")
		.join(format!("{pod_name}.json"))
}

#[tokio::test]
async fn concurrent_double_v3_ensure_returns_consistent_receipts_and_updates_slots() {
	let cluster = Cluster::default();
	let root = tempfile::tempdir().unwrap();
	let server = Server::start(&cluster, root.path()).await;
	let cases = requests();
	let ensure_req = cases
		.iter()
		.find(|c| {
			c["path"]
				.as_str()
				.is_some_and(|p| p.ends_with("/pods/ensure"))
		})
		.unwrap();
	let ensure_path = ensure_req["path"].as_str().unwrap();
	let body = ensure_req["body"].clone();
	let manifest_req = cases
		.iter()
		.find(|c| {
			c["path"]
				.as_str()
				.is_some_and(|p| p.ends_with("/files/manifest"))
		})
		.unwrap();

	// Two concurrent v3 ensure calls against a fresh Pod serialize and return
	// consistent admitted receipts without re-running guest probes.
	let (first, second) = tokio::join!(
		server.exchange(ensure_path, Some(&body)),
		server.exchange(ensure_path, Some(&body)),
	);
	assert_eq!(first.0, 200, "first ensure failed: {}", first.1);
	assert_eq!(second.0, 200, "second ensure failed: {}", second.1);
	assert_eq!(first.1["pod"], second.1["pod"]);
	assert_eq!(first.1["pod_uid"], second.1["pod_uid"]);
	assert_eq!(first.1["compatible"], true);
	assert_eq!(second.1["compatible"], true);
	let pod_name = first.1["pod"].as_str().unwrap().to_owned();

	let probe_calls = cluster
		.commands
		.lock()
		.unwrap()
		.iter()
		.filter(|cmd| cmd.get(1).is_some_and(|s| s == "probe"))
		.count();
	assert_eq!(
		probe_calls, 2,
		"expected exactly one user + one user-fork probe across double ensure"
	);

	// Subsequent file operations still observe the Pod as admitted.
	let (mf_status, mf_body) = server
		.exchange(
			manifest_req["path"].as_str().unwrap(),
			Some(&manifest_req["body"]),
		)
		.await;
	assert_eq!(mf_status, 200, "files/manifest failed: {mf_body}");

	// Repeated ensure with updated command_slots applies the slot update on the
	// fast path without re-running guest probes.
	let mut updated = body.clone();
	updated["command_slots"] = json!(7);
	let third = server.call(ensure_path, Some(&updated)).await;
	assert_eq!(third["pod_uid"], first.1["pod_uid"]);
	let probe_calls_after = cluster
		.commands
		.lock()
		.unwrap()
		.iter()
		.filter(|cmd| cmd.get(1).is_some_and(|s| s == "probe"))
		.count();
	assert_eq!(probe_calls_after, 2);

	let state_path = v3_task_state_path(root.path(), &body, &pod_name);
	let persisted: Value = serde_json::from_str(&fs::read_to_string(&state_path).unwrap()).unwrap();
	assert_eq!(persisted["admitted"], true);
	assert_eq!(persisted["command_slots"], 7);
}

#[tokio::test]
async fn repeated_v3_ensure_rejects_deleting_pod_before_and_at_receipt_barrier() {
	let cluster = Cluster::default();
	let root = tempfile::tempdir().unwrap();
	let server = Arc::new(Server::start(&cluster, root.path()).await);
	let cases = requests();
	let ensure_req = cases
		.iter()
		.find(|c| {
			c["path"]
				.as_str()
				.is_some_and(|p| p.ends_with("/pods/ensure"))
		})
		.unwrap();
	let ensure_path = ensure_req["path"].as_str().unwrap().to_owned();
	let body = ensure_req["body"].clone();

	let first = server.call(&ensure_path, Some(&body)).await;
	let pod_name = first["pod"].as_str().unwrap().to_owned();

	// Pause a repeated v3 ensure at image-status (after the initial admitted check
	// and before receipt publication), then mark the Running Pod as deleting.
	let arrived = Arc::new(tokio::sync::Notify::new());
	let release = Arc::new(tokio::sync::Notify::new());
	*cluster.image_status_barrier.lock().unwrap() = Some((arrived.clone(), release.clone()));

	let server_bg = server.clone();
	let path_bg = ensure_path.clone();
	let body_bg = body.clone();
	let ensure_task =
		tokio::spawn(async move { server_bg.exchange(&path_bg, Some(&body_bg)).await });

	timeout(Duration::from_secs(5), arrived.notified())
		.await
		.expect("repeated ensure should reach image-status barrier");

	cluster.mark_deleting(&pod_name);
	release.notify_one();

	let (status, payload) = ensure_task.await.unwrap();
	assert_eq!(
		status, 409,
		"repeated ensure must not return a stale 200 receipt for deleting pod: {payload}"
	);
	assert_eq!(payload["code"], "termination_unconfirmed");

	// A subsequent ensure against the already-deleting Running Pod is also refused.
	let (status2, payload2) = server.exchange(&ensure_path, Some(&body)).await;
	assert_eq!(
		status2, 409,
		"expected refusal for deleting pod: {payload2}"
	);
	assert_eq!(payload2["code"], "termination_unconfirmed");
}

#[tokio::test]
async fn v3_ensure_and_stop_serialize_and_preserve_persisted_stop_state() {
	let cluster = Cluster::default();
	let root = tempfile::tempdir().unwrap();
	let server = Arc::new(Server::start(&cluster, root.path()).await);
	let cases = requests();
	let ensure_req = cases
		.iter()
		.find(|c| {
			c["path"]
				.as_str()
				.is_some_and(|p| p.ends_with("/pods/ensure"))
		})
		.unwrap();
	let stop_req = cases
		.iter()
		.find(|c| {
			c["path"]
				.as_str()
				.is_some_and(|p| p.ends_with("/pods/stop"))
		})
		.unwrap();
	let ensure_path = ensure_req["path"].as_str().unwrap().to_owned();
	let stop_path = stop_req["path"].as_str().unwrap().to_owned();
	let ensure_body = ensure_req["body"].clone();
	let stop_body = stop_req["body"].clone();

	let first = server.call(&ensure_path, Some(&ensure_body)).await;
	let pod_name = first["pod"].as_str().unwrap().to_owned();
	let state_path = v3_task_state_path(root.path(), &ensure_body, &pod_name);

	// Pause a repeated ensure at image-status and concurrently issue v3 stop on
	// the same task. dispatch_execution serializes both under execution_lock:
	// once the barrier releases, ensure finishes first and stop then commits
	// persisted stop state without any lost revocation.
	let arrived = Arc::new(tokio::sync::Notify::new());
	let release = Arc::new(tokio::sync::Notify::new());
	*cluster.image_status_barrier.lock().unwrap() = Some((arrived.clone(), release.clone()));

	let server_ensure = server.clone();
	let path_ensure = ensure_path.clone();
	let body_ensure = ensure_body.clone();
	let ensure_task = tokio::spawn(async move {
		server_ensure
			.exchange(&path_ensure, Some(&body_ensure))
			.await
	});

	timeout(Duration::from_secs(5), arrived.notified())
		.await
		.expect("repeated ensure should reach image-status barrier");

	let server_stop = server.clone();
	let path_stop = stop_path.clone();
	let body_stop = stop_body.clone();
	let stop_task =
		tokio::spawn(async move { server_stop.exchange(&path_stop, Some(&body_stop)).await });

	// Yield so stop_task enters the server and queues on execution_lock.
	tokio::time::sleep(Duration::from_millis(50)).await;
	assert!(
		!stop_task.is_finished(),
		"stop must serialize behind in-flight ensure"
	);
	release.notify_one();

	let (ensure_status, ensure_payload) = ensure_task.await.unwrap();
	let (stop_status, stop_payload) = stop_task.await.unwrap();
	assert_eq!(ensure_status, 200, "ensure failed: {ensure_payload}");
	assert_eq!(stop_status, 200, "stop failed: {stop_payload}");
	assert_eq!(stop_payload["stopped"], true);

	let persisted: Value = serde_json::from_str(&fs::read_to_string(&state_path).unwrap()).unwrap();
	assert_eq!(persisted["admitted"], false);
	assert_eq!(persisted["guard_terminated"], true);
	assert!(persisted["stopped_at"].is_number());

	// A repeated ensure of the ended generation starts no second Pod, which this
	// journal could neither record nor stop.
	let (status, refusal) = server.exchange(&ensure_path, Some(&ensure_body)).await;
	assert_eq!(status, 409, "{refusal}");
	assert_eq!(refusal["code"], "stale_generation");
	assert!(cluster.get(&pod_name).await.unwrap().is_none());

	// If stop intent leaves unconfirmed_stop=true on disk, a subsequent ensure
	// must refuse with termination_unconfirmed and preserve the stop state.
	let mut unconfirmed = persisted.clone();
	unconfirmed["unconfirmed_stop"] = json!(true);
	fs::write(&state_path, serde_json::to_vec(&unconfirmed).unwrap()).unwrap();
	let (after_status, after_payload) = server.exchange(&ensure_path, Some(&ensure_body)).await;
	assert_eq!(
		after_status, 409,
		"ensure must refuse when unconfirmed_stop is persisted: {after_payload}"
	);
	assert_eq!(after_payload["code"], "termination_unconfirmed");
	let persisted_after: Value =
		serde_json::from_str(&fs::read_to_string(&state_path).unwrap()).unwrap();
	assert_eq!(persisted_after["unconfirmed_stop"], true);
	assert_eq!(persisted_after["admitted"], false);
}

#[tokio::test]
async fn v3_ensure_reuses_task_layer_pvc_across_generations_with_immutable_labels() {
	let cluster = Cluster::default();
	let root = tempfile::tempdir().unwrap();
	let server = Server::start(&cluster, root.path()).await;
	let cases = requests();
	let ensure_req = cases
		.iter()
		.find(|c| {
			c["path"]
				.as_str()
				.is_some_and(|p| p.ends_with("/pods/ensure"))
		})
		.unwrap();
	let stop_req = cases
		.iter()
		.find(|c| {
			c["path"]
				.as_str()
				.is_some_and(|p| p.ends_with("/pods/stop"))
		})
		.unwrap();
	let ensure_path = ensure_req["path"].as_str().unwrap();
	let stop_path = stop_req["path"].as_str().unwrap();
	let gen1_body = ensure_req["body"].clone();
	let layer_id = gen1_body["placement"]["layer_id"].as_str().unwrap();
	let space_id = gen1_body["placement"]["scratch_space_id"].as_str().unwrap();
	let claim_name = format!("task-layer-{layer_id}");

	let first = server.call(ensure_path, Some(&gen1_body)).await;
	assert_eq!(first["claim"], claim_name);

	// The Task Layer PVC carries only immutable layer/space identity labels,
	// never ephemeral pod/generation labels (#2172).
	let claim = cluster.get_claim(&claim_name).await.unwrap().unwrap();
	let claim_labels = claim.metadata.labels.unwrap();
	assert_eq!(
		claim_labels
			.get("aidash.run/task-layer")
			.map(String::as_str),
		Some(layer_id)
	);
	assert_eq!(
		claim_labels
			.get("aidash.run/scratch-space")
			.map(String::as_str),
		Some(space_id)
	);
	assert!(!claim_labels.contains_key("aidash.run/pod-generation"));
	assert!(!claim_labels.contains_key("aidash.run/task-generation"));

	// Stop generation 1 and ensure generation 2 / task_generation 3 reusing the
	// exact same persistent Task Layer PVC without 409 unconfirmed_layer_volume.
	let stop_res = server.call(stop_path, Some(&stop_req["body"])).await;
	assert_eq!(stop_res["stopped"], true);

	let mut gen2_body = gen1_body.clone();
	gen2_body["placement"]["pod_generation"] = json!(2);
	gen2_body["placement"]["task_generation"] = json!(3);
	let second = server.call(ensure_path, Some(&gen2_body)).await;
	assert_eq!(second["claim"], claim_name);
	assert_eq!(second["generation"], 2);
	assert_eq!(second["compatible"], true);
}

/// Give a recorded request the placement of the next Pod generation.
fn next_generation(body: &mut Value) {
	for key in ["pod_generation", "task_generation"] {
		let next = body["placement"][key].as_u64().unwrap() + 1;
		body["placement"][key] = json!(next);
		if !body[key].is_null() {
			body[key] = json!(next);
		}
	}
}

#[tokio::test]
async fn only_layer_release_removes_the_volume_and_waits_for_its_finalizer() {
	let cluster = Cluster::default();
	let root = tempfile::tempdir().unwrap();
	let server = Server::start_with(&cluster, root.path(), json!({"claim_purge_seconds": 2})).await;
	let ensure = request("/pods/ensure");
	let stop = request("/pods/stop");
	let delete = request("/pods/delete");
	let release = request("/layer/release");
	let route = path(&release);

	let first = server.call(path(&ensure), Some(&ensure["body"])).await;
	let claim = first["claim"].as_str().unwrap();
	let mut body = release["body"].clone();
	body["claim_uid"] = json!(cluster.claim_uid(claim));

	// A Pod that still mounts the volume blocks its removal.
	let (status, refusal) = server.exchange(route, Some(&body)).await;
	assert_eq!(status, 409, "{refusal}");
	assert_eq!(refusal["code"], "purge_unconfirmed");
	// The volume outlives its Pod (ADR 0217).
	assert_eq!(
		server.call(path(&delete), Some(&delete["body"])).await,
		json!({"deleted": true})
	);
	assert!(cluster.has_claim(claim));

	// An incomplete request never reaches the volume.
	for missing in ["scratch_space_id", "task_generation", "claim_uid"] {
		let mut partial = body.clone();
		partial.as_object_mut().unwrap().remove(missing);
		let (status, refusal) = server.exchange(route, Some(&partial)).await;
		assert_eq!(status, 400, "without {missing}: {refusal}");
		assert!(cluster.has_claim(claim), "without {missing}");
	}
	// A request that names another incarnation leaves this one alone.
	let mut other = body.clone();
	other["claim_uid"] = json!(Uuid::new_v4());
	assert_eq!(
		server.call(route, Some(&other)).await,
		json!({"gone": true})
	);
	cluster.retain_volumes.store(true, Ordering::SeqCst);
	let (status, refusal) = server.exchange(route, Some(&body)).await;
	assert_eq!(status, 409, "{refusal}");
	assert_eq!(refusal["code"], "purge_unsupported");
	cluster.retain_volumes.store(false, Ordering::SeqCst);
	assert!(cluster.has_claim(claim));

	// The pvc-protection finalizer keeps the volume for a few reads after DELETE.
	cluster
		.delayed_claim_deletes
		.lock()
		.unwrap()
		.insert(claim.to_owned(), 2);
	assert_eq!(
		server.call(route, Some(&body)).await,
		json!({"released": true})
	);
	assert!(!cluster.has_claim(claim));
	assert_eq!(server.call(route, Some(&body)).await, json!({"gone": true}));

	// A finalizer that never clears ends in a refusal at the purge deadline.
	let mut gen2 = [ensure["body"].clone(), stop["body"].clone(), body];
	gen2.iter_mut().for_each(next_generation);
	let [ensure_body, stop_body, mut body] = gen2;
	server.call(path(&ensure), Some(&ensure_body)).await;
	server.call(path(&stop), Some(&stop_body)).await;
	body["claim_uid"] = json!(cluster.claim_uid(claim));
	cluster
		.delayed_claim_deletes
		.lock()
		.unwrap()
		.insert(claim.to_owned(), usize::MAX);
	let (status, refusal) = server.exchange(route, Some(&body)).await;
	assert_eq!(status, 409, "expected purge_unconfirmed: {refusal}");
	assert_eq!(refusal["code"], "purge_unconfirmed");
}

#[tokio::test]
async fn unanswered_claim_read_cannot_extend_the_purge_deadline() {
	let cluster = Cluster::default();
	let root = tempfile::tempdir().unwrap();
	let server = Server::start_with(&cluster, root.path(), json!({"claim_purge_seconds": 1})).await;
	let ensure = request("/pods/ensure");
	let stop = request("/pods/stop");
	let mut release = request("/layer/release");
	let ensured = server.call(path(&ensure), Some(&ensure["body"])).await;
	server.call(path(&stop), Some(&stop["body"])).await;
	release["body"]["claim_uid"] = json!(cluster.claim_uid(ensured["claim"].as_str().unwrap()));
	cluster
		.hang_after_claim_delete
		.store(true, Ordering::SeqCst);
	// `exchange` itself gives up after ten seconds.
	let (status, refusal) = server
		.exchange(path(&release), Some(&release["body"]))
		.await;
	assert_eq!(status, 409, "{refusal}");
	assert_eq!(refusal["code"], "purge_unconfirmed");
}

#[tokio::test]
async fn unanswered_claim_deletion_ends_as_an_unconfirmed_purge() {
	let cluster = Cluster::default();
	let root = tempfile::tempdir().unwrap();
	// The default purge deadline is longer than the time one start may take.
	let server = Arc::new(Server::start(&cluster, root.path()).await);
	let ensure = request("/pods/ensure");
	let stop = request("/pods/stop");
	let mut release = request("/layer/release");
	let ensured = server.call(path(&ensure), Some(&ensure["body"])).await;
	server.call(path(&stop), Some(&stop["body"])).await;
	release["body"]["claim_uid"] = json!(cluster.claim_uid(ensured["claim"].as_str().unwrap()));
	let (arrived, _never) = arm(&cluster.claim_delete_barrier);
	let releasing = {
		let (server, release) = (server.clone(), release.clone());
		tokio::spawn(async move {
			server
				.exchange_within(
					Duration::from_secs(120),
					path(&release),
					Some(&release["body"]),
				)
				.await
		})
	};
	arrival(&arrived, "the claim deletion").await;
	tokio::time::pause();
	tokio::time::advance(Duration::from_secs(31)).await;
	tokio::time::resume();
	let (status, refusal) = releasing.await.unwrap();
	assert_eq!(status, 409, "{refusal}");
	assert_eq!(refusal["code"], "purge_unconfirmed");
}

#[tokio::test]
async fn ensure_naming_a_lost_volume_never_starts_on_an_empty_one() {
	let cluster = Cluster::default();
	let root = tempfile::tempdir().unwrap();
	let server = Server::start(&cluster, root.path()).await;
	let ensure = request("/pods/ensure");
	let stop = request("/pods/stop");
	let route = path(&ensure);

	// The server recorded a volume for this Layer, and it does not exist.
	let mut body = ensure["body"].clone();
	body["claim_uid"] = json!(Uuid::new_v4());
	let (status, refusal) = server.exchange(route, Some(&body)).await;
	assert_eq!(status, 409, "{refusal}");
	assert_eq!(refusal["code"], "layer_gone");
	assert!(
		cluster
			.list("aidash.run/task-layer")
			.await
			.unwrap()
			.is_empty()
	);
	assert!(cluster.list_claims("").await.unwrap().is_empty());

	// A volume that was created again under the same name is another volume.
	let first = server.call(route, Some(&ensure["body"])).await;
	let claim = first["claim"].as_str().unwrap();
	let original = cluster.claim_uid(claim);
	server.call(path(&stop), Some(&stop["body"])).await;
	let replacement = cluster.recreate_claim(claim);
	let mut body = ensure["body"].clone();
	next_generation(&mut body);
	body["claim_uid"] = json!(original);
	let (status, refusal) = server.exchange(route, Some(&body)).await;
	assert_eq!(status, 409, "{refusal}");
	assert_eq!(refusal["code"], "layer_gone");
	assert!(
		cluster
			.list("aidash.run/task-layer")
			.await
			.unwrap()
			.is_empty()
	);
	body["claim_uid"] = json!(replacement);
	assert_eq!(server.call(route, Some(&body)).await["generation"], 2);

	// A volume that is replaced after its check, before the Pod mounts it, is not
	// admitted either, and its Pod is stopped.
	let mut end = stop["body"].clone();
	next_generation(&mut end);
	server.call(path(&stop), Some(&end)).await;
	let opened = || {
		let requests = cluster.guard_requests.lock().unwrap();
		requests.iter().any(|r| r["action"] == "v2_ready")
	};
	for init_phase in [false, true] {
		cluster.init_phase.store(init_phase, Ordering::SeqCst);
		next_generation(&mut body);
		body["claim_uid"] = json!(cluster.claim_uid(claim));
		*cluster.replace_claim_on_create.lock().unwrap() = Some(claim.to_owned());
		let (status, refusal) = server.exchange(route, Some(&body)).await;
		assert_eq!(status, 409, "{refusal}");
		assert_eq!(refusal["code"], "layer_gone");
		assert!(
			cluster
				.list("aidash.run/task-layer")
				.await
				.unwrap()
				.is_empty()
		);
		// The gate stays closed, so neither `prepare` nor the guest touched the
		// other volume.
		assert!(!opened(), "init phase: {init_phase}");
	}
	next_generation(&mut body);
	body["claim_uid"] = json!(cluster.claim_uid(claim));
	assert_eq!(server.call(route, Some(&body)).await["generation"], 5);
	assert!(opened());
}

/// Wait until the Runner recorded `generation` as the owner of the Pod in `body`.
async fn await_bound(root: &Path, body: &Value, generation: u64) {
	let marker = root
		.join("task-pods")
		.join(body["placement"]["pod_id"].as_str().unwrap())
		.join("placement.json");
	timeout(Duration::from_secs(5), async {
		loop {
			if fs::read(&marker)
				.ok()
				.and_then(|raw| serde_json::from_slice::<Value>(&raw).ok())
				.is_some_and(|p| p["pod_generation"] == generation)
			{
				break;
			}
			tokio::time::sleep(Duration::from_millis(10)).await;
		}
	})
	.await
	.unwrap_or_else(|_| panic!("generation {generation} was not bound"));
}

/// Hold an ensure of a running Pod at its image check, where it owns the
/// execution lock. The returned signal lets it continue.
async fn hold_ensure(
	cluster: &Cluster,
	server: &Arc<Server>,
	case: &Value,
) -> (
	Arc<tokio::sync::Notify>,
	tokio::task::JoinHandle<(u16, Value)>,
) {
	let arrived = Arc::new(tokio::sync::Notify::new());
	let release = Arc::new(tokio::sync::Notify::new());
	*cluster.image_status_barrier.lock().unwrap() = Some((arrived.clone(), release.clone()));
	let task = send(server, path(case), &case["body"]);
	timeout(Duration::from_secs(5), arrived.notified())
		.await
		.expect("repeated ensure should reach the image check");
	(release, task)
}
/// Arm `slot` and return its arrival and release signals.
fn arm(slot: &cluster::Barrier) -> (Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>) {
	let gate = (
		Arc::new(tokio::sync::Notify::new()),
		Arc::new(tokio::sync::Notify::new()),
	);
	*slot.lock().unwrap() = Some(gate.clone());
	gate
}
async fn arrival(arrived: &tokio::sync::Notify, what: &str) {
	timeout(Duration::from_secs(5), arrived.notified())
		.await
		.unwrap_or_else(|_| panic!("{what} should start"));
}
/// The first generation of a new Task, Pod and Layer with the settings of `body`.
fn another_task(body: &Value) -> (String, Value) {
	let task = Uuid::new_v4().to_string();
	let mut body = body.clone();
	body["placement"]["task_id"] = json!(task);
	body["placement"]["pod_id"] = json!(Uuid::new_v4());
	body["placement"]["layer_id"] = json!(Uuid::new_v4());
	(format!("/v3/tasks/{task}"), body)
}
fn send(server: &Arc<Server>, path: &str, body: &Value) -> tokio::task::JoinHandle<(u16, Value)> {
	let (server, path, body) = (server.clone(), path.to_owned(), body.clone());
	tokio::spawn(async move { server.exchange(&path, Some(&body)).await })
}

#[tokio::test]
async fn superseded_generation_that_waited_never_creates_its_pod() {
	let cluster = Cluster::default();
	let root = tempfile::tempdir().unwrap();
	let server = Arc::new(Server::start(&cluster, root.path()).await);
	let busy = request("/pods/ensure");
	server.call(path(&busy), Some(&busy["body"])).await;
	let (release, held) = hold_ensure(&cluster, &server, &busy).await;

	// Another Task binds generation 1 and then generation 2 while both wait.
	let (task, old) = another_task(&busy["body"]);
	let pod = old["placement"]["pod_id"].as_str().unwrap().to_owned();
	let mut new = old.clone();
	next_generation(&mut new);
	let route = format!("{task}/pods/ensure");
	let first = send(&server, &route, &old);
	await_bound(root.path(), &old, 1).await;
	let second = send(&server, &route, &new);
	await_bound(root.path(), &new, 2).await;
	release.notify_one();
	assert_eq!(held.await.unwrap().0, 200);

	let (status, refusal) = first.await.unwrap();
	assert_eq!(status, 409, "{refusal}");
	assert_eq!(refusal["code"], "stale_generation");
	let (status, receipt) = second.await.unwrap();
	assert_eq!(status, 200, "{receipt}");
	assert_eq!(receipt["generation"], 2);
	let live = cluster
		.list(&format!("aidash.run/pod={pod}"))
		.await
		.unwrap();
	assert_eq!(live.len(), 1);
	assert_eq!(
		live[0].metadata.labels.as_ref().unwrap()["aidash.run/pod-generation"],
		"2"
	);
}

#[tokio::test]
async fn release_that_waited_never_deletes_the_volume_of_the_next_generation() {
	let cluster = Cluster::default();
	let root = tempfile::tempdir().unwrap();
	let server = Arc::new(Server::start(&cluster, root.path()).await);
	let busy = request("/pods/ensure");
	server.call(path(&busy), Some(&busy["body"])).await;
	let (task, old) = another_task(&busy["body"]);
	let route = |name: &str| format!("{task}{name}");
	let first = server.call(&route("/pods/ensure"), Some(&old)).await;
	let claim = first["claim"].as_str().unwrap();
	let volume = cluster.claim_uid(claim);
	let mut stop = request("/pods/stop")["body"].clone();
	stop["placement"] = old["placement"].clone();
	server.call(&route("/pods/stop"), Some(&stop)).await;

	// The release of generation 1 waits while generation 2 takes the Layer.
	let (proceed, held) = hold_ensure(&cluster, &server, &busy).await;
	let mut release = request("/layer/release")["body"].clone();
	release["placement"] = old["placement"].clone();
	release["claim_uid"] = json!(volume);
	let releasing = send(&server, &route("/layer/release"), &release);
	tokio::time::sleep(Duration::from_millis(200)).await;
	let mut new = old.clone();
	next_generation(&mut new);
	new["claim_uid"] = json!(volume);
	let next = send(&server, &route("/pods/ensure"), &new);
	await_bound(root.path(), &new, 2).await;
	proceed.notify_one();
	assert_eq!(held.await.unwrap().0, 200);

	let (status, refusal) = releasing.await.unwrap();
	assert_eq!(status, 409, "{refusal}");
	assert_eq!(refusal["code"], "stale_generation");
	let (status, receipt) = next.await.unwrap();
	assert_eq!(status, 200, "{receipt}");
	assert_eq!(cluster.claim_uid(claim), volume);
}

#[tokio::test]
async fn ensure_receipt_requires_an_owner_a_ready_guest_and_a_live_pod() {
	let cluster = Cluster::default();
	let root = tempfile::tempdir().unwrap();
	let server = Arc::new(Server::start(&cluster, root.path()).await);
	let ensure = request("/pods/ensure");
	let route = path(&ensure);
	let first = server.call(route, Some(&ensure["body"])).await;
	let state_path =
		v3_task_state_path(root.path(), &ensure["body"], first["pod"].as_str().unwrap());
	let state = || -> Value { serde_json::from_slice(&fs::read(&state_path).unwrap()).unwrap() };

	// A guest that cannot take a command yields no receipt and keeps its admission.
	cluster.not_ready.store(true, Ordering::SeqCst);
	assert_eq!(server.exchange(route, Some(&ensure["body"])).await.0, 503);
	assert_eq!(state()["admitted"], true);
	cluster.not_ready.store(false, Ordering::SeqCst);
	server.call(route, Some(&ensure["body"])).await;

	// The server retires the generation while the Pod is examined.
	let (release, held) = hold_ensure(&cluster, &server, &ensure).await;
	let placement = &ensure["body"]["placement"];
	let retire = json!({
		"pods": [],
		"expires_at": ensure["body"]["lease_expires_at"],
		"retire": [{"pod_id": placement["pod_id"], "generation": placement["pod_generation"]}],
	});
	server
		.call("/v3/task-pods/leases/confirm", Some(&retire))
		.await;
	release.notify_one();
	let (status, refusal) = held.await.unwrap();
	assert_eq!(status, 409, "{refusal}");
	assert_eq!(refusal["code"], "stale_generation");
}

#[tokio::test]
async fn ensure_refuses_a_pod_whose_deletion_starts_during_the_slot_update() {
	let cluster = Cluster::default();
	let root = tempfile::tempdir().unwrap();
	let server = Server::start(&cluster, root.path()).await;
	let ensure = request("/pods/ensure");
	let route = path(&ensure);
	let first = server.call(route, Some(&ensure["body"])).await;
	let mut updated = ensure["body"].clone();
	updated["command_slots"] = json!(7);
	cluster.delete_on_patch.store(true, Ordering::SeqCst);
	let (status, refusal) = server.exchange(route, Some(&updated)).await;
	assert_eq!(status, 409, "{refusal}");
	assert_eq!(refusal["code"], "termination_unconfirmed");
	let saved = v3_task_state_path(root.path(), &updated, first["pod"].as_str().unwrap());
	let saved: Value = serde_json::from_slice(&fs::read(saved).unwrap()).unwrap();
	assert_eq!(saved["command_slots"], ensure["body"]["command_slots"]);
}

#[tokio::test]
async fn repeated_ensure_records_a_new_base_image_for_pod_health() {
	let cluster = Cluster::default();
	let root = tempfile::tempdir().unwrap();
	let ensure = request("/pods/ensure");
	let route = path(&ensure);
	let health = route.replace("/pods/ensure", "/pods/health");
	let server = Server::start(&cluster, root.path()).await;
	server.call(route, Some(&ensure["body"])).await;
	assert_eq!(
		server.call(&health, Some(&ensure["body"])).await["update_detected"],
		false
	);
	drop(server);
	let image = format!("test/image@sha256:{}", "b".repeat(64));
	let server = Server::start_with(&cluster, root.path(), json!({"pod_image": image})).await;
	assert_eq!(
		server.call(route, Some(&ensure["body"])).await["update_detected"],
		true
	);
	let observed = server.call(&health, Some(&ensure["body"])).await;
	assert_eq!(observed["update_detected"], true, "{observed}");
	assert_eq!(observed["generation"], 1);
	assert_eq!(observed["compatible"], true);
}

#[tokio::test]
async fn warm_pod_names_the_task_that_took_it() {
	let cluster = Cluster::default();
	let root = tempfile::tempdir().unwrap();
	let server = Server::start(&cluster, root.path()).await;
	let warm = requests()
		.into_iter()
		.find(|case| case["body"]["action"] == "warm")
		.unwrap();
	server.call(path(&warm), Some(&warm["body"])).await;
	let observations = "/v3/task-pods/observations";
	let before = server.call(observations, None).await["snapshot"]["pods"][0].clone();
	assert_eq!(before["task_generation"], Value::Null);

	let mut ensure = request("/pods/ensure");
	for key in ["pod_id", "layer_id"] {
		ensure["body"]["placement"][key] = warm["body"]["pod_id"].clone();
	}
	server.call(path(&ensure), Some(&ensure["body"])).await;
	let pods = server.call(observations, None).await["snapshot"]["pods"].clone();
	assert_eq!(pods.as_array().unwrap().len(), 1);
	assert_eq!(pods[0]["uid"], before["uid"]);
	assert_eq!(pods[0]["task_generation"], 1);
	assert_eq!(pods[0]["task_layer_id"], warm["body"]["pod_id"]);
}

#[tokio::test]
async fn retiring_warm_pod_is_not_taken_and_its_removal_can_continue() {
	let cluster = Cluster::default();
	let root = tempfile::tempdir().unwrap();
	let server = Arc::new(Server::start(&cluster, root.path()).await);
	let action = |name: &str| {
		requests()
			.into_iter()
			.find(|case| case["body"]["action"] == name)
			.unwrap()
	};
	let mut warm = action("warm");
	let mut retire = action("retire");
	let journal = root
		.path()
		.join("task-pods")
		.join(warm["body"]["pod_id"].as_str().unwrap());
	let marker = journal.join("placement.json");
	server.call(path(&warm), Some(&warm["body"])).await;

	let (arrived, release) = arm(&cluster.pod_delete_barrier);
	let retiring = send(&server, path(&retire), &retire["body"]);
	arrival(&arrived, "the Warm Pod deletion").await;
	let mut ensure = request("/pods/ensure");
	for key in ["pod_id", "layer_id"] {
		ensure["body"]["placement"][key] = warm["body"]["pod_id"].clone();
	}
	let (status, refusal) = server.exchange(path(&ensure), Some(&ensure["body"])).await;
	assert_eq!(status, 409, "{refusal}");
	assert_eq!(refusal["code"], "stale_generation");
	release.notify_one();
	assert_eq!(retiring.await.unwrap(), (200, json!({"retired": true})));
	assert!(!marker.exists());

	// A Runner that ended during a retirement left the marker behind.
	warm["body"]["generation"] = json!(2);
	retire["body"]["generation"] = json!(2);
	server.call(path(&warm), Some(&warm["body"])).await;
	fs::write(journal.join("retired.json"), "2").unwrap();
	server.call(path(&retire), Some(&retire["body"])).await;
	assert!(
		cluster
			.list("aidash.run/task-layer")
			.await
			.unwrap()
			.is_empty()
	);
	assert!(!marker.exists());
}

#[tokio::test]
async fn stopping_a_pod_ends_only_the_commands_of_its_incarnation() {
	let cluster = Cluster::default();
	let root = tempfile::tempdir().unwrap();
	let server = Server::start(&cluster, root.path()).await;
	let ensure = request("/pods/ensure");
	let submit = request("/commands/submit");
	let stop = request("/pods/stop");
	server.call(path(&ensure), Some(&ensure["body"])).await;
	server.call(path(&submit), Some(&submit["body"])).await;
	let ended = submit["body"]["operation_id"].as_str().unwrap();

	// Another Pod takes the name as soon as the old one is gone.
	let successor = Uuid::new_v4().to_string();
	let kept = Uuid::new_v4().to_string();
	let mut record = command_record(root.path(), &ensure["body"], ended);
	record["operation_id"] = json!(kept);
	record["pod_uid"] = json!(successor);
	fs::write(
		task_journal(root.path(), &ensure["body"])
			.join("execution-v2")
			.join(format!("{kept}.json")),
		record.to_string(),
	)
	.unwrap();
	*cluster.replace_on_delete.lock().unwrap() = Some(successor);
	server.call(path(&stop), Some(&stop["body"])).await;

	let ended = command_record(root.path(), &ensure["body"], ended);
	assert_eq!(ended["status"], "interrupted", "{ended}");
	assert_eq!(ended["pod_stop_confirmed"], true);
	assert_eq!(ended["outcome"], "unknown");
	let kept = command_record(root.path(), &ensure["body"], &kept);
	assert_eq!(kept["status"], "running", "{kept}");
	assert!(kept.get("pod_stop_confirmed").is_none());
}

#[tokio::test]
async fn v3_streamed_layer_checkpoint_returns_tar_empty_when_unbound_and_layer_gone_when_missing() {
	let cluster = Cluster::default();
	let root = tempfile::tempdir().unwrap();
	// Configure a tiny checkpoint_max_bytes below archive().len() to prove the
	// streamed endpoint bypasses the legacy capped exec buffer (#2173).
	let server = Arc::new(
		Server::start_with(&cluster, root.path(), json!({"checkpoint_max_bytes": 512})).await,
	);
	let ensure = request("/pods/ensure");
	let checkpoint = request("/layer/checkpoint");
	let checkpoint_path = path(&checkpoint);
	let ensured = server.call(path(&ensure), Some(&ensure["body"])).await;
	let claim_name = ensured["claim"].as_str().unwrap().to_owned();
	let mut checkpoint_body = checkpoint["body"].clone();
	checkpoint_body["claim_uid"] = json!(cluster.claim_uid(&claim_name));

	// 1. Bound PVC with final checkpoint returns application/x-tar archive bytes.
	let (status, content_type, body) = server
		.exchange_raw(checkpoint_path, Some(&checkpoint_body))
		.await;
	assert_eq!(status, 200, "streamed final checkpoint failed");
	assert_eq!(content_type, "application/x-tar");
	assert_eq!(body, cluster::archive());
	// The guest rechecks the placement and lease before it reads for a live Pod.
	assert!(cluster.commands.lock().unwrap().iter().any(|cmd| {
		cmd.get(1).is_some_and(|s| s == "fenced-exec")
			&& cmd.last().is_some_and(|s| s == "checkpoint")
	}));

	// 2. Stint checkpoint with canonical UUID also streams application/x-tar.
	let mut stint_body = checkpoint_body.clone();
	stint_body["checkpoint"] = json!({"of": "stint", "id": "00000000-0000-0000-0000-000000000009"});
	let (status, content_type, body) = server
		.exchange_raw(checkpoint_path, Some(&stint_body))
		.await;
	assert_eq!(status, 200, "streamed stint checkpoint failed");
	assert_eq!(content_type, "application/x-tar");
	assert_eq!(body, cluster::archive());
	// The `stint_id` form reads the same volume.
	let mut stint_form = stint_request();
	stint_form["claim_uid"] = checkpoint_body["claim_uid"].clone();
	let (status, content_type, body) = server
		.exchange_raw(checkpoint_path, Some(&stint_form))
		.await;
	assert_eq!(status, 200, "stint_id checkpoint failed");
	assert_eq!(content_type, "application/x-tar");
	assert_eq!(body, cluster::archive());

	// 3. Invalid checkpoint descriptor returns 400 invalid_request.
	let mut bad_body = checkpoint_body.clone();
	bad_body["checkpoint"] = json!({"of": "unknown", "id": 1});
	let mut both = checkpoint_body.clone();
	both["stint_id"] = stint_form["stint_id"].clone();
	for bad in [bad_body, both] {
		let (status, payload) = server.exchange(checkpoint_path, Some(&bad)).await;
		assert_eq!(status, 400, "{payload}");
		assert_eq!(payload["code"], "invalid_request");
	}

	// 4. Unbound Pending PVC returns the empty 10240-byte tar archive without binding.
	cluster.pending(&claim_name);
	let (status, content_type, body) = server
		.exchange_raw(checkpoint_path, Some(&checkpoint_body))
		.await;
	assert_eq!(status, 200);
	assert_eq!(content_type, "application/x-tar");
	assert_eq!(body, vec![0u8; 10240]);
	// The last read of the volume decides: it can be bound, or the lease can end,
	// after the first one.
	let placement = &checkpoint_body["placement"];
	let lease = root
		.path()
		.join("task-pods")
		.join(placement["pod_id"].as_str().unwrap())
		.join(format!("lease-{}.json", placement["pod_generation"]));
	for (bound, expected) in [(true, 503), (false, 409)] {
		cluster.pending(&claim_name);
		*cluster.claim_reads_before_barrier.lock().unwrap() = 1;
		let (arrived, release) = arm(&cluster.claim_read_barrier);
		let reading = send(&server, checkpoint_path, &checkpoint_body);
		arrival(&arrived, "the last read of the volume").await;
		if bound {
			cluster.bind_claims();
		} else {
			fs::write(&lease, "1").unwrap();
		}
		release.notify_one();
		let (status, refusal) = reading.await.unwrap();
		assert_eq!(status, expected, "bound: {bound}, {refusal}");
		if !bound {
			assert_eq!(refusal["code"], "stale_generation");
		}
	}

	// 5. A volume that carries the labels of another Layer is never read as empty.
	let space = checkpoint_body["placement"]["scratch_space_id"]
		.as_str()
		.unwrap();
	let label = "aidash.run/scratch-space";
	cluster.label_claim(&claim_name, label, "another-space");
	let (status, payload) = server
		.exchange(checkpoint_path, Some(&checkpoint_body))
		.await;
	assert_eq!(status, 409, "{payload}");
	assert_eq!(payload["code"], "unconfirmed_layer_volume");
	cluster.label_claim(&claim_name, label, space);

	// 6. Another incarnation, or no volume at all, returns 409 layer_gone.
	let mut other = checkpoint_body.clone();
	other["claim_uid"] = json!(Uuid::new_v4());
	let (status, payload) = server.exchange(checkpoint_path, Some(&other)).await;
	assert_eq!(status, 409, "expected layer_gone: {payload}");
	assert_eq!(payload["code"], "layer_gone");
	let stop = request("/pods/stop");
	server.call(path(&stop), Some(&stop["body"])).await;
	let mut release = request("/layer/release");
	// The server sends `null` when it never observed the volume.
	release["body"]["claim_uid"] = Value::Null;
	assert_eq!(
		server.call(path(&release), Some(&release["body"])).await,
		json!({"released": true})
	);
	let (status, payload) = server
		.exchange(checkpoint_path, Some(&checkpoint_body))
		.await;
	assert_eq!(status, 409, "expected layer_gone: {payload}");
	assert_eq!(payload["code"], "layer_gone");
}

/// The recorded checkpoint request that names a Stint.
fn stint_request() -> Value {
	requests()
		.into_iter()
		.find(|case| !case["body"]["stint_id"].is_null())
		.unwrap()["body"]
		.clone()
}

#[tokio::test]
async fn stint_read_of_a_new_generation_never_reads_a_replaced_volume() {
	let cluster = Cluster::default();
	let root = tempfile::tempdir().unwrap();
	let server = Server::start(&cluster, root.path()).await;
	let checkpoint = checkpoint_case(&cluster, &server).await;
	let stop = request("/pods/stop");
	server.call(path(&stop), Some(&stop["body"])).await;
	let layer = checkpoint["body"]["placement"]["layer_id"]
		.as_str()
		.unwrap();
	let claim = format!("task-layer-{layer}");
	let replacement = cluster.recreate_claim(&claim);
	cluster.pending(&claim);

	// The journal of generation 2 names no volume, so only the request does.
	let mut body = stint_request();
	next_generation(&mut body);
	body["claim_uid"] = checkpoint["body"]["claim_uid"].clone();
	let (status, refusal) = server.exchange(path(&checkpoint), Some(&body)).await;
	assert_eq!(status, 409, "{refusal}");
	assert_eq!(refusal["code"], "layer_gone");
	body["claim_uid"] = json!(replacement);
	let (status, _, archive) = server.exchange_raw(path(&checkpoint), Some(&body)).await;
	assert_eq!((status, archive), (200, vec![0u8; 10240]));
}

#[tokio::test]
async fn offline_read_stops_when_the_layer_or_its_volume_changes() {
	let cluster = Cluster::default();
	let root = tempfile::tempdir().unwrap();
	let server = Arc::new(Server::start(&cluster, root.path()).await);
	let mut checkpoint = checkpoint_case(&cluster, &server).await;
	let mut stop = request("/pods/stop");
	let mut ensure = request("/pods/ensure");
	ensure["body"]["claim_uid"] = checkpoint["body"]["claim_uid"].clone();
	server.call(path(&stop), Some(&stop["body"])).await;

	// Generation 2 takes the Layer while the reader of generation 1 starts.
	let (arrived, release) = arm(&cluster.reader_barrier);
	let reading = send_raw(&server, &checkpoint);
	arrival(&arrived, "the reader").await;
	next_generation(&mut ensure["body"]);
	let next = send(&server, path(&ensure), &ensure["body"]);
	await_bound(root.path(), &ensure["body"], 2).await;
	// Neither the refusal nor generation 2 waits for the deletion of that reader.
	let (deleting, deleted) = arm(&cluster.pod_delete_barrier);
	release.notify_one();
	let (status, _, refusal) = reading.await.unwrap();
	let refusal: Value = serde_json::from_slice(&refusal).unwrap();
	assert_eq!(status, 409, "{refusal}");
	assert_eq!(refusal["code"], "stale_generation");
	let (status, receipt) = next.await.unwrap();
	assert_eq!(status, 200, "{receipt}");
	arrival(&deleting, "the reader deletion").await;
	assert_eq!(
		cluster.list("aidash.run/checkpoint").await.unwrap().len(),
		1
	);
	deleted.notify_one();

	// Generation 3 takes the Layer while the archive of generation 2 is read. It
	// does not wait, and the archive never ends as a whole one.
	next_generation(&mut stop["body"]);
	server.call(path(&stop), Some(&stop["body"])).await;
	next_generation(&mut checkpoint["body"]);
	let (arrived, _release) = arm(&cluster.stream_barrier);
	let reading = send_raw(&server, &checkpoint);
	arrival(&arrived, "the archive").await;
	next_generation(&mut ensure["body"]);
	assert_eq!(
		server.call(path(&ensure), Some(&ensure["body"])).await["generation"],
		3
	);
	assert_eq!(reading.await.unwrap().0, 503);

	// The volume is replaced after its check, before the reader mounts it.
	next_generation(&mut stop["body"]);
	server.call(path(&stop), Some(&stop["body"])).await;
	next_generation(&mut checkpoint["body"]);
	let layer = checkpoint["body"]["placement"]["layer_id"]
		.as_str()
		.unwrap();
	let claim = format!("task-layer-{layer}");
	*cluster.replace_claim_on_create.lock().unwrap() = Some(claim.clone());
	let (deleting, deleted) = arm(&cluster.pod_delete_barrier);
	let (status, refusal) = server
		.exchange(path(&checkpoint), Some(&checkpoint["body"]))
		.await;
	assert_eq!(status, 409, "{refusal}");
	assert_eq!(refusal["code"], "layer_gone");
	// The refused reader is ready and still there, and it holds up nobody.
	arrival(&deleting, "the reader deletion").await;
	next_generation(&mut ensure["body"]);
	ensure["body"]["claim_uid"] = json!(cluster.claim_uid(&claim));
	assert_eq!(
		server.call(path(&ensure), Some(&ensure["body"])).await["generation"],
		4
	);
	deleted.notify_one();
}

#[tokio::test]
async fn next_archive_does_not_wait_for_the_deletion_of_the_last_reader() {
	let cluster = Cluster::default();
	let root = tempfile::tempdir().unwrap();
	let server = Arc::new(Server::start(&cluster, root.path()).await);
	let checkpoint = checkpoint_case(&cluster, &server).await;
	let stop = request("/pods/stop");
	server.call(path(&stop), Some(&stop["body"])).await;
	let (arrived, release) = arm(&cluster.pod_delete_barrier);
	let first = send_raw(&server, &checkpoint);
	arrival(&arrived, "the reader deletion").await;
	let (status, _, archive) = server
		.exchange_raw(path(&checkpoint), Some(&checkpoint["body"]))
		.await;
	assert_eq!((status, archive), (200, cluster::archive()));
	assert!(!first.is_finished());
	release.notify_one();
	let (status, _, archive) = first.await.unwrap();
	assert_eq!((status, archive), (200, cluster::archive()));
}

/// Start a Task Pod and name its volume in the recorded checkpoint request.
async fn checkpoint_case(cluster: &Cluster, server: &Server) -> Value {
	let ensure = request("/pods/ensure");
	let ensured = server.call(path(&ensure), Some(&ensure["body"])).await;
	let mut checkpoint = request("/layer/checkpoint");
	checkpoint["body"]["claim_uid"] = json!(cluster.claim_uid(ensured["claim"].as_str().unwrap()));
	checkpoint
}

#[tokio::test]
async fn checkpoint_that_waited_for_the_layer_rechecks_its_owner() {
	let cluster = Cluster::default();
	let root = tempfile::tempdir().unwrap();
	let server = Arc::new(Server::start(&cluster, root.path()).await);
	let checkpoint = checkpoint_case(&cluster, &server).await;
	let arrived = Arc::new(tokio::sync::Notify::new());
	let release = Arc::new(tokio::sync::Notify::new());
	*cluster.stream_barrier.lock().unwrap() = Some((arrived.clone(), release.clone()));
	let reading = send_raw(&server, &checkpoint);
	timeout(Duration::from_secs(5), arrived.notified())
		.await
		.expect("the first checkpoint should start its archive");
	let waiting = send(&server, path(&checkpoint), &checkpoint["body"]);
	tokio::time::sleep(Duration::from_millis(100)).await;
	assert!(!waiting.is_finished(), "one archive at a time per Layer");

	let placement = &checkpoint["body"]["placement"];
	let retire = json!({
		"pods": [],
		"expires_at": checkpoint["body"]["lease_expires_at"],
		"retire": [{"pod_id": placement["pod_id"], "generation": placement["pod_generation"]}],
	});
	server
		.call("/v3/task-pods/leases/confirm", Some(&retire))
		.await;
	release.notify_one();
	let (status, _, archive) = reading.await.unwrap();
	assert_eq!((status, archive), (200, cluster::archive()));
	let (status, refusal) = waiting.await.unwrap();
	assert_eq!(status, 409, "{refusal}");
	assert_eq!(refusal["code"], "stale_generation");
}
fn send_raw(server: &Arc<Server>, case: &Value) -> tokio::task::JoinHandle<(u16, String, Vec<u8>)> {
	let (server, case) = (server.clone(), case.clone());
	tokio::spawn(async move { server.exchange_raw(path(&case), Some(&case["body"])).await })
}

#[tokio::test]
async fn unread_checkpoint_releases_the_layer_and_never_ends_as_a_whole_archive() {
	let cluster = Cluster::default();
	let root = tempfile::tempdir().unwrap();
	let server = Server::start(&cluster, root.path()).await;
	let checkpoint = checkpoint_case(&cluster, &server).await;
	cluster.endless_stream.store(true, Ordering::SeqCst);
	let mut unread = TcpStream::connect(server.0).await.unwrap();
	let body = checkpoint["body"].to_string();
	let head = format!(
		"POST {} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
		path(&checkpoint),
		body.len()
	);
	unread.write_all(head.as_bytes()).await.unwrap();
	timeout(Duration::from_secs(5), async {
		while cluster.endless_stream.load(Ordering::SeqCst) {
			tokio::time::sleep(Duration::from_millis(10)).await;
		}
	})
	.await
	.expect("the archive should start");
	let mut status = [0u8; 12];
	unread.read_exact(&mut status).await.unwrap();
	assert_eq!(&status, b"HTTP/1.1 200");

	// The next request gets the Layer although nobody reads on.
	let (status, _, archive) = server
		.exchange_raw(path(&checkpoint), Some(&checkpoint["body"]))
		.await;
	assert_eq!((status, archive), (200, cluster::archive()));

	// The first client sees a broken body, never the final empty chunk.
	let mut raw = Vec::new();
	let _ = timeout(Duration::from_secs(10), unread.read_to_end(&mut raw))
		.await
		.expect("the broken response should close");
	assert!(!raw.ends_with(b"0\r\n\r\n"));
}

#[tokio::test]
async fn monitor_removes_a_reader_whose_deletion_failed() {
	let cluster = Cluster::default();
	let root = tempfile::tempdir().unwrap();
	let server = Server::start(&cluster, root.path()).await;
	let checkpoint = checkpoint_case(&cluster, &server).await;
	let stop = request("/pods/stop");
	server.call(path(&stop), Some(&stop["body"])).await;
	cluster.fail_reader_delete.store(true, Ordering::SeqCst);
	let (status, _, archive) = server
		.exchange_raw(path(&checkpoint), Some(&checkpoint["body"]))
		.await;
	assert_eq!((status, archive), (200, cluster::archive()));
	let readers = "aidash.run/checkpoint";
	assert_eq!(cluster.list(readers).await.unwrap().len(), 1);

	cluster.fail_reader_delete.store(false, Ordering::SeqCst);
	let controller = server.2.clone();
	let monitor = tokio::spawn(async move { controller.monitor().await });
	let swept = timeout(Duration::from_secs(5), async {
		while !cluster.list(readers).await.unwrap().is_empty() {
			tokio::time::sleep(Duration::from_millis(20)).await;
		}
	})
	.await;
	monitor.abort();
	swept.expect("the monitor should remove the unused reader");
}
